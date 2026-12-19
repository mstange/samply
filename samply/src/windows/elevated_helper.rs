use std::error::Error;
use std::path::{Path, PathBuf};

use serde_derive::{Deserialize, Serialize};

use super::etw_session::EtwRecorder;
use super::utility_process::{
    run_child, UtilityProcess, UtilityProcessChild, UtilityProcessParent, UtilityProcessSession,
};
use crate::shared::prop_types::{
    CoreClrProfileProps, ProfileCreationProps, RecordingMode, RecordingProps,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "c")]
enum ElevatedHelperRequestMsg {
    StartRecording(ElevatedRecordingProps),
    StopRecording,
    GetKernelModules,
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
    AckStopRecording {
        kernel_output_file: PathBuf,
        user_output_file: Option<PathBuf>,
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

    pub fn start_recording(
        &mut self,
        recording_props: &RecordingProps,
        profile_creation_props: &ProfileCreationProps,
        recording_mode: &RecordingMode,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let props = ElevatedRecordingProps::from_recording_props(
            recording_props,
            profile_creation_props,
            recording_mode,
        );
        match self
            .elevated_session
            .send_msg_and_wait_for_response(ElevatedHelperRequestMsg::StartRecording(props))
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

    pub fn stop_recording(
        &mut self,
    ) -> Result<(PathBuf, Option<PathBuf>), Box<dyn Error + Send + Sync>> {
        let reply = self
            .elevated_session
            .send_msg_and_wait_for_response(ElevatedHelperRequestMsg::StopRecording)?;
        match reply {
            ElevatedHelperReplyMsg::AckStopRecording {
                kernel_output_file,
                user_output_file,
            } => Ok((kernel_output_file, user_output_file)),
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
}

impl ElevatedHelperChild {
    // Runs in the helper process which has Administrator privileges.
    pub fn new(output_path: PathBuf) -> Self {
        Self {
            recorder: EtwRecorder::new(),
            output_path,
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
            ElevatedHelperRequestMsg::StartRecording(props) => {
                self.recorder.start(&self.output_path, &props)?;
                Ok(ElevatedHelperReplyMsg::AckStartRecording)
            }
            ElevatedHelperRequestMsg::StopRecording => {
                let (kernel_output_file, user_output_file) = self.recorder.stop()?;
                Ok(ElevatedHelperReplyMsg::AckStopRecording {
                    kernel_output_file,
                    user_output_file,
                })
            }
            ElevatedHelperRequestMsg::GetKernelModules => Err("todo".into()),
        }
    }
}
