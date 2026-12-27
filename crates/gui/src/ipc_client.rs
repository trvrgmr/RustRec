use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rustrec_core::{ClipMetadata, IpcData, IpcRequest, IpcResponse, RecorderState};
use rustrec_daemon::client;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonStatusSnapshot {
    Online {
        state: RecorderState,
        replay_seconds: u32,
        manual_recording: bool,
        manual_started_at: Option<DateTime<Utc>>,
    },
    Offline,
}

pub fn fetch_status(socket_path: &Path) -> DaemonStatusSnapshot {
    match client::send_request(socket_path, &IpcRequest::GetStatus, Duration::from_secs(2)) {
        Ok(IpcResponse::Ok {
            data:
                IpcData::Status {
                    state,
                    replay_seconds,
                    manual_recording,
                    manual_started_at,
                    ..
                },
        }) => DaemonStatusSnapshot::Online {
            state,
            replay_seconds,
            manual_recording,
            manual_started_at,
        },
        _ => DaemonStatusSnapshot::Offline,
    }
}

pub fn start_replay(socket_path: &Path) -> Result<RecorderState, String> {
    match client::send_request(socket_path, &IpcRequest::StartReplay, Duration::from_secs(10)) {
        Ok(IpcResponse::Ok {
            data: IpcData::Status { state, .. },
        }) => Ok(state),
        Ok(IpcResponse::Error { message }) => Err(message),
        Ok(_) => Err("Beklenmeyen daemon yanıtı".to_string()),
        Err(err) => Err(err.to_string()),
    }
}

pub fn stop_replay(socket_path: &Path) -> Result<(), String> {
    match client::send_request(socket_path, &IpcRequest::StopReplay, Duration::from_secs(10)) {
        Ok(IpcResponse::Ok { .. }) => Ok(()),
        Ok(IpcResponse::Error { message }) => Err(message),
        Err(err) => Err(err.to_string()),
    }
}

pub fn save_clip(socket_path: &Path, seconds: Option<u32>) -> Result<ClipMetadata, String> {
    match client::send_request(
        socket_path,
        &IpcRequest::SaveClip { seconds },
        Duration::from_secs(30),
    ) {
        Ok(IpcResponse::Ok {
            data: IpcData::ClipSaved { clip },
        }) => Ok(*clip),
        Ok(IpcResponse::Error { message }) => Err(message),
        Ok(_) => Err("Beklenmeyen daemon yanıtı".to_string()),
        Err(err) => Err(err.to_string()),
    }
}

pub fn reload_config(socket_path: &Path) -> Result<(), String> {
    match client::send_request(socket_path, &IpcRequest::ReloadConfig, Duration::from_secs(15)) {
        Ok(IpcResponse::Ok { .. }) => Ok(()),
        Ok(IpcResponse::Error { message }) => Err(message),
        Err(err) => Err(err.to_string()),
    }
}

pub fn start_manual_record(socket_path: &Path) -> Result<(), String> {
    match client::start_manual_record(socket_path, Duration::from_secs(10)) {
        Ok(IpcResponse::Ok { .. }) => Ok(()),
        Ok(IpcResponse::Error { message }) => Err(message),
        Err(err) => Err(err.to_string()),
    }
}

pub fn stop_manual_record(socket_path: &Path) -> Result<Option<ClipMetadata>, String> {
    match client::stop_manual_record(socket_path, Duration::from_secs(30)) {
        Ok(IpcResponse::Ok {
            data: IpcData::ClipSaved { clip },
        }) => Ok(Some(*clip)),
        Ok(IpcResponse::Ok { .. }) => Ok(None),
        Ok(IpcResponse::Error { message }) => Err(message),
        Err(err) => Err(err.to_string()),
    }
}

#[allow(dead_code)]
pub fn toggle_manual_record(socket_path: &Path) -> Result<bool, String> {
    match client::toggle_manual_record(socket_path, Duration::from_secs(30)) {
        Ok(IpcResponse::Ok {
            data:
                IpcData::Status {
                    manual_recording, ..
                },
        }) => Ok(manual_recording),
        Ok(IpcResponse::Ok { .. }) => Ok(false),
        Ok(IpcResponse::Error { message }) => Err(message),
        Err(err) => Err(err.to_string()),
    }
}

/// Daemon kapalıyken arka planda `rustrec daemon` başlatmayı dener.
pub fn spawn_daemon_background() -> Result<(), String> {
    let sibling_cli = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("rustrec")))
        .filter(|p| p.exists());

    let bin = sibling_cli.unwrap_or_else(|| PathBuf::from("rustrec"));
    Command::new(&bin)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Daemon başlatılamadı ({}): {e}", bin.display()))?;
    Ok(())
}
