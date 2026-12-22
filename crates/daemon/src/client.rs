use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use rustrec_core::{IpcRequest, IpcResponse};

use crate::error::DaemonError;

const MAX_IPC_RESPONSE_BYTES: u64 = 1024 * 1024;

/// Senkron Unix domain socket istemcisi (CLI kısayol çağrılarında sıfır Tokio açılış maliyeti).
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
