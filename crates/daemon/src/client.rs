use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use rustrec_core::{IpcRequest, IpcResponse};

use crate::error::DaemonError;

const MAX_IPC_RESPONSE_BYTES: u64 = 1024 * 1024;

/// Senkron IPC istemcisi (Linux: Unix domain socket, Windows: Named Pipe).
#[cfg(unix)]
pub fn send_request(
    socket_path: &Path,
    request: &IpcRequest,
    timeout: Duration,
) -> Result<IpcResponse, DaemonError> {
    let safe_timeout = timeout.max(Duration::from_millis(50));
    let mut stream = UnixStream::connect(socket_path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            DaemonError::NotRunning
        }
        _ => DaemonError::Io(err),
    })?;

    stream.set_read_timeout(Some(safe_timeout))?;
    stream.set_write_timeout(Some(safe_timeout))?;

    let payload = request.to_json_line()?;
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream.take(MAX_IPC_RESPONSE_BYTES));
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err(DaemonError::IpcProtocol(
            "Daemon yanıt vermeden bağlantıyı kapattı".to_string(),
        ));
    }

    let response = IpcResponse::from_json_line(&line)?;
    Ok(response)
}

#[cfg(windows)]
pub fn send_request(
    socket_path: &Path,
    request: &IpcRequest,
    timeout: Duration,
) -> Result<IpcResponse, DaemonError> {
    use std::fs::OpenOptions;
    use std::time::Instant;

    let safe_timeout = timeout.max(Duration::from_millis(50));
    let deadline = Instant::now() + safe_timeout;
    let mut stream = loop {
        match OpenOptions::new().read(true).write(true).open(socket_path) {
            Ok(f) => break f,
            Err(err) => {
                // ERROR_PIPE_BUSY (231): wait briefly until server creates next instance.
                if err.raw_os_error() == Some(231) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(15));
                    continue;
                }
                return match err.kind() {
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
                        Err(DaemonError::NotRunning)
                    }
                    _ => Err(DaemonError::Io(err)),
                };
            }
        }
    };

    let payload = request.to_json_line()?;
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream.take(MAX_IPC_RESPONSE_BYTES));
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err(DaemonError::IpcProtocol(
            "Daemon yanıt vermeden bağlantıyı kapattı".to_string(),
        ));
    }

    let response = IpcResponse::from_json_line(&line)?;
    Ok(response)
}

pub fn start_manual_record(
    socket_path: &Path,
    timeout: Duration,
) -> Result<IpcResponse, DaemonError> {
    send_request(socket_path, &IpcRequest::StartManualRecord, timeout)
}

pub fn stop_manual_record(
    socket_path: &Path,
    timeout: Duration,
) -> Result<IpcResponse, DaemonError> {
    send_request(socket_path, &IpcRequest::StopManualRecord, timeout)
}

pub fn toggle_manual_record(
    socket_path: &Path,
    timeout: Duration,
) -> Result<IpcResponse, DaemonError> {
    send_request(socket_path, &IpcRequest::ToggleManualRecord, timeout)
}
