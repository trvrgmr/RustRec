use thiserror::Error;

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("Medya aracı bulunamadı: {0}")]
    BinaryNotFound(String),

    #[error("Komut başarısız oldu ({command}, çıkış kodu: {code:?}): {stderr}")]
    CommandFailed {
        command: String,
        code: Option<i32>,
        stderr: String,
    },

    #[error("Geçersiz ffprobe çıktısı: {0}")]
    InvalidProbeOutput(String),

    #[error("Geçersiz aralık: {0}")]
    InvalidRange(String),

    #[error("İşlem iptal edildi")]
    Cancelled,

    #[error("I/O hatası: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON hatası: {0}")]
    Json(#[from] serde_json::Error),
}
