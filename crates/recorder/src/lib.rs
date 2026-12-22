//! `gpu-screen-recorder` replay buffer management.

pub mod args;
pub mod discover;
pub mod error;
pub mod gsr_ipc;
pub mod process;

pub use args::{build_replay_args, format_audio_source, LaunchOptions};
pub use discover::{AudioDeviceInfo, MonitorInfo, SystemCapabilities};
pub use error::RecorderError;
pub use process::ReplayRecorder;
