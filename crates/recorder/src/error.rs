use thiserror::Error;

#[derive(Debug, Error)]
pub enum RecorderError {
    #[error("Kayıt aracı bulunamadı: {0}")]
    BinaryNotFound(String),

    #[error("Kayıt süreci zaten çalışıyor (pid: {pid})")]
    AlreadyRunning { pid: u32 },

    #[error("Kayıt süreci çalışmıyor")]
    NotRunning,

    #[error("Komut başarısız oldu ({command}, çıkış kodu: {code:?}): {stderr}")]
    CommandFailed {
        command: String,
        code: Option<i32>,
        stderr: String,
    },

    #[error("Geçersiz yapılandırma: {0}")]
    InvalidConfig(#[from] rustrec_core::CoreError),

    #[error("Süreç {pid} için {signal} sinyali gönderilemedi: {source}")]
    SignalFailed {
        signal: &'static str,
        pid: u32,
        #[source]
        source: std::io::Error,
    },

    #[error("IPC soketi yapılandırılmamış")]
    IpcNotConfigured,

    #[cfg(not(windows))]
    #[error("GSR IPC hatası: {0}")]
    IpcError(String),

    #[cfg(windows)]
    #[error("Kayıt hatası: {0}")]
    IpcError(String),

    #[error("Kayıt süreci beklenmedik şekilde kapandı (çıkış kodu: {code:?}): {stderr}")]
    ProcessExitedEarly { code: Option<i32>, stderr: String },

    #[error("I/O hatası: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON hatası: {0}")]
    Json(#[from] serde_json::Error),
}
