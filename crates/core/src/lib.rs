pub const APP_NAME: &str = "rustrec";
pub const APP_DISPLAY_NAME: &str = "RustRec";

use std::path::PathBuf;
use std::process::Command;

pub mod config;
pub mod error;
pub mod ipc;
pub mod naming;
pub mod types;
pub mod updater;

pub use config::{
    AppConfig, AudioConfig, ExportConfig, GeneralConfig, HotkeyConfig, NamingConfig,
    RecorderConfig, UpdatesConfig,
};
pub use error::CoreError;
pub use ipc::{default_socket_path, IpcData, IpcRequest, IpcResponse};
pub use naming::{clip_directory, format_clip_stem, resolve_unique_clip_path, sanitize_name};
pub use types::{
    normalize_app_match_key, parse_app_list, sanitize_app_list, AppAudioTrackConfig,
    AudioStreamInfo, AudioTrackConfig, CaptureTarget, ClipMetadata, ContainerFormat,
    DesktopAudioMode, GameAliasRule, GameInfo, HudPosition, HudSize, QualityPreset, RecorderState,
    ReplayStorage, Resolution, VideoCodec,
};

/// Windows'ta arka plan alt süreçlerinin (`ffmpeg`, `ffprobe`, daemon) konsol penceresi
/// açmasını `CREATE_NO_WINDOW` bayrağıyla engeller. Diğer platformlarda etkisizdir.
#[cfg(windows)]
pub fn configure_background_command(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub fn configure_background_command(_cmd: &mut Command) {}

/// Çalıştırılabilir dosyanın yanında paketlenmiş yardımcı ikiliyi (`ffmpeg.exe`, `ffprobe.exe`)
/// arar; bulunamazsa `PATH` üzerinden kullanılmak üzere çıplak adı döner.
pub fn resolve_bundled_binary(name: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let exe_name = if name.ends_with(".exe") {
            name.to_string()
        } else {
            format!("{name}.exe")
        };
        if let Ok(cur) = std::env::current_exe() {
            if let Some(dir) = cur.parent() {
                let sibling = dir.join(&exe_name);
                if sibling.is_file() {
                    return sibling;
                }
                let nested = dir.join("bin").join(&exe_name);
                if nested.is_file() {
                    return nested;
                }
            }
        }
        PathBuf::from(exe_name)
    }
    #[cfg(not(windows))]
    {
        if let Ok(cur) = std::env::current_exe() {
            if let Some(dir) = cur.parent() {
                let sibling = dir.join(name);
                if sibling.is_file() {
                    return sibling;
                }
            }
        }
        PathBuf::from(name)
    }
}
