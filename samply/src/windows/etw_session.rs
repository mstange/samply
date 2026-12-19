//! Starts and stops the ETW sessions that samply records with.
//!
//! There are two sessions. The kernel session is a system logger session. It
//! collects process, thread, image load, sampling and context switch events,
//! with stacks for the samples and context switches. The user session collects
//! the events of the user-mode providers that the profiled code may emit, for
//! example JIT information from browsers or .NET.

use std::error::Error;
use std::mem::size_of;
use std::path::{Path, PathBuf};

use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HANDLE, LUID, WIN32_ERROR,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, SE_SYSTEM_PROFILE_NAME,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Diagnostics::Etw::{
    ControlTraceW, EnableTraceEx2, StartTraceW, TraceQueryInformation,
    TraceSampledProfileIntervalInfo, TraceSetInformation, TraceStackTracingInfo,
    TraceSystemTraceEnableFlagsInfo, CLASSIC_EVENT_ID, CONTROLTRACE_HANDLE,
    EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_FILE_MODE_SEQUENTIAL,
    EVENT_TRACE_FLAG, EVENT_TRACE_FLAG_CSWITCH, EVENT_TRACE_FLAG_IMAGE_LOAD,
    EVENT_TRACE_FLAG_PROCESS, EVENT_TRACE_FLAG_PROFILE, EVENT_TRACE_FLAG_SYSTEMCALL,
    EVENT_TRACE_FLAG_THREAD, EVENT_TRACE_FLAG_VIRTUAL_ALLOC, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, EVENT_TRACE_SYSTEM_LOGGER_MODE, TRACE_PROFILE_INTERVAL,
    WNODE_FLAG_TRACED_GUID,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use super::elevated_helper::ElevatedRecordingProps;
use crate::profile_store::companion_file_path;

/// A user-mode provider to enable in the user session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EtwProvider {
    pub guid: GUID,
    pub keywords: u64,
    pub level: u8,
}

impl EtwProvider {
    pub const fn new(guid: GUID, keywords: u64, level: u8) -> Self {
        Self {
            guid,
            keywords,
            level,
        }
    }
}

pub const TRACE_LEVEL_INFORMATION: u8 = 4;
pub const TRACE_LEVEL_VERBOSE: u8 = 5;

const KERNEL_SESSION_NAME: &str = "Samply Kernel Session";
const USER_SESSION_NAME: &str = "SamplySession";

/// The GUID that identifies the kernel session. System logger sessions need a
/// GUID of their own; it isn't the GUID of a provider.
const KERNEL_SESSION_GUID: GUID = GUID::from_u128(0x2d6f2a3e_3a0b_4c43_9f0e_8b1d6f3c5a17);

/// `EVENT_TRACE_PROPERTIES::Wnode.ClientContext` value for QueryPerformanceCounter
/// timestamps.
const CLOCK_TYPE_QPC: u32 = 1;

/// 1 MB buffers. The default is 64 KB; 1 MB is the maximum.
const BUFFER_SIZE_KB: u32 = 1024;
const MIN_BUFFERS: u32 = 64;
const MAX_BUFFERS: u32 = 320;
/// How often ETW hands partly filled buffers to the consumer. Real-time
/// sessions default to every second, which also writes each partly filled
/// 1 MB buffer to a kept ETL file and triples its size.
const FLUSH_TIMER_SECONDS: u32 = 10;

/// The shortest sampling interval Windows accepts, in 100 ns units (8192 Hz).
const MIN_PROFILE_INTERVAL_100NS: u32 = 1221;

// Kernel event classes and the event types we request stacks for.
const PERF_INFO_GUID: GUID = GUID::from_u128(0xce1dbfb4_137e_4da6_87b0_3f59aa102cbc);
const THREAD_GUID: GUID = GUID::from_u128(0x3d6fa8d1_fe05_11d0_9dda_00c04fd7ba7c);
const PAGE_FAULT_GUID: GUID = GUID::from_u128(0x3d6fa8d3_fe05_11d0_9dda_00c04fd7ba7c);
const OB_TRACE_GUID: GUID = GUID::from_u128(0x89497f50_effe_4440_8cf2_ce6b1cdcaca7);
const SAMPLED_PROFILE_TYPE: u8 = 46;
const CSWITCH_TYPE: u8 = 36;
const VIRTUAL_ALLOC_TYPE: u8 = 98;
const VIRTUAL_FREE_TYPE: u8 = 99;
const HANDLE_CREATE_TYPE: u8 = 32;
const HANDLE_CLOSE_TYPE: u8 = 33;

// System logger group masks, from the PERFINFO_GROUPMASK definitions. The top
// three bits select one of the eight mask words.
const PERF_PROCESS: u32 = 0x0000_0001;
const PERF_THREAD: u32 = 0x0000_0002;
const PERF_LOADER: u32 = 0x0000_0004;
const PERF_NO_SYSCONFIG: u32 = 0x1000_0000;
const PERF_PROFILE: u32 = 0x2000_0002;
const PERF_CONTEXT_SWITCH: u32 = 0x2000_0004;
const PERF_VIRTUAL_ALLOC: u32 = 0x2000_8000;
const PERF_SYSCALL: u32 = 0x4000_0040;
const PERF_OB_HANDLE: u32 = 0x8000_0040;

struct KernelConfig {
    enable_flags: EVENT_TRACE_FLAG,
    group_masks: Vec<u32>,
    stacks: Vec<(GUID, u8)>,
}

impl KernelConfig {
    fn new(vm_hack: bool) -> Self {
        if !vm_hack {
            Self {
                enable_flags: EVENT_TRACE_FLAG_PROCESS
                    | EVENT_TRACE_FLAG_THREAD
                    | EVENT_TRACE_FLAG_IMAGE_LOAD
                    | EVENT_TRACE_FLAG_PROFILE
                    | EVENT_TRACE_FLAG_CSWITCH,
                group_masks: vec![
                    PERF_PROCESS,
                    PERF_THREAD,
                    PERF_LOADER,
                    PERF_PROFILE,
                    PERF_CONTEXT_SWITCH,
                    PERF_NO_SYSCONFIG,
                ],
                stacks: vec![
                    (PERF_INFO_GUID, SAMPLED_PROFILE_TYPE),
                    (THREAD_GUID, CSWITCH_TYPE),
                ],
            }
        } else {
            // Virtualized ARM64 Windows crashes when sampling, so this hidden
            // option collects other events with stacks instead, to give samply
            // something to show during development.
            Self {
                enable_flags: EVENT_TRACE_FLAG_PROCESS
                    | EVENT_TRACE_FLAG_THREAD
                    | EVENT_TRACE_FLAG_IMAGE_LOAD
                    | EVENT_TRACE_FLAG_CSWITCH
                    | EVENT_TRACE_FLAG_SYSTEMCALL
                    | EVENT_TRACE_FLAG_VIRTUAL_ALLOC,
                group_masks: vec![
                    PERF_PROCESS,
                    PERF_THREAD,
                    PERF_LOADER,
                    PERF_CONTEXT_SWITCH,
                    PERF_SYSCALL,
                    PERF_VIRTUAL_ALLOC,
                    PERF_OB_HANDLE,
                    PERF_NO_SYSCONFIG,
                ],
                stacks: vec![
                    (THREAD_GUID, CSWITCH_TYPE),
                    (PAGE_FAULT_GUID, VIRTUAL_ALLOC_TYPE),
                    (PAGE_FAULT_GUID, VIRTUAL_FREE_TYPE),
                    (OB_TRACE_GUID, HANDLE_CREATE_TYPE),
                    (OB_TRACE_GUID, HANDLE_CLOSE_TYPE),
                ],
            }
        }
    }
}

/// `EVENT_TRACE_PROPERTIES` followed by the space for the session name and the
/// log file name, which ETW expects in the same allocation.
#[repr(C)]
struct TraceProperties {
    properties: EVENT_TRACE_PROPERTIES,
    logger_name: [u16; 1024],
    log_file_name: [u16; 1024],
}

impl TraceProperties {
    fn new(log_file: Option<&Path>) -> Box<Self> {
        // SAFETY: All fields are plain data for which zero is a valid value.
        let mut props: Box<Self> = Box::new(unsafe { std::mem::zeroed() });
        props.properties.Wnode.BufferSize = size_of::<Self>() as u32;
        props.properties.LoggerNameOffset = std::mem::offset_of!(Self, logger_name) as u32;
        props.properties.LogFileNameOffset = match log_file {
            Some(path) => {
                let wide = to_wide(path.as_os_str());
                if wide.len() > props.log_file_name.len() {
                    panic!("Log file path too long: {path:?}");
                }
                props.log_file_name[..wide.len()].copy_from_slice(&wide);
                std::mem::offset_of!(Self, log_file_name) as u32
            }
            None => 0,
        };
        props
    }

    fn as_mut_ptr(&mut self) -> *mut EVENT_TRACE_PROPERTIES {
        &mut self.properties
    }
}

fn to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn check(status: WIN32_ERROR, what: &str) -> Result<(), Box<dyn Error + Send + Sync>> {
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!(
            "{what} failed: {}",
            windows::core::Error::from(status.to_hresult())
        )
        .into())
    }
}

/// Stops the session with this name, if one is running. Ignores errors.
fn stop_session_by_name(name: &str) -> WIN32_ERROR {
    let mut props = TraceProperties::new(None);
    let name = to_wide(name.as_ref());
    // SAFETY: props is a valid, writable EVENT_TRACE_PROPERTIES with room for
    // the names, and name is NUL-terminated.
    unsafe {
        ControlTraceW(
            CONTROLTRACE_HANDLE { Value: 0 },
            PCWSTR(name.as_ptr()),
            props.as_mut_ptr(),
            EVENT_TRACE_CONTROL_STOP,
        )
    }
}

/// Starts a session whose events samply consumes in real time, and which also
/// writes them to `log_file` if one is given. If a session with the same name
/// is already running, for example because an earlier samply process didn't get
/// to stop it, stops that session first.
fn start_session(
    name: &str,
    log_file: Option<&Path>,
    configure: impl Fn(&mut EVENT_TRACE_PROPERTIES),
) -> Result<CONTROLTRACE_HANDLE, Box<dyn Error + Send + Sync>> {
    let wide_name = to_wide(name.as_ref());
    let try_start = || {
        let mut props = TraceProperties::new(log_file);
        let p = &mut props.properties;
        p.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        p.Wnode.ClientContext = CLOCK_TYPE_QPC;
        p.BufferSize = BUFFER_SIZE_KB;
        p.MinimumBuffers = MIN_BUFFERS;
        p.MaximumBuffers = MAX_BUFFERS;
        p.FlushTimer = FLUSH_TIMER_SECONDS;
        p.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        if log_file.is_some() {
            p.LogFileMode |= EVENT_TRACE_FILE_MODE_SEQUENTIAL;
        }
        configure(p);

        let mut handle = CONTROLTRACE_HANDLE::default();
        // SAFETY: props is a valid EVENT_TRACE_PROPERTIES with room for the
        // names, and wide_name is NUL-terminated.
        let status =
            unsafe { StartTraceW(&mut handle, PCWSTR(wide_name.as_ptr()), props.as_mut_ptr()) };
        (status, handle)
    };

    let (mut status, mut handle) = try_start();
    if status == ERROR_ALREADY_EXISTS {
        eprintln!("Stopping the ETW session \"{name}\" left over from an earlier run.");
        let _ = stop_session_by_name(name);
        (status, handle) = try_start();
    }
    check(status, &format!("Starting the ETW session \"{name}\""))?;
    Ok(handle)
}

fn set_group_masks(
    handle: CONTROLTRACE_HANDLE,
    flags: &[u32],
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut masks = [0u32; 8];
    for flag in flags {
        masks[(flag >> 29) as usize] |= flag & 0x1fff_ffff;
    }
    // SAFETY: masks is a PERFINFO_GROUPMASK-sized array.
    let status = unsafe {
        TraceSetInformation(
            handle,
            TraceSystemTraceEnableFlagsInfo,
            masks.as_ptr().cast(),
            size_of_val(&masks) as u32,
        )
    };
    check(status, "Setting the kernel event groups")
}

fn set_stack_tracing(
    handle: CONTROLTRACE_HANDLE,
    events: &[(GUID, u8)],
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let ids: Vec<CLASSIC_EVENT_ID> = events
        .iter()
        .map(|&(guid, ty)| CLASSIC_EVENT_ID {
            EventGuid: guid,
            Type: ty,
            Reserved: [0; 7],
        })
        .collect();
    // SAFETY: ids is a valid array of CLASSIC_EVENT_ID.
    let status = unsafe {
        TraceSetInformation(
            handle,
            TraceStackTracingInfo,
            ids.as_ptr().cast(),
            (ids.len() * size_of::<CLASSIC_EVENT_ID>()) as u32,
        )
    };
    check(status, "Enabling stack walking")
}

fn enable_system_profile_privilege() -> Result<(), Box<dyn Error + Send + Sync>> {
    // SAFETY: Plain Win32 calls with valid out pointers; the token handle is
    // closed before returning.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )?;
        let mut luid = LUID::default();
        let result = LookupPrivilegeValueW(PCWSTR::null(), SE_SYSTEM_PROFILE_NAME, &mut luid)
            .and_then(|()| {
                let mut privileges = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    ..Default::default()
                };
                privileges.Privileges[0].Luid = luid;
                privileges.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
                AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None)
            });
        let _ = CloseHandle(token);
        result?;
    }
    Ok(())
}

/// Returns the system-wide sampling interval, in 100 ns units.
fn query_profile_interval() -> Option<u32> {
    let mut interval = TRACE_PROFILE_INTERVAL::default();
    // SAFETY: interval is a valid, writable TRACE_PROFILE_INTERVAL. Source 0
    // is the timer.
    let status = unsafe {
        TraceQueryInformation(
            CONTROLTRACE_HANDLE { Value: 0 },
            TraceSampledProfileIntervalInfo,
            (&mut interval as *mut TRACE_PROFILE_INTERVAL).cast(),
            size_of::<TRACE_PROFILE_INTERVAL>() as u32,
            None,
        )
    };
    (status == ERROR_SUCCESS).then_some(interval.Interval)
}

/// Sets the system-wide sampling interval, in 100 ns units.
fn set_profile_interval(interval_100ns: u32) -> Result<(), Box<dyn Error + Send + Sync>> {
    let interval = TRACE_PROFILE_INTERVAL {
        Source: 0,
        Interval: interval_100ns,
    };
    // SAFETY: interval is a valid TRACE_PROFILE_INTERVAL.
    let status = unsafe {
        TraceSetInformation(
            CONTROLTRACE_HANDLE { Value: 0 },
            TraceSampledProfileIntervalInfo,
            (&interval as *const TRACE_PROFILE_INTERVAL).cast(),
            size_of::<TRACE_PROFILE_INTERVAL>() as u32,
        )
    };
    check(status, "Setting the sampling interval")
}

fn enable_provider(
    handle: CONTROLTRACE_HANDLE,
    provider: &EtwProvider,
    control_code: u32,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    // SAFETY: provider.guid outlives the call.
    let status = unsafe {
        EnableTraceEx2(
            handle,
            &provider.guid,
            control_code,
            provider.level,
            provider.keywords,
            0,
            0,
            None,
        )
    };
    check(
        status,
        &format!("Enabling the ETW provider {:?}", provider.guid),
    )
}

/// Combines the entries for the same provider, because a session has only one
/// level and one set of keywords per provider.
fn merge_providers(providers: Vec<EtwProvider>) -> Vec<EtwProvider> {
    let mut merged: Vec<EtwProvider> = Vec::new();
    for p in providers {
        match merged.iter_mut().find(|m| m.guid == p.guid) {
            Some(m) => {
                m.keywords |= p.keywords;
                m.level = m.level.max(p.level);
            }
            None => merged.push(p),
        }
    }
    merged
}

struct RunningSession {
    name: &'static str,
    handle: CONTROLTRACE_HANDLE,
    log_file: Option<PathBuf>,
}

impl RunningSession {
    /// Stops the session. Returns its log file and the number of events and
    /// real-time buffers it lost.
    fn stop(self) -> Result<(Option<PathBuf>, u64, u64), Box<dyn Error + Send + Sync>> {
        let mut props = TraceProperties::new(None);
        // SAFETY: props is a valid, writable EVENT_TRACE_PROPERTIES.
        let status = unsafe {
            ControlTraceW(
                self.handle,
                PCWSTR::null(),
                props.as_mut_ptr(),
                EVENT_TRACE_CONTROL_STOP,
            )
        };
        check(
            status,
            &format!("Stopping the ETW session \"{}\"", self.name),
        )?;
        let p = &props.properties;
        Ok((
            self.log_file,
            p.EventsLost.into(),
            p.RealTimeBuffersLost.into(),
        ))
    }
}

/// What the sessions produced besides the events.
pub struct StoppedSessions {
    /// The ETL files that the sessions wrote, if any.
    pub kernel_etl: Option<PathBuf>,
    pub user_etl: Option<PathBuf>,
    pub lost_events: u64,
    pub lost_buffers: u64,
}

#[derive(Default)]
pub struct EtwRecorder {
    kernel: Option<RunningSession>,
    user: Option<RunningSession>,
    previous_profile_interval: Option<u32>,
}

impl EtwRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_running(&self) -> bool {
        self.kernel.is_some()
    }

    /// Starts the sessions and returns their names, for consuming their events
    /// in real time. If `keep_etl` is true, the sessions also write ETL files
    /// next to `output_path`.
    pub fn start(
        &mut self,
        output_path: &Path,
        props: &ElevatedRecordingProps,
        keep_etl: bool,
    ) -> Result<Vec<&'static str>, Box<dyn Error + Send + Sync>> {
        if self.is_running() {
            let _ = self.stop();
        }

        let mut providers = vec![];
        providers.append(&mut super::coreclr::coreclr_providers(props));
        providers.append(&mut super::gfx::gfx_providers(props));
        providers.append(&mut super::firefox::firefox_providers(props));
        providers.append(&mut super::chrome::chrome_providers(props));
        let providers = merge_providers(providers);

        let config = KernelConfig::new(props.vm_hack);

        let interval_100ns = (props.interval_nanos / 100)
            .clamp(MIN_PROFILE_INTERVAL_100NS as u64, u32::MAX as u64)
            as u32;
        if !props.vm_hack {
            enable_system_profile_privilege()?;
            self.previous_profile_interval = query_profile_interval();
            set_profile_interval(interval_100ns)?;
        }

        let result = (|| {
            let kernel_etl = keep_etl.then(|| companion_file_path(output_path, "kernel.etl"));
            let kernel = start_session(KERNEL_SESSION_NAME, kernel_etl.as_deref(), |p| {
                p.Wnode.Guid = KERNEL_SESSION_GUID;
                p.LogFileMode |= EVENT_TRACE_SYSTEM_LOGGER_MODE;
                p.EnableFlags = config.enable_flags;
            })?;
            self.kernel = Some(RunningSession {
                name: KERNEL_SESSION_NAME,
                handle: kernel,
                log_file: kernel_etl,
            });
            set_group_masks(kernel, &config.group_masks)?;
            set_stack_tracing(kernel, &config.stacks)?;

            if !providers.is_empty() {
                let user_etl = keep_etl.then(|| companion_file_path(output_path, "user.etl"));
                let user = start_session(USER_SESSION_NAME, user_etl.as_deref(), |_| {})?;
                self.user = Some(RunningSession {
                    name: USER_SESSION_NAME,
                    handle: user,
                    log_file: user_etl,
                });
                for provider in &providers {
                    enable_provider(user, provider, EVENT_CONTROL_CODE_ENABLE_PROVIDER.0)?;
                }
            }
            Ok(())
        })();

        if let Err(e) = result {
            let _ = self.stop();
            return Err(e);
        }

        eprintln!("ETW sessions running...");
        Ok([&self.kernel, &self.user]
            .into_iter()
            .flatten()
            .map(|s| s.name)
            .collect())
    }

    /// Stops the sessions. Real-time consumers see the end of the event stream
    /// once the remaining buffers have been delivered.
    pub fn stop(&mut self) -> Result<StoppedSessions, Box<dyn Error + Send + Sync>> {
        let user_result = self.user.take().map(RunningSession::stop).transpose();
        let kernel_result = self.kernel.take().map(RunningSession::stop).transpose();

        if let Some(interval) = self.previous_profile_interval.take() {
            let _ = set_profile_interval(interval);
        }

        let (kernel_etl, kernel_lost_events, kernel_lost_buffers) =
            kernel_result?.unwrap_or_default();
        let (user_etl, user_lost_events, user_lost_buffers) = user_result?.unwrap_or_default();
        Ok(StoppedSessions {
            kernel_etl,
            user_etl,
            lost_events: kernel_lost_events + user_lost_events,
            lost_buffers: kernel_lost_buffers + user_lost_buffers,
        })
    }
}

impl Drop for EtwRecorder {
    fn drop(&mut self) {
        if self.is_running() {
            let _ = self.stop();
        }
    }
}
