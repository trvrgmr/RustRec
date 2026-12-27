#[cfg(unix)]
use std::fs::{self, File};
#[cfg(unix)]
use std::io::Write;
use std::path::Path;
#[cfg(unix)]
use std::process::Command;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

use rustrec_core::VideoCodec;
use serde::{Deserialize, Serialize};

use crate::args::format_audio_source;
use crate::error::RecorderError;

#[cfg(unix)]
const DEFAULT_GSR_BIN: &str = "gpu-screen-recorder";
#[cfg(unix)]
static DISCOVER_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub name: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub description: String,
    pub is_input: bool,
    pub is_default: bool,
}

impl AudioDeviceInfo {
    pub fn gsr_audio_arg(&self) -> String {
        format_audio_source(&self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SystemCapabilities {
    pub display_server: Option<String>,
    pub supports_app_audio: bool,
    pub gsr_version: Option<String>,
    pub gpu_vendor: Option<String>,
    pub card_path: Option<String>,
    pub video_codecs: Vec<String>,
    pub containers: Vec<String>,
    pub monitors: Vec<MonitorInfo>,
    pub supports_portal: bool,
}

impl SystemCapabilities {
    pub fn supports_codec(&self, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::Auto => !self.video_codecs.is_empty(),
            _ => self.video_codecs.iter().any(|c| c == codec.as_gsr_arg()),
        }
    }
}

fn parse_monitor_line(line: &str) -> Option<MonitorInfo> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with("/dev/") {
        return None;
    }

    let (name, res) = trimmed.split_once('|')?;
    let (w, h) = res.split_once('x')?;
    let width = w.parse::<u32>().ok()?;
    let height = h.parse::<u32>().ok()?;

    Some(MonitorInfo {
        name: name.to_string(),
        width,
        height,
    })
}

pub fn parse_info_output(stdout: &str) -> SystemCapabilities {
    let mut caps = SystemCapabilities::default();
    let mut section = "";

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(sec) = line.strip_prefix("section=") {
            section = sec;
            continue;
        }

        match section {
            "system_info" => {
                if let Some((key, val)) = line.split_once('|') {
                    match key {
                        "display_server" => caps.display_server = Some(val.to_string()),
                        "supports_app_audio" => caps.supports_app_audio = val == "yes",
                        "gsr_version" => caps.gsr_version = Some(val.to_string()),
                        _ => {}
                    }
                }
            }
            "gpu_info" => {
                if let Some((key, val)) = line.split_once('|') {
                    match key {
                        "vendor" => caps.gpu_vendor = Some(val.to_string()),
                        "card_path" => caps.card_path = Some(val.to_string()),
                        _ => {}
                    }
                }
            }
            "video_codecs" => caps.video_codecs.push(line.to_string()),
            "containers" => caps.containers.push(line.to_string()),
            "capture_options" => {
                if line == "portal" {
                    caps.supports_portal = true;
                } else if let Some(mon) = parse_monitor_line(line) {
                    caps.monitors.push(mon);
                }
            }
            _ => {}
        }
    }

    caps
}

pub fn parse_monitors_output(stdout: &str) -> Vec<MonitorInfo> {
    stdout.lines().filter_map(parse_monitor_line).collect()
}

pub fn parse_audio_devices_output(stdout: &str) -> Vec<AudioDeviceInfo> {
    stdout
        .lines()
        .filter_map(|raw_line| {
            let line = raw_line.trim();
            if line.is_empty() {
                return None;
            }
            let (id, description) = line.split_once('|')?;
            let is_default = id == "default_output" || id == "default_input";
            let is_input = id == "default_input"
                || (!id.ends_with(".monitor")
                    && id != "default_output"
                    && id.contains("input"));
            Some(AudioDeviceInfo {
                id: id.to_string(),
                description: description.to_string(),
                is_input,
                is_default,
            })
        })
        .collect()
}

pub fn parse_application_audio_output(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

#[cfg(unix)]
fn run_gsr_query(arg: &str) -> Result<String, RecorderError> {
    let output = Command::new(DEFAULT_GSR_BIN).arg(arg).output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            RecorderError::BinaryNotFound(DEFAULT_GSR_BIN.to_string())
        } else {
            RecorderError::Io(e)
        }
    })?;

    if !output.status.success() {
        return Err(RecorderError::CommandFailed {
            command: format!("{DEFAULT_GSR_BIN} {arg}"),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(unix)]
pub fn query_gsr_version() -> Result<String, RecorderError> {
    let stdout = run_gsr_query("--version")?;
    stdout
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| RecorderError::CommandFailed {
            command: format!("{DEFAULT_GSR_BIN} --version"),
            code: Some(0),
            stderr: "boş sürüm çıktısı".to_string(),
        })
}

#[cfg(unix)]
pub fn query_system_info() -> Result<SystemCapabilities, RecorderError> {
    let stdout = run_gsr_query("--info")?;
    Ok(parse_info_output(&stdout))
}

#[cfg(windows)]
pub fn query_system_info() -> Result<SystemCapabilities, RecorderError> {
    crate::windows_recorder::query_windows_system_info()
}

#[cfg(unix)]
pub fn query_system_info_cached(cache_path: &Path) -> Result<SystemCapabilities, RecorderError> {
    let version = query_gsr_version()?;

    if let Ok(content) = fs::read_to_string(cache_path) {
        if let Ok(cached) = serde_json::from_str::<SystemCapabilities>(&content) {
            if cached.gsr_version.as_deref() == Some(version.as_str()) {
                return Ok(cached);
            }
        }
    }

    let mut caps = query_system_info()?;
    if caps.gsr_version.is_none() {
        caps.gsr_version = Some(version);
    }

    if let Some(parent) = cache_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let file_name = cache_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("gsr-info.json");
    let seq = DISCOVER_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = cache_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let serialized = serde_json::to_string_pretty(&caps)?;
    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(serialized.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, cache_path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(RecorderError::Io(err));
    }

    Ok(caps)
}

#[cfg(windows)]
pub fn query_system_info_cached(_cache_path: &Path) -> Result<SystemCapabilities, RecorderError> {
    crate::windows_recorder::query_windows_system_info()
}

#[cfg(unix)]
pub fn list_monitors() -> Result<Vec<MonitorInfo>, RecorderError> {
    let stdout = run_gsr_query("--list-monitors")?;
    Ok(parse_monitors_output(&stdout))
}

#[cfg(windows)]
pub fn list_monitors() -> Result<Vec<MonitorInfo>, RecorderError> {
    Ok(crate::windows_recorder::list_windows_monitors())
}

#[cfg(unix)]
pub fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, RecorderError> {
    let stdout = run_gsr_query("--list-audio-devices")?;
    Ok(parse_audio_devices_output(&stdout))
}

#[cfg(windows)]
pub fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, RecorderError> {
    Ok(crate::windows_audio::list_audio_devices())
}

#[cfg(unix)]
pub fn list_application_audio() -> Result<Vec<String>, RecorderError> {
    let stdout = run_gsr_query("--list-application-audio")?;
    Ok(parse_application_audio_output(&stdout))
}

#[cfg(windows)]
pub fn list_application_audio() -> Result<Vec<String>, RecorderError> {
    Ok(crate::windows_audio::list_application_audio())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_INFO: &str = "\
section=system_info
display_server|wayland
supports_app_audio|yes
is_steam_deck|no
gsr_version|6.2.3
section=gpu_info
vendor|nvidia
card_path|/dev/dri/card0
section=video_codecs
h264
h264_software
hevc
hevc_hdr
hevc_10bit
h264_vulkan
hevc_vulkan
section=video_yuv444
h264
hevc
section=image_formats
jpeg
png
section=containers
mp4
mkv
webm
flv
section=capture_options
HDMI-A-2|1920x1080
eDP-1|1920x1080
region
/dev/video0|1280x720@30hz|mjpeg
portal
";

    const SAMPLE_MONITORS: &str = "\
HDMI-A-2|1920x1080
eDP-1|1920x1080
";

    const SAMPLE_AUDIO_DEVICES: &str = "\
default_output|Default output
default_input|Default input
alsa_output.pci-0000_01_00.1.hdmi-stereo.monitor|Monitor of GA107 High Definition Audio Controller Digital Stereo (HDMI) [SAMSUNG]
alsa_input.usb-0600_USBFC1S-RGB-00.mono-fallback|USBFC1S-RGB Mono
alsa_output.pci-0000_00_1f.3.analog-stereo.monitor|Monitor of Built-in Audio Analog Stereo
alsa_input.pci-0000_00_1f.3.analog-stereo|Built-in Audio Analog Stereo
bluez_output.B0_38_E2_5B_56_BD.1.monitor|Monitor of soundcore Q21i NC
";

    #[test]
    fn parse_info_extracts_capabilities_and_codecs() {
        let caps = parse_info_output(SAMPLE_INFO);
        assert_eq!(caps.display_server.as_deref(), Some("wayland"));
        assert!(caps.supports_app_audio);
        assert_eq!(caps.gsr_version.as_deref(), Some("6.2.3"));
        assert_eq!(caps.gpu_vendor.as_deref(), Some("nvidia"));
        assert_eq!(caps.card_path.as_deref(), Some("/dev/dri/card0"));
        assert!(caps.supports_portal);
        assert_eq!(caps.monitors.len(), 2);
        assert_eq!(caps.monitors[0].name, "HDMI-A-2");
        assert_eq!(caps.monitors[0].width, 1920);
        assert_eq!(caps.monitors[0].height, 1080);

        assert!(caps.supports_codec(VideoCodec::Auto));
        assert!(caps.supports_codec(VideoCodec::H264));
        assert!(caps.supports_codec(VideoCodec::Hevc));
        assert!(!caps.supports_codec(VideoCodec::Av1));
        assert!(caps.containers.contains(&"mp4".to_string()));
        assert!(caps.containers.contains(&"mkv".to_string()));
    }

    #[test]
    fn parse_monitors_extracts_all_displays() {
        let monitors = parse_monitors_output(SAMPLE_MONITORS);
        assert_eq!(
            monitors,
            vec![
                MonitorInfo {
                    name: "HDMI-A-2".to_string(),
                    width: 1920,
                    height: 1080,
                },
                MonitorInfo {
                    name: "eDP-1".to_string(),
                    width: 1920,
                    height: 1080,
                },
            ]
        );
    }

    #[test]
    fn parse_audio_devices_classifies_defaults_inputs_and_monitors() {
        let devices = parse_audio_devices_output(SAMPLE_AUDIO_DEVICES);
        assert_eq!(devices.len(), 7);

        assert!(devices[0].is_default && !devices[0].is_input);
        assert_eq!(devices[0].gsr_audio_arg(), "default_output");

        assert!(devices[1].is_default && devices[1].is_input);
        assert_eq!(devices[1].gsr_audio_arg(), "default_input");

        // HDMI monitor is output
        assert!(!devices[2].is_default && !devices[2].is_input);
        // USB mic is input
        assert!(!devices[3].is_default && devices[3].is_input);
        assert_eq!(
            devices[3].gsr_audio_arg(),
            "device:alsa_input.usb-0600_USBFC1S-RGB-00.mono-fallback"
        );
        // Bluetooth monitor is output
        assert!(!devices[6].is_default && !devices[6].is_input);
    }

    #[test]
    fn parse_application_audio_trims_and_skips_empty_lines() {
        let apps = parse_application_audio_output("Firefox\n\n  cs2  \nDiscord\n");
        assert_eq!(apps, vec!["Firefox", "cs2", "Discord"]);
    }
}
