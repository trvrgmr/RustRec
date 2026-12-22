pub const APP_NAME: &str = "rustrec";
pub const APP_DISPLAY_NAME: &str = "RustRec";

pub mod config;
pub mod error;
pub mod ipc;
pub mod naming;
pub mod types;

pub use config::{
    AppConfig, AudioConfig, ExportConfig, GeneralConfig, HotkeyConfig, NamingConfig, RecorderConfig,
};
pub use error::CoreError;
pub use ipc::{default_socket_path, IpcData, IpcRequest, IpcResponse};
pub use naming::{clip_directory, format_clip_stem, resolve_unique_clip_path, sanitize_name};
pub use types::{
    AudioStreamInfo, AudioTrackConfig, CaptureTarget, ClipMetadata, ContainerFormat, GameInfo,
    HudPosition, QualityPreset, RecorderState, ReplayStorage, Resolution, VideoCodec,
};
