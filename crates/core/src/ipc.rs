use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::types::{ClipMetadata, RecorderState};
#[cfg(not(windows))]
use crate::APP_NAME;

pub fn default_socket_path() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(r"\\.\pipe\rustrec-daemon")
    }
    #[cfg(not(windows))]
    {
        dirs::runtime_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(APP_NAME)
            .join("daemon.sock")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    GetStatus,
    StartReplay,
    StopReplay,
    ToggleReplay,
    StartManualRecord,
    StopManualRecord,
    ToggleManualRecord,
    SaveClip { seconds: Option<u32> },
    ToggleMicMute,
    PostSaveHook { raw_path: PathBuf, save_type: String },
    ReloadConfig,
    Shutdown,
}

impl IpcRequest {
    pub fn to_json_line(&self) -> Result<String, serde_json::Error> {
        let mut line = serde_json::to_string(self)?;
        line.push('\n');
        Ok(line)
    }

    pub fn from_json_line(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line.trim())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum IpcResponse {
    Ok { data: IpcData },
    Error { message: String },
}

impl IpcResponse {
    pub fn to_json_line(&self) -> Result<String, serde_json::Error> {
        let mut line = serde_json::to_string(self)?;
        line.push('\n');
        Ok(line)
    }

    pub fn from_json_line(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line.trim())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcData {
    Pong,
    Status {
        state: RecorderState,
        replay_seconds: u32,
        clips_dir: PathBuf,
        #[serde(default)]
        mic_muted: bool,
        #[serde(default)]
        manual_recording: bool,
        #[serde(default)]
        manual_started_at: Option<DateTime<Utc>>,
    },
    MicMuteState {
        muted: bool,
    },
    ClipSaved {
        clip: Box<ClipMetadata>,
    },
    Ack,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AudioStreamInfo, GameInfo};
    use chrono::Utc;

    #[test]
    fn request_ndjson_roundtrip_all_variants() {
        let requests = vec![
            IpcRequest::Ping,
            IpcRequest::GetStatus,
            IpcRequest::StartReplay,
            IpcRequest::StopReplay,
            IpcRequest::ToggleReplay,
            IpcRequest::StartManualRecord,
            IpcRequest::StopManualRecord,
            IpcRequest::ToggleManualRecord,
            IpcRequest::SaveClip { seconds: None },
            IpcRequest::SaveClip { seconds: Some(30) },
            IpcRequest::ToggleMicMute,
            IpcRequest::PostSaveHook {
                raw_path: PathBuf::from("/tmp/raw.mp4"),
                save_type: "replay".to_string(),
            },
            IpcRequest::ReloadConfig,
            IpcRequest::Shutdown,
        ];

        for req in requests {
            let line = req.to_json_line().unwrap();
            assert!(line.ends_with('\n'));
            assert_eq!(line.trim().matches('\n').count(), 0);
            let parsed = IpcRequest::from_json_line(&line).unwrap();
            assert_eq!(req, parsed);
        }
    }

    #[test]
    fn response_ndjson_roundtrip_all_variants() {
        let sample_clip = ClipMetadata {
            id: "abc123".to_string(),
            file_path: PathBuf::from("/home/yunus/Videos/CS2/CS2-21-12-26.mp4"),
            thumbnail_path: Some(PathBuf::from("/home/yunus/.cache/rustrec/thumbnails/abc123.jpg")),
            game: GameInfo {
                name: "Counter-Strike 2".to_string(),
                folder_name: "Counter-Strike 2".to_string(),
                steam_app_id: Some(730),
                window_class: Some("cs2".to_string()),
                window_title: Some("Counter-Strike 2".to_string()),
                pid: Some(12345),
            },
            created_at: Utc::now(),
            duration_secs: 120.5,
            width: 1920,
            height: 1080,
            fps: 60.0,
            file_size_bytes: 52_428_800,
            video_codec: "h264".to_string(),
            audio_streams: vec![
                AudioStreamInfo {
                    index: 1,
                    codec: "opus".to_string(),
                    channels: 2,
                    sample_rate: 48000,
                    title: Some("Oyun / Masaüstü".to_string()),
                },
                AudioStreamInfo {
                    index: 2,
                    codec: "opus".to_string(),
                    channels: 2,
                    sample_rate: 48000,
                    title: Some("Mikrofon".to_string()),
                },
            ],
            favorite: false,
            description: String::new(),
            tags: Vec::new(),
        };

        let responses = vec![
            IpcResponse::Ok {
                data: IpcData::Pong,
            },
            IpcResponse::Ok {
                data: IpcData::Status {
                    state: RecorderState::Recording {
                        started_at: Utc::now(),
                        pid: 4242,
                    },
                    replay_seconds: 120,
                    clips_dir: PathBuf::from("/home/yunus/Videos"),
                    mic_muted: true,
                    manual_recording: false,
                    manual_started_at: None,
                },
            },
            IpcResponse::Ok {
                data: IpcData::Status {
                    state: RecorderState::Recording {
                        started_at: Utc::now(),
                        pid: 4243,
                    },
                    replay_seconds: 120,
                    clips_dir: PathBuf::from("/home/yunus/Videos"),
                    mic_muted: false,
                    manual_recording: true,
                    manual_started_at: Some(Utc::now()),
                },
            },
            IpcResponse::Ok {
                data: IpcData::MicMuteState { muted: true },
            },
            IpcResponse::Ok {
                data: IpcData::MicMuteState { muted: false },
            },
            IpcResponse::Ok {
                data: IpcData::ClipSaved {
                    clip: Box::new(sample_clip),
                },
            },
            IpcResponse::Ok { data: IpcData::Ack },
            IpcResponse::Error {
                message: "kayıt aktif değil".to_string(),
            },
        ];

        for resp in responses {
            let line = resp.to_json_line().unwrap();
            assert!(line.ends_with('\n'));
            let parsed = IpcResponse::from_json_line(&line).unwrap();
            assert_eq!(resp, parsed);
        }
    }

    #[test]
    fn legacy_status_json_defaults_mic_muted_false() {
        let legacy = r#"{"result":"ok","data":{"kind":"status","state":{"state":"stopped"},"replay_seconds":120,"clips_dir":"/home/yunus/Videos"}}"#;
        let parsed = IpcResponse::from_json_line(legacy).unwrap();
        assert_eq!(
            parsed,
            IpcResponse::Ok {
                data: IpcData::Status {
                    state: RecorderState::Stopped,
                    replay_seconds: 120,
                    clips_dir: PathBuf::from("/home/yunus/Videos"),
                    mic_muted: false,
                    manual_recording: false,
                    manual_started_at: None,
                },
            }
        );
    }

    #[test]
    fn legacy_status_json_with_mic_muted_defaults_manual_fields() {
        let legacy = r#"{"result":"ok","data":{"kind":"status","state":{"state":"stopped"},"replay_seconds":90,"clips_dir":"/home/yunus/Videos","mic_muted":true}}"#;
        let parsed = IpcResponse::from_json_line(legacy).unwrap();
        assert_eq!(
            parsed,
            IpcResponse::Ok {
                data: IpcData::Status {
                    state: RecorderState::Stopped,
                    replay_seconds: 90,
                    clips_dir: PathBuf::from("/home/yunus/Videos"),
                    mic_muted: true,
                    manual_recording: false,
                    manual_started_at: None,
                },
            }
        );
    }
}
