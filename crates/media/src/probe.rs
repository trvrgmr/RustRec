use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use rustrec_core::AudioStreamInfo;
use serde::Deserialize;

use crate::error::MediaError;
use crate::progress::ffmpeg_path_arg;

const FFPROBE_BIN: &str = "ffprobe";

#[derive(Debug, Clone, PartialEq)]
pub struct ProbeResult {
    pub duration_secs: f64,
    pub file_size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub video_codec: String,
    pub audio_streams: Vec<AudioStreamInfo>,
}

#[derive(Debug, Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    format: FfprobeFormat,
    #[serde(default)]
    streams: Vec<FfprobeStream>,
}

#[derive(Debug, Default, Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
    size: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeStream {
    #[serde(default)]
    index: u32,
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    channels: Option<u32>,
    sample_rate: Option<String>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

/// `"60/1"`, `"60000/1001"` veya `"0/0"` gibi kesirli FPS ifadelerini `f64` değerine çevirir.
pub fn parse_frame_rate(raw: &str) -> f64 {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return 0.0;
    }

    if let Some((num_s, den_s)) = trimmed.split_once('/') {
        let Ok(num) = num_s.parse::<f64>() else {
            return 0.0;
        };
        let Ok(den) = den_s.parse::<f64>() else {
            return 0.0;
        };
        if den <= 0.0 || !num.is_finite() || !den.is_finite() {
            0.0
        } else {
            num / den
        }
    } else {
        trimmed.parse::<f64>().ok().filter(|v| v.is_finite()).unwrap_or(0.0)
    }
}

pub fn parse_ffprobe_json(json: &str, fallback_file_size: u64) -> Result<ProbeResult, MediaError> {
    let parsed: FfprobeOutput = serde_json::from_str(json)
        .map_err(|e| MediaError::InvalidProbeOutput(e.to_string()))?;

    let duration_secs = parsed
        .format
        .duration
        .as_deref()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);

    let file_size_bytes = parsed
        .format
        .size
        .as_deref()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(fallback_file_size);

    let mut width = 0;
    let mut height = 0;
    let mut fps = 0.0;
    let mut video_codec = String::new();
    let mut saw_video = false;
    let mut audio_streams = Vec::new();

    for stream in parsed.streams {
        match stream.codec_type.as_deref() {
            Some("video") if !saw_video => {
                saw_video = true;
                width = stream.width.unwrap_or(0);
                height = stream.height.unwrap_or(0);
                video_codec = stream.codec_name.unwrap_or_default();
                let avg = stream
                    .avg_frame_rate
                    .as_deref()
                    .map(parse_frame_rate)
                    .unwrap_or(0.0);
                fps = if avg > 0.0 {
                    avg
                } else {
                    stream
                        .r_frame_rate
                        .as_deref()
                        .map(parse_frame_rate)
                        .unwrap_or(0.0)
                };
            }
            Some("audio") => {
                let sample_rate = stream
                    .sample_rate
                    .as_deref()
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);
                let title = stream
                    .tags
                    .get("title")
                    .or_else(|| stream.tags.get("TITLE"))
                    .or_else(|| stream.tags.get("name"))
                    .or_else(|| stream.tags.get("NAME"))
                    .or_else(|| {
                        stream
                            .tags
                            .get("handler_name")
                            .filter(|h| !h.eq_ignore_ascii_case("SoundHandler"))
                    })
                    .cloned();
                audio_streams.push(AudioStreamInfo {
                    index: stream.index,
                    codec: stream.codec_name.unwrap_or_default(),
                    channels: stream.channels.unwrap_or(0),
                    sample_rate,
                    title,
                });
            }
            _ => {}
        }
    }

    Ok(ProbeResult {
        duration_secs,
        file_size_bytes,
        width,
        height,
        fps,
        video_codec,
        audio_streams,
    })
}

pub fn probe_video(path: &Path) -> Result<ProbeResult, MediaError> {
    let fallback_size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);

    let ffprobe = rustrec_core::resolve_bundled_binary(FFPROBE_BIN);
    let mut cmd = Command::new(&ffprobe);
    rustrec_core::configure_background_command(&mut cmd);
    let output = cmd
        .args(["-v", "quiet", "-print_format", "json", "-show_format", "-show_streams"])
        .arg(ffmpeg_path_arg(path))
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                MediaError::BinaryNotFound(FFPROBE_BIN.to_string())
            } else {
                MediaError::Io(e)
            }
        })?;

    if !output.status.success() {
        return Err(MediaError::CommandFailed {
            command: format!("{FFPROBE_BIN} {}", path.display()),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_ffprobe_json(&stdout, fallback_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_frame_rate_cases() {
        assert!((parse_frame_rate("60/1") - 60.0).abs() < 1e-6);
        assert!((parse_frame_rate("60000/1001") - 59.94005994).abs() < 1e-4);
        assert_eq!(parse_frame_rate("0/0"), 0.0);
        assert_eq!(parse_frame_rate(""), 0.0);
        assert!((parse_frame_rate("30") - 30.0).abs() < 1e-6);
    }

    #[test]
    fn parse_ffprobe_json_two_audio_streams() {
        let json = r#"{
            "format": {
                "duration": "12.500000",
                "size": "4096000"
            },
            "streams": [
                {
                    "index": 0,
                    "codec_type": "video",
                    "codec_name": "h264",
                    "width": 1920,
                    "height": 1080,
                    "avg_frame_rate": "0/0",
                    "r_frame_rate": "60/1"
                },
                {
                    "index": 1,
                    "codec_type": "audio",
                    "codec_name": "opus",
                    "channels": 2,
                    "sample_rate": "48000",
                    "tags": { "title": "Oyun / Masaüstü" }
                },
                {
                    "index": 2,
                    "codec_type": "audio",
                    "codec_name": "opus",
                    "channels": 2,
                    "sample_rate": "48000",
                    "tags": { "title": "Mikrofon" }
                }
            ]
        }"#;

        let res = parse_ffprobe_json(json, 0).unwrap();
        assert!((res.duration_secs - 12.5).abs() < 1e-6);
        assert_eq!(res.file_size_bytes, 4_096_000);
        assert_eq!(res.width, 1920);
        assert_eq!(res.height, 1080);
        assert!((res.fps - 60.0).abs() < 1e-6);
        assert_eq!(res.video_codec, "h264");
        assert_eq!(res.audio_streams.len(), 2);
        assert_eq!(res.audio_streams[0].title.as_deref(), Some("Oyun / Masaüstü"));
        assert_eq!(res.audio_streams[1].title.as_deref(), Some("Mikrofon"));
    }
}
