use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("I/O hatası: {0}")]
    Io(#[from] std::io::Error),

    #[error("Yapılandırma dosyası ayrıştırılamadı: {0}")]
    ConfigParse(#[from] toml::de::Error),

    #[error("Yapılandırma dosyası serileştirilemedi: {0}")]
    ConfigSerialize(#[from] toml::ser::Error),

    #[error("Geçersiz yapılandırma: {0}")]
    InvalidConfig(String),

    #[error("Kullanıcı yapılandırma dizini ($XDG_CONFIG_HOME / $HOME) bulunamadı")]
    ConfigDirUnavailable,
}
