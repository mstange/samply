use std::error::Error;
use std::path::{Path, PathBuf};

use fxprof_processed_profile::{Profile, ReferenceTimestamp, SamplingInterval};
use serde_derive::{Deserialize, Serialize};

use super::etw_gecko;
use super::etw_session::EtwRecorder;
use super::profile_context::ProfileContext;
use super::utility_process::{
    run_child, UtilityProcess, UtilityProcessChild, UtilityProcessParent, UtilityProcessSession,
};
use crate::shared::included_processes::IncludedProcesses;
use crate::shared::prop_types::{
    CoreClrProfileProps, ProfileCreationProps, RecordingMode, RecordingProps,
};
use crate::shared::save_profile::save_profile_to_file;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "c")]
enum ElevatedHelperRequestMsg {
    StartRecording(Box<StartRecordingMsg>),
    StopRecording,
    GetKernelModules,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StartRecordingMsg {
    recording_props: ElevatedRecordingProps,
    profile_creation_props: ProfileCreationProps,
    included_processes: Option<IncludedProcesses>,
    arch: String,
    keep_etl: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElevatedRecordingProps {
    pub time_limit_seconds: Option<f64>,
    pub interval_nanos: u64,
    pub coreclr: CoreClrProfileProps,
    pub vm_hack: bool,
    pub is_attach: bool,
    pub gfx: bool,
    pub browsers: bool,
}

impl ElevatedRecordingProps {
    pub fn from_recording_props(
        recording_props: &RecordingProps,
        profile_creation_props: &ProfileCreationProps,
        recording_mode: &RecordingMode,
    ) -> Self {
        Self {
            time_limit_seconds: recording_props.time_limit.map(|l| l.as_secs_f64()),
            interval_nanos: recording_props.interval.as_nanos().try_into().unwrap(),
            coreclr: profile_creation_props.coreclr,
            vm_hack: recording_props.vm_hack,
            is_attach: recording_mode.is_attach_mode(),
            gfx: recording_props.gfx,
            browsers: recording_props.browsers,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "c")]
#[allow(clippy::enum_variant_names)]
enum ElevatedHelperReplyMsg {
    AckStartRecording,
    /// The profile has been saved to the output path.
    AckStopRecording {
        kernel_etl: Option<PathBuf>,
        user_etl: Option<PathBuf>,
        lost_events: u64,
        lost_buffers: u64,
    },
    AckGetKernelModules,
}

// Runs in the helper process which has Administrator privileges.
pub fn run_elevated_helper(ipc_directory: &Path, output_path: PathBuf) {
    let child = ElevatedHelperChild::new(output_path);
    run_child::<ElevatedHelper>(ipc_directory, child)
}

pub struct ElevatedHelperSession {
    elevated_session: UtilityProcessSession<ElevatedHelper>,
}

impl ElevatedHelperSession {
    pub fn new(output_path: PathBuf) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let parent = ElevatedHelperParent { output_path };
        let elevated_session = UtilityProcessSession::spawn_process(parent)?;
        Ok(Self { elevated_session })
    }

    /// Starts recording. The helper converts the events into a profile while
    /// the recording runs.
    pub fn start_recording(
        &mut self,
        recording_props: &RecordingProps,
        profile_creation_props: &ProfileCreationProps,
        recording_mode: &RecordingMode,
        included_processes: Option<IncludedProcesses>,
        arch: &str,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let msg = StartRecordingMsg {
            recording_props: ElevatedRecordingProps::from_recording_props(
                recording_props,
                profile_creation_props,
                recording_mode,
            ),
            profile_creation_props: profile_creation_props.clone(),
            included_processes,
            arch: arch.to_string(),
            keep_etl: recording_props.keep_etl,
        };
        match self
            .elevated_session
            .send_msg_and_wait_for_response(ElevatedHelperRequestMsg::StartRecording(Box::new(msg)))
        {
            Ok(reply) => match reply {
                ElevatedHelperReplyMsg::AckStartRecording => Ok(()),
                other_msg => {
                    Err(format!("Unexpected reply to StartRecording msg: {other_msg:?}").into())
                }
            },
            Err(err) => {
                eprintln!("Could not start recording: {err}");
                std::process::exit(1);
            }
        }
    }

    /// Stops recording and waits until the helper has saved the profile to the
    /// output path. Returns the kernel and user ETL files, if they were kept.
    #[allow(clippy::type_complexity)]
    pub fn stop_recording(
        &mut self,
    ) -> Result<(Option<PathBuf>, Option<PathBuf>), Box<dyn Error + Send + Sync>> {
        let reply = self
            .elevated_session
            .send_msg_and_wait_for_response(ElevatedHelperRequestMsg::StopRecording)?;
        match reply {
            ElevatedHelperReplyMsg::AckStopRecording {
                kernel_etl,
                user_etl,
                lost_events,
                lost_buffers,
            } => {
                if lost_events != 0 || lost_buffers != 0 {
                    eprintln!(
                        "Warning: ETW lost {lost_events} events and {lost_buffers} buffers \
                         during the recording, so the profile is incomplete."
                    );
                }
                Ok((kernel_etl, user_etl))
            }
            other_msg => {
                Err(format!("Unexpected reply to StopRecording msg: {other_msg:?}").into())
            }
        }
    }

    pub fn shutdown(self) {
        self.elevated_session.shutdown()
    }
}

struct ElevatedHelper;

impl UtilityProcess for ElevatedHelper {
    const PROCESS_TYPE: &'static str = "windows-elevated-helper";
    type Child = ElevatedHelperChild;
    type Parent = ElevatedHelperParent;
    type ParentToChildMsg = ElevatedHelperRequestMsg;
    type ChildToParentMsg = ElevatedHelperReplyMsg;
}

struct ElevatedHelperParent {
    output_path: PathBuf,
}

impl UtilityProcessParent for ElevatedHelperParent {
    fn spawn_child(self, ipc_directory: &Path) {
        let self_path = std::env::current_exe().expect("Couldn't obtain path of this binary");
        // eprintln!(
        //     "Run this: {} run-elevated-helper --ipc-directory {} --output-path {}",
        //     self_path.to_string_lossy(),
        //     ipc_directory.to_string_lossy(),
        //     self.output_path.to_string_lossy()
        // );

        // let mut cmd = std::process::Command::new(&self_path);
        let mut cmd = runas::Command::new(self_path);
        cmd.arg("run-elevated-helper");

        cmd.arg("--ipc-directory");
        cmd.arg(ipc_directory);
        cmd.arg("--output-path");
        cmd.arg(expand_full_filename_with_cwd(&self.output_path));

        // Don't show a new Console window for this process.
        cmd.show(false);

        let exit_status = cmd.status().expect("Failed to execute elevated helper");
        if !exit_status.success() {
            eprintln!(
                "Failed to run elevated helper, exit status {}",
                exit_status.code().unwrap()
            );
            use crate::name::SAMPLY_NAME_PRINT_STRING;
            eprintln!("{SAMPLY_NAME_PRINT_STRING} requires Administrator privileges for profiling on Windows.");
            std::process::exit(1);
        }
    }
}

pub fn expand_full_filename_with_cwd(filename: &Path) -> PathBuf {
    if filename.is_absolute() {
        filename.to_path_buf()
    } else {
        let mut fullpath = std::env::current_dir().unwrap();
        fullpath.push(filename);
        fullpath
    }
}

struct ElevatedHelperChild {
    output_path: PathBuf,
    recorder: EtwRecorder,
    processing_thread: Option<std::thread::JoinHandle<Profile>>,
}

impl ElevatedHelperChild {
    // Runs in the helper process which has Administrator privileges.
    pub fn new(output_path: PathBuf) -> Self {
        Self {
            recorder: EtwRecorder::new(),
            output_path,
            processing_thread: None,
        }
    }
}

impl UtilityProcessChild<ElevatedHelperRequestMsg, ElevatedHelperReplyMsg> for ElevatedHelperChild {
    // Runs in the helper process which has Administrator privileges.
    fn handle_message(
        &mut self,
        msg: ElevatedHelperRequestMsg,
    ) -> Result<ElevatedHelperReplyMsg, Box<dyn Error + Send + Sync>> {
        match msg {
            ElevatedHelperRequestMsg::StartRecording(msg) => {
                let session_names =
                    self.recorder
                        .start(&self.output_path, &msg.recording_props, msg.keep_etl)?;
                self.processing_thread = Some(spawn_processing_thread(*msg, session_names));
                Ok(ElevatedHelperReplyMsg::AckStartRecording)
            }
            ElevatedHelperRequestMsg::StopRecording => {
                let stopped = self.recorder.stop()?;
                let processing_thread = self
                    .processing_thread
                    .take()
                    .ok_or("The recording wasn't running")?;
                let profile = processing_thread
                    .join()
                    .map_err(|_| "The thread that converts the events panicked")?;
                save_profile_to_file(&profile, &self.output_path)?;
                Ok(ElevatedHelperReplyMsg::AckStopRecording {
                    kernel_etl: stopped.kernel_etl,
                    user_etl: stopped.user_etl,
                    lost_events: stopped.lost_events,
                    lost_buffers: stopped.lost_buffers,
                })
            }
            ElevatedHelperRequestMsg::GetKernelModules => Err("todo".into()),
        }
    }
}

/// Converts the events of the running sessions into a profile, until the
/// sessions stop.
fn spawn_processing_thread(
    msg: StartRecordingMsg,
    session_names: Vec<&'static str>,
) -> std::thread::JoinHandle<Profile> {
    let StartRecordingMsg {
        profile_creation_props,
        mut included_processes,
        arch,
        ..
    } = msg;

    // This helper is a child process of the samply process that launches the
    // profiled command, so leave it out.
    if let Some(included_processes) = &mut included_processes {
        included_processes.excluded_pids.push(std::process::id());
    }

    let timebase = ReferenceTimestamp::from_system_time(std::time::SystemTime::now());
    std::thread::spawn(move || {
        let profile = Profile::new(
            profile_creation_props.profile_name(),
            timebase,
            // Replaced with the actual interval from the CollectionStart event.
            SamplingInterval::from_nanos(1000000),
        );
        let mut context = ProfileContext::new(
            profile,
            &arch,
            included_processes,
            profile_creation_props,
            None,
        );
        etw_gecko::process_realtime_sessions(&mut context, &session_names);
        if let Some(win_version) = winver::WindowsVersion::detect() {
            context.set_os_name(&format!("Windows {win_version}"))
        }
        context.finish()
    })
}
