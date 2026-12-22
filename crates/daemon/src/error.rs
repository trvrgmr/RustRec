use std::path::PathBuf;

use rustrec_core::CoreError;
use rustrec_media::MediaError;
use rustrec_recorder::RecorderError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("RustRec daemon zaten çalışıyor ({0})")]
    AlreadyRunning(PathBuf),

    #[error("Çekirdek hatası: {0}")]
    Core(#[from] CoreError),

    #[error("Kayıt motoru hatası: {0}")]
    Recorder(#[from] RecorderError),

    #[error("Medya işleme hatası: {0}")]
    Media(#[from] MediaError),

    #[error("RustRec daemon çalışmıyor")]
    NotRunning,

    #[error("IPC protokol hatası: {0}")]
    IpcProtocol(String),

    #[error("I/O hatası: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON hatası: {0}")]
    Json(#[from] serde_json::Error),
}
