use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    #[default]
    Auto,
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    pub fn as_gsr_arg(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerFormat {
    #[default]
    Mp4,
    Mkv,
}

impl ContainerFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
        }
    }

    pub fn extension(self) -> &'static str {
        self.as_str()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplayStorage {
    #[default]
    Ram,
    Disk,
}

impl ReplayStorage {
    pub fn as_gsr_arg(self) -> &'static str {
        match self {
            Self::Ram => "ram",
            Self::Disk => "disk",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityPreset {
    Medium,
    High,
    #[default]
    VeryHigh,
    Ultra,
}

impl QualityPreset {
    pub fn as_gsr_arg(self) -> &'static str {
        match self {
            Self::Medium => "medium",
            Self::High => "high",
            Self::VeryHigh => "very_high",
            Self::Ultra => "ultra",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "lowercase")]
pub enum CaptureTarget {
    #[default]
    Screen,
    Monitor(String),
    Portal,
}

impl CaptureTarget {
    pub fn as_gsr_arg(&self) -> &str {
        match self {
            Self::Screen => "screen",
            Self::Monitor(name) => name.as_str(),
            Self::Portal => "portal",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl Resolution {
    pub fn as_gsr_arg(self) -> String {
        format!("{}x{}", self.width, self.height)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioTrackConfig {
    pub enabled: bool,
    pub source: String,
    pub label: String,
}

impl Default for AudioTrackConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            source: "default_output".to_string(),
            label: "Oyun / Masaüstü".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopAudioMode {
    #[default]
    AllDesktop,
    ExcludeApps,
    IncludeApps,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppAudioTrackConfig {
    pub enabled: bool,
    pub apps: Vec<String>,
    pub label: String,
    pub exclude_from_desktop: bool,
}

impl Default for AppAudioTrackConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            apps: Vec::new(),
            label: "Sohbet / Uygulama".to_string(),
            exclude_from_desktop: true,
        }
    }
}

/// Uygulama adı karşılaştırması için boşlukları ve sonda kalan `.exe` uzantısını
/// büyük/küçük harf duyarsız şekilde temizler.
pub fn normalize_app_match_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_exe = trimmed
        .strip_suffix(".exe")
        .or_else(|| trimmed.strip_suffix(".EXE"))
        .or_else(|| {
            let lower = trimmed.to_ascii_lowercase();
            lower
                .strip_suffix(".exe")
                .map(|prefix| &trimmed[..prefix.len()])
        })
        .unwrap_or(trimmed);
    without_exe.trim().to_ascii_lowercase()
}

/// Virgül, noktalı virgül veya satır sonuyla ayrılmış uygulama listesini ayrıştırıp
/// tekrarları (büyük/küçük harf ve `.exe` farkını yok sayarak) temizler.
pub fn parse_app_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for part in raw.split([',', ';', '\n']) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = normalize_app_match_key(trimmed);
        if key.is_empty() {
            continue;
        }
        if seen.insert(key) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Mevcut uygulama adı dilimini boş değerlerden ve tekrarlardan arındırır.
pub fn sanitize_app_list(apps: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in apps {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = normalize_app_match_key(trimmed);
        if key.is_empty() {
            continue;
        }
        if seen.insert(key) {
            out.push(trimmed.to_string());
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameAliasRule {
    pub pattern: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameInfo {
    pub name: String,
    pub folder_name: String,
    pub steam_app_id: Option<u32>,
    pub window_class: Option<String>,
    pub window_title: Option<String>,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioStreamInfo {
    pub index: u32,
    pub codec: String,
    pub channels: u32,
    pub sample_rate: u32,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudPosition {
    #[default]
    TopRight,
    TopLeft,
    BottomRight,
    BottomLeft,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudSize {
    Compact,
    #[default]
    Normal,
    Large,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipMetadata {
    pub id: String,
    pub file_path: PathBuf,
    pub thumbnail_path: Option<PathBuf>,
    pub game: GameInfo,
    pub created_at: DateTime<Utc>,
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub file_size_bytes: u64,
    pub video_codec: String,
    pub audio_streams: Vec<AudioStreamInfo>,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RecorderState {
    #[default]
    Stopped,
    Starting,
    Recording {
        started_at: DateTime<Utc>,
        pid: u32,
    },
    Error {
        message: String,
    },
}
