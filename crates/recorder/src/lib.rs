//! Instant replay buffer management (Linux `gpu-screen-recorder`, Windows FFmpeg DXGI + WASAPI).

pub mod args;
pub mod discover;
pub mod error;
#[cfg(unix)]
pub mod gsr_ipc;
pub mod mic_monitor;
pub mod process;
#[cfg(windows)]
pub mod windows_audio;
#[cfg(windows)]
pub mod windows_recorder;

pub use args::{build_manual_record_args, build_replay_args, format_audio_source, LaunchOptions};
pub use discover::{AudioDeviceInfo, MonitorInfo, SystemCapabilities};
pub use error::RecorderError;
pub use mic_monitor::{
    apply_mic_dsp_s16le, compute_pcm_s16le_level, MicDspSettings, MicGateState, MicLevelMonitor,
};
#[cfg(unix)]
pub use process::{ManualRecorder, ReplayRecorder};
#[cfg(windows)]
pub use windows_recorder::{ManualRecorder, ReplayRecorder};
