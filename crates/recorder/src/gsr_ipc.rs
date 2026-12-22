use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::RecorderError;

const MAX_GSR_REPLY_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GsrIpcReply {
    pub id: u64,
    pub result: String,
    pub data: Option<String>,
}

#[derive(Debug, Serialize)]
struct SaveReplayData {
    #[serde(skip_serializing_if = "Option::is_none")]
    seconds: Option<u32>,
    #[serde(rename = "restart-replay", skip_serializing_if = "Option::is_none")]
    restart_replay: Option<bool>,
}

#[derive(Debug, Serialize)]
struct GsrIpcRequest<'a, T> {
    id: u64,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<T>,
}

pub fn is_socket_alive(socket_path: &Path) -> bool {
    UnixStream::connect(socket_path).is_ok()
}

fn send_request<T: Serialize>(
    socket_path: &Path,
    req: &GsrIpcRequest<'_, T>,
    timeout: Duration,
) -> Result<GsrIpcReply, RecorderError> {
    let safe_timeout = timeout.max(Duration::from_millis(50));
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(safe_timeout))?;
    stream.set_write_timeout(Some(safe_timeout))?;

    let mut payload = serde_json::to_string(req)?;
    payload.push('\n');
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream.take(MAX_GSR_REPLY_BYTES));
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err(RecorderError::IpcError(
            "GSR IPC bağlantısı yanıt vermeden kapandı".to_string(),
        ));
    }

    let reply: GsrIpcReply = serde_json::from_str(line.trim())?;
    Ok(reply)
}

pub fn send_save_replay(
    socket_path: &Path,
    seconds: Option<u32>,
    restart_replay: Option<bool>,
    timeout: Duration,
) -> Result<PathBuf, RecorderError> {
    let data = if seconds.is_some() || restart_replay.is_some() {
        Some(SaveReplayData {
            seconds,
            restart_replay,
        })
    } else {
        None
    };

    let req = GsrIpcRequest {
        id: 1,
        name: "save-replay",
        data,
    };

    let reply = send_request(socket_path, &req, timeout)?;
    if reply.result != "ok" {
        return Err(RecorderError::IpcError(
            reply
                .data
                .unwrap_or_else(|| "save-replay başarısız oldu".to_string()),
        ));
    }

    match reply.data {
        Some(path) if !path.is_empty() => Ok(PathBuf::from(path)),
        _ => Err(RecorderError::IpcError(
            "save-replay yanıtında dosya yolu dönmedi".to_string(),
        )),
    }
}

pub fn send_stop(socket_path: &Path, timeout: Duration) -> Result<(), RecorderError> {
    let req: GsrIpcRequest<'_, ()> = GsrIpcRequest {
        id: 2,
        name: "stop",
        data: None,
    };

    let reply = send_request(socket_path, &req, timeout)?;
    if reply.result != "ok" {
        return Err(RecorderError::IpcError(
            reply.data.unwrap_or_else(|| "stop başarısız oldu".to_string()),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;
    use tempfile::TempDir;

    fn spawn_mock_server(sock_path: &Path, response: &'static str) -> thread::JoinHandle<String> {
        let listener = UnixListener::bind(sock_path).unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut received = String::new();
            reader.read_line(&mut received).unwrap();
            stream.write_all(response.as_bytes()).unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
            received
        })
    }

    #[test]
    fn send_save_replay_full_buffer_and_custom_seconds() {
        let temp = TempDir::new().unwrap();
        let sock = temp.path().join("gsr.sock");

        let probe_sock = temp.path().join("probe.sock");
        assert!(!is_socket_alive(&probe_sock));
        let _probe_listener = UnixListener::bind(&probe_sock).unwrap();
        assert!(is_socket_alive(&probe_sock));

        let handle = spawn_mock_server(
            &sock,
            r#"{"id":1,"result":"ok","data":"/tmp/Replay_1.mp4"}"#,
        );
        let path = send_save_replay(&sock, None, None, Duration::from_secs(2)).unwrap();
        assert_eq!(path, PathBuf::from("/tmp/Replay_1.mp4"));
        let raw = handle.join().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(parsed["name"], "save-replay");
        assert!(parsed.get("data").is_none());

        let sock2 = temp.path().join("gsr2.sock");
        let handle2 = spawn_mock_server(
            &sock2,
            r#"{"id":1,"result":"ok","data":"/tmp/Replay_2.mp4"}"#,
        );
        let path2 = send_save_replay(&sock2, Some(30), Some(true), Duration::from_secs(2)).unwrap();
        assert_eq!(path2, PathBuf::from("/tmp/Replay_2.mp4"));
        let raw2 = handle2.join().unwrap();
        let parsed2: serde_json::Value = serde_json::from_str(raw2.trim()).unwrap();
        assert_eq!(parsed2["data"]["seconds"], 30);
        assert_eq!(parsed2["data"]["restart-replay"], true);
    }

    #[test]
    fn send_save_replay_returns_error_reply() {
        let temp = TempDir::new().unwrap();
        let sock = temp.path().join("gsr.sock");
        let handle = spawn_mock_server(&sock, r#"{"id":1,"result":"error","data":"buffer empty"}"#);

        let err = send_save_replay(&sock, None, None, Duration::from_secs(2)).unwrap_err();
        assert!(matches!(err, RecorderError::IpcError(msg) if msg.contains("buffer empty")));
        let _ = handle.join();
    }

    #[test]
    fn send_stop_succeeds_on_ok_reply() {
        let temp = TempDir::new().unwrap();
        let sock = temp.path().join("gsr.sock");
        let handle = spawn_mock_server(&sock, r#"{"id":2,"result":"ok"}"#);

        send_stop(&sock, Duration::from_secs(2)).unwrap();
        let raw = handle.join().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(parsed["name"], "stop");
    }

    #[test]
    fn send_request_handles_zero_timeout_and_stalled_peer() {
        let temp = TempDir::new().unwrap();
        let sock = temp.path().join("stall.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let handle = thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_millis(250));
        });

        let err = send_stop(&sock, Duration::ZERO).unwrap_err();
        assert!(matches!(err, RecorderError::Io(_)));
        let _ = handle.join();
    }
}
