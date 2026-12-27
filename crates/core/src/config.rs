use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

static CONFIG_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

use crate::error::CoreError;
use crate::types::{
    AppAudioTrackConfig, AudioTrackConfig, CaptureTarget, ContainerFormat, DesktopAudioMode,
    GameAliasRule, HudPosition, HudSize, QualityPreset, ReplayStorage, Resolution, VideoCodec,
};
use crate::APP_NAME;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub clips_dir: PathBuf,
    pub thumbnail_cache_dir: PathBuf,
    pub temp_dir: PathBuf,
    pub notifications_enabled: bool,
    pub notification_sound_path: Option<PathBuf>,
    pub autostart_replay: bool,
    pub start_menu_shortcut: bool,
    pub hud_overlay_enabled: bool,
    pub hud_position: HudPosition,
    pub hud_opacity: u8,
    pub hud_duration_ms: u32,
    pub hud_size: HudSize,
    pub hud_show_details: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        let clips_dir = dirs::video_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Videos")))
            .unwrap_or_else(|| PathBuf::from("Videos"));
        let cache_root = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(APP_NAME);

        Self {
            clips_dir,
            thumbnail_cache_dir: cache_root.join("thumbnails"),
            temp_dir: cache_root.join("tmp"),
            notifications_enabled: true,
            notification_sound_path: None,
            autostart_replay: false,
            start_menu_shortcut: true,
            hud_overlay_enabled: true,
            hud_position: HudPosition::TopRight,
            hud_opacity: 78,
            hud_duration_ms: 2500,
            hud_size: HudSize::Normal,
            hud_show_details: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecorderConfig {
    pub replay_seconds: u32,
    pub fps: u32,
    pub resolution: Resolution,
    pub codec: VideoCodec,
    pub container: ContainerFormat,
    pub quality: QualityPreset,
    pub replay_storage: ReplayStorage,
    pub capture_target: CaptureTarget,
    pub record_cursor: bool,
    pub restart_replay_on_save: bool,
}

impl Default for RecorderConfig {
    fn default() -> Self {
        Self {
            replay_seconds: 120,
            fps: 60,
            resolution: Resolution::default(),
            codec: VideoCodec::Auto,
            container: ContainerFormat::Mp4,
            quality: QualityPreset::VeryHigh,
            replay_storage: ReplayStorage::Ram,
            capture_target: CaptureTarget::Screen,
            record_cursor: true,
            restart_replay_on_save: false,
        }
    }
}

fn default_mic_noise_gate_db() -> f32 {
    -40.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub desktop: AudioTrackConfig,
    pub microphone: AudioTrackConfig,
    pub audio_codec: String,
    pub audio_bitrate_kbps: u32,
    #[serde(default)]
    pub mic_noise_suppression: bool,
    #[serde(default)]
    pub mic_gain_db: f32,
    #[serde(default)]
    pub mic_noise_gate_enabled: bool,
    #[serde(default = "default_mic_noise_gate_db")]
    pub mic_noise_gate_db: f32,
    #[serde(default)]
    pub mic_ptt_enabled: bool,
    #[serde(default)]
    pub mic_ptt_hotkey: String,
    #[serde(default)]
    pub desktop_mode: DesktopAudioMode,
    #[serde(default)]
    pub desktop_apps: Vec<String>,
    #[serde(default)]
    pub app_track: AppAudioTrackConfig,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            desktop: AudioTrackConfig {
                enabled: true,
                source: "default_output".to_string(),
                label: "Oyun / Masaüstü".to_string(),
            },
            microphone: AudioTrackConfig {
                enabled: true,
                source: "default_input".to_string(),
                label: "Mikrofon".to_string(),
            },
            audio_codec: "opus".to_string(),
            audio_bitrate_kbps: 128,
            mic_noise_suppression: false,
            mic_gain_db: 0.0,
            mic_noise_gate_enabled: false,
            mic_noise_gate_db: default_mic_noise_gate_db(),
            mic_ptt_enabled: false,
            mic_ptt_hotkey: String::new(),
            desktop_mode: DesktopAudioMode::AllDesktop,
            desktop_apps: Vec::new(),
            app_track: AppAudioTrackConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    pub save_clip: String,
    pub toggle_replay: String,
    #[serde(default)]
    pub toggle_mic_mute: String,
    #[serde(default)]
    pub toggle_manual_record: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            save_clip: "Alt+F10".to_string(),
            toggle_replay: "Alt+F9".to_string(),
            toggle_mic_mute: String::new(),
            toggle_manual_record: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NamingConfig {
    pub date_separator: String,
    #[serde(default)]
    pub custom_game_aliases: Vec<GameAliasRule>,
}

impl Default for NamingConfig {
    fn default() -> Self {
        Self {
            date_separator: "-".to_string(),
            custom_game_aliases: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportConfig {
    pub discord_target_mb: f64,
    pub discord_audio_kbps: u32,
}

impl Default for ExportConfig {
    fn default() -> Self {
        Self {
            discord_target_mb: 9.5,
            discord_audio_kbps: 96,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatesConfig {
    pub auto_check: bool,
    pub skipped_version: Option<String>,
    pub last_checked_epoch_secs: Option<i64>,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            auto_check: true,
            skipped_version: None,
            last_checked_epoch_secs: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub general: GeneralConfig,
    pub recorder: RecorderConfig,
    pub audio: AudioConfig,
    pub hotkeys: HotkeyConfig,
    pub naming: NamingConfig,
    pub export: ExportConfig,
    pub updates: UpdatesConfig,
}

impl AppConfig {
    pub fn default_path() -> Result<PathBuf, CoreError> {
        dirs::config_dir()
            .map(|dir| dir.join(APP_NAME).join("config.toml"))
            .ok_or(CoreError::ConfigDirUnavailable)
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if !(2..=86400).contains(&self.recorder.replay_seconds) {
            return Err(CoreError::InvalidConfig(format!(
                "replay_seconds 2..=86400 aralığında olmalı (verilen: {})",
                self.recorder.replay_seconds
            )));
        }

        if !(1..=240).contains(&self.recorder.fps) {
            return Err(CoreError::InvalidConfig(format!(
                "fps 1..=240 aralığında olmalı (verilen: {})",
                self.recorder.fps
            )));
        }

        if self.general.clips_dir.as_os_str().is_empty() {
            return Err(CoreError::InvalidConfig(
                "general.clips_dir boş olamaz".to_string(),
            ));
        }

        let sep = &self.naming.date_separator;
        if sep.is_empty() || sep.contains(['/', '\\', '\0']) {
            return Err(CoreError::InvalidConfig(
                "naming.date_separator boş olamaz ve '/', '\\' veya null karakteri içeremez"
                    .to_string(),
            ));
        }

        if !(1.0..=10.0).contains(&self.export.discord_target_mb) {
            return Err(CoreError::InvalidConfig(format!(
                "export.discord_target_mb 1.0..=10.0 aralığında olmalı (verilen: {})",
                self.export.discord_target_mb
            )));
        }

        if !(25..=100).contains(&self.general.hud_opacity) {
            return Err(CoreError::InvalidConfig(format!(
                "general.hud_opacity 25..=100 aralığında olmalı (verilen: {})",
                self.general.hud_opacity
            )));
        }

        if !(1000..=10_000).contains(&self.general.hud_duration_ms) {
            return Err(CoreError::InvalidConfig(format!(
                "general.hud_duration_ms 1000..=10000 aralığında olmalı (verilen: {})",
                self.general.hud_duration_ms
            )));
        }

        if !self.audio.mic_gain_db.is_finite()
            || !(-12.0..=18.0).contains(&self.audio.mic_gain_db)
        {
            return Err(CoreError::InvalidConfig(format!(
                "audio.mic_gain_db -12.0..=18.0 aralığında ve sonlu olmalı (verilen: {})",
                self.audio.mic_gain_db
            )));
        }

        if !self.audio.mic_noise_gate_db.is_finite()
            || !(-60.0..=-10.0).contains(&self.audio.mic_noise_gate_db)
        {
            return Err(CoreError::InvalidConfig(format!(
                "audio.mic_noise_gate_db -60.0..=-10.0 aralığında ve sonlu olmalı (verilen: {})",
                self.audio.mic_noise_gate_db
            )));
        }

        Ok(())
    }

    pub fn normalize(&mut self) {
        if self
            .general
            .notification_sound_path
            .as_ref()
            .is_some_and(|p| {
                p.as_os_str().is_empty() || p.to_str().is_some_and(|s| s.trim().is_empty())
            })
        {
            self.general.notification_sound_path = None;
        }
    }

    pub fn load_from(path: &Path) -> Result<Self, CoreError> {
        let content = fs::read_to_string(path)?;
        let mut config: Self = toml::from_str(&content)?;
        config.normalize();
        config.validate()?;
        Ok(config)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), CoreError> {
        let mut normalized = self.clone();
        normalized.normalize();
        normalized.validate()?;
        let serialized = toml::to_string_pretty(&normalized)?;

        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;

        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml");
        let seq = CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

        let write_result = (|| -> Result<(), std::io::Error> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(serialized.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, path)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::Io(err));
        }

        Ok(())
    }

    pub fn load_or_create(path: &Path) -> Result<Self, CoreError> {
        if path.exists() {
            Self::load_from(path)
        } else {
            let config = Self::default();
            config.save_to(path)?;
            Ok(config)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn default_config_is_valid() {
        let cfg = AppConfig::default();
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.recorder.replay_seconds, 120);
        assert_eq!(cfg.recorder.fps, 60);
        assert_eq!(cfg.naming.date_separator, "-");
        assert!(cfg.audio.desktop.enabled);
        assert!(cfg.audio.microphone.enabled);
    }

    #[test]
    fn load_or_create_persists_and_reloads_cleanly() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("nested").join("config.toml");

        let created = AppConfig::load_or_create(&path).unwrap();
        assert!(path.exists());

        let reloaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(created, reloaded);
    }

    #[test]
    fn partial_toml_fills_missing_fields_with_defaults() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        fs::write(
            &path,
            r#"
[recorder]
replay_seconds = 300
fps = 30
codec = "hevc"
"#,
        )
        .unwrap();

        let cfg = AppConfig::load_from(&path).unwrap();
        let defaults = AppConfig::default();
        assert_eq!(cfg.recorder.replay_seconds, 300);
        assert_eq!(cfg.recorder.fps, 30);
        assert_eq!(cfg.recorder.codec, VideoCodec::Hevc);
        assert_eq!(cfg.recorder.container, defaults.recorder.container);
        assert_eq!(cfg.general.clips_dir, defaults.general.clips_dir);
        assert!(cfg.general.hud_overlay_enabled);
        assert_eq!(cfg.general.hud_position, HudPosition::TopRight);
        assert_eq!(cfg.general.hud_opacity, 78);
        assert_eq!(cfg.general.hud_duration_ms, 2500);
        assert_eq!(cfg.general.hud_size, HudSize::Normal);
        assert!(cfg.general.hud_show_details);
        assert_eq!(cfg.naming.date_separator, "-");
    }

    #[test]
    fn old_clip_metadata_json_defaults_new_fields() {
        let legacy = r#"{
            "id": "legacy1",
            "file_path": "/Videos/CS2/CS2-21-12-26-22:10.mp4",
            "thumbnail_path": null,
            "game": {
                "name": "CS2",
                "folder_name": "CS2",
                "steam_app_id": null,
                "window_class": null,
                "window_title": null,
                "pid": null
            },
            "created_at": "2026-12-21T19:10:00Z",
            "duration_secs": 15.0,
            "width": 1920,
            "height": 1080,
            "fps": 60.0,
            "file_size_bytes": 1024,
            "video_codec": "h264",
            "audio_streams": []
        }"#;
        let parsed: crate::ClipMetadata = serde_json::from_str(legacy).unwrap();
        assert!(!parsed.favorite);
        assert!(parsed.description.is_empty());
        assert!(parsed.tags.is_empty());
    }

    #[test]
    fn save_to_leaves_no_tmp_file_behind() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");
        let cfg = AppConfig::default();
        cfg.save_to(&path).unwrap();

        let entries: Vec<String> = fs::read_dir(temp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.toml"]);
    }

    #[test]
    fn validate_rejects_invalid_values() {
        let mut cfg = AppConfig::default();
        cfg.recorder.replay_seconds = 0;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.recorder.fps = 0;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.naming.date_separator = "/".to_string();
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.naming.date_separator = "\\".to_string();
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.naming.date_separator = String::new();
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.export.discord_target_mb = 15.0;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.general.hud_opacity = 10;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.general.hud_opacity = 101;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.general.hud_duration_ms = 500;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.general.hud_duration_ms = 12_000;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn legacy_toml_without_notification_sound_path_defaults_to_none() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("legacy.toml");
        fs::write(
            &path,
            r#"
[general]
notifications_enabled = true
autostart_replay = false
"#,
        )
        .unwrap();

        let cfg = AppConfig::load_from(&path).unwrap();
        assert_eq!(cfg.general.notification_sound_path, None);
    }

    #[test]
    fn notification_sound_path_round_trips_and_empty_normalizes_to_none() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("config.toml");

        let mut cfg = AppConfig::default();
        let missing_sound = temp.path().join("nonexistent-chime.wav");
        cfg.general.notification_sound_path = Some(missing_sound.clone());
        cfg.save_to(&path).unwrap();

        let reloaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(reloaded.general.notification_sound_path, Some(missing_sound));

        let mut empty_cfg = AppConfig::default();
        empty_cfg.general.notification_sound_path = Some(PathBuf::from(""));
        empty_cfg.save_to(&path).unwrap();

        let reloaded_empty = AppConfig::load_from(&path).unwrap();
        assert_eq!(reloaded_empty.general.notification_sound_path, None);

        let mut ws_cfg = AppConfig::default();
        ws_cfg.general.notification_sound_path = Some(PathBuf::from("   "));
        ws_cfg.save_to(&path).unwrap();

        let reloaded_ws = AppConfig::load_from(&path).unwrap();
        assert_eq!(reloaded_ws.general.notification_sound_path, None);
    }

    #[test]
    fn legacy_toml_without_updates_defaults_auto_check_true_and_roundtrips() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("legacy.toml");
        fs::write(
            &path,
            r#"
[general]
notifications_enabled = true
"#,
        )
        .unwrap();

        let cfg = AppConfig::load_from(&path).unwrap();
        assert!(cfg.updates.auto_check);
        assert_eq!(cfg.updates.skipped_version, None);
        assert_eq!(cfg.updates.last_checked_epoch_secs, None);

        let mut updated = cfg;
        updated.updates.auto_check = false;
        updated.updates.skipped_version = Some("0.1.9".to_string());
        updated.updates.last_checked_epoch_secs = Some(1_798_000_000);
        updated.save_to(&path).unwrap();

        let reloaded = AppConfig::load_from(&path).unwrap();
        assert!(!reloaded.updates.auto_check);
        assert_eq!(reloaded.updates.skipped_version.as_deref(), Some("0.1.9"));
        assert_eq!(reloaded.updates.last_checked_epoch_secs, Some(1_798_000_000));
    }

    #[test]
    fn legacy_toml_without_start_menu_shortcut_defaults_true_and_roundtrips() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("legacy.toml");
        fs::write(
            &path,
            r#"
[general]
autostart_replay = false
"#,
        )
        .unwrap();

        let cfg = AppConfig::load_from(&path).unwrap();
        assert!(cfg.general.start_menu_shortcut);

        let mut updated = cfg;
        updated.general.start_menu_shortcut = false;
        updated.save_to(&path).unwrap();

        let reloaded = AppConfig::load_from(&path).unwrap();
        assert!(!reloaded.general.start_menu_shortcut);
    }

    #[test]
    fn legacy_toml_without_mic_noise_and_mute_hotkey_defaults_and_roundtrips() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("legacy.toml");
        fs::write(
            &path,
            r#"
[audio]
audio_codec = "opus"
audio_bitrate_kbps = 128

[hotkeys]
save_clip = "Alt+F10"
toggle_replay = "Alt+F9"
"#,
        )
        .unwrap();

        let cfg = AppConfig::load_from(&path).unwrap();
        assert!(!cfg.audio.mic_noise_suppression);
        assert!(cfg.hotkeys.toggle_mic_mute.is_empty());

        let mut updated = cfg;
        updated.audio.mic_noise_suppression = true;
        updated.hotkeys.toggle_mic_mute = "Alt+M".to_string();
        updated.save_to(&path).unwrap();

        let reloaded = AppConfig::load_from(&path).unwrap();
        assert!(reloaded.audio.mic_noise_suppression);
        assert_eq!(reloaded.hotkeys.toggle_mic_mute, "Alt+M");
    }

    #[test]
    fn legacy_toml_without_hud_style_fields_defaults_and_roundtrips() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("legacy_hud.toml");
        fs::write(
            &path,
            r#"
[general]
hud_overlay_enabled = true
hud_position = "top_right"
"#,
        )
        .unwrap();

        let cfg = AppConfig::load_from(&path).unwrap();
        assert_eq!(cfg.general.hud_opacity, 78);
        assert_eq!(cfg.general.hud_duration_ms, 2500);
        assert_eq!(cfg.general.hud_size, HudSize::Normal);
        assert!(cfg.general.hud_show_details);

        let mut updated = cfg;
        updated.general.hud_position = HudPosition::BottomLeft;
        updated.general.hud_opacity = 55;
        updated.general.hud_duration_ms = 4000;
        updated.general.hud_size = HudSize::Large;
        updated.general.hud_show_details = false;
        updated.save_to(&path).unwrap();

        let reloaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(reloaded.general.hud_position, HudPosition::BottomLeft);
        assert_eq!(reloaded.general.hud_opacity, 55);
        assert_eq!(reloaded.general.hud_duration_ms, 4000);
        assert_eq!(reloaded.general.hud_size, HudSize::Large);
        assert!(!reloaded.general.hud_show_details);
    }

    #[test]
    fn legacy_toml_without_app_audio_fields_defaults_and_roundtrips() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("legacy_app_audio.toml");
        fs::write(
            &path,
            r#"
[audio]
audio_codec = "opus"
audio_bitrate_kbps = 128
"#,
        )
        .unwrap();

        let cfg = AppConfig::load_from(&path).unwrap();
        assert_eq!(cfg.audio.desktop_mode, DesktopAudioMode::AllDesktop);
        assert!(cfg.audio.desktop_apps.is_empty());
        assert!(!cfg.audio.app_track.enabled);
        assert!(cfg.audio.app_track.apps.is_empty());
        assert_eq!(cfg.audio.app_track.label, "Sohbet / Uygulama");
        assert!(cfg.audio.app_track.exclude_from_desktop);

        let mut updated = cfg;
        updated.audio.desktop_mode = DesktopAudioMode::ExcludeApps;
        updated.audio.desktop_apps = vec!["Spotify".to_string()];
        updated.audio.app_track.enabled = true;
        updated.audio.app_track.apps = vec!["Discord".to_string(), "Vesktop".to_string()];
        updated.audio.app_track.label = "Sohbet".to_string();
        updated.audio.app_track.exclude_from_desktop = true;
        updated.save_to(&path).unwrap();

        let reloaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(reloaded.audio.desktop_mode, DesktopAudioMode::ExcludeApps);
        assert_eq!(reloaded.audio.desktop_apps, vec!["Spotify"]);
        assert!(reloaded.audio.app_track.enabled);
        assert_eq!(reloaded.audio.app_track.apps, vec!["Discord", "Vesktop"]);
        assert_eq!(reloaded.audio.app_track.label, "Sohbet");
        assert!(reloaded.audio.app_track.exclude_from_desktop);
    }

    #[test]
    fn app_list_helpers_normalize_and_dedup() {
        use crate::{normalize_app_match_key, parse_app_list, sanitize_app_list};
        assert_eq!(normalize_app_match_key(" Spotify.EXE "), "spotify");
        assert_eq!(normalize_app_match_key("discord"), "discord");
        assert_eq!(
            parse_app_list("Spotify, discord.exe; spotify.EXE\nVesktop, "),
            vec!["Spotify", "discord.exe", "Vesktop"]
        );
        assert_eq!(
            sanitize_app_list(&[
                " ".to_string(),
                "Discord".to_string(),
                "discord.exe".to_string(),
                "Chrome".to_string(),
            ]),
            vec!["Discord", "Chrome"]
        );
    }

    #[test]
    fn legacy_toml_without_mic_processing_manual_hotkey_and_aliases_defaults_and_roundtrips() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("legacy_v2.toml");
        fs::write(
            &path,
            r#"
[audio]
audio_codec = "opus"
audio_bitrate_kbps = 128

[hotkeys]
save_clip = "Alt+F10"
toggle_replay = "Alt+F9"

[naming]
date_separator = "-"
"#,
        )
        .unwrap();

        let cfg = AppConfig::load_from(&path).unwrap();
        assert_eq!(cfg.audio.mic_gain_db, 0.0);
        assert!(!cfg.audio.mic_noise_gate_enabled);
        assert_eq!(cfg.audio.mic_noise_gate_db, -40.0);
        assert!(!cfg.audio.mic_ptt_enabled);
        assert!(cfg.audio.mic_ptt_hotkey.is_empty());
        assert!(cfg.hotkeys.toggle_manual_record.is_empty());
        assert!(cfg.naming.custom_game_aliases.is_empty());

        let mut updated = cfg;
        updated.audio.mic_gain_db = 6.5;
        updated.audio.mic_noise_gate_enabled = true;
        updated.audio.mic_noise_gate_db = -32.0;
        updated.audio.mic_ptt_enabled = true;
        updated.audio.mic_ptt_hotkey = "V".to_string();
        updated.hotkeys.toggle_manual_record = "Alt+F11".to_string();
        updated.naming.custom_game_aliases = vec![GameAliasRule {
            pattern: "mygame.exe".to_string(),
            display_name: "My Awesome Game".to_string(),
        }];
        updated.save_to(&path).unwrap();

        let reloaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(reloaded.audio.mic_gain_db, 6.5);
        assert!(reloaded.audio.mic_noise_gate_enabled);
        assert_eq!(reloaded.audio.mic_noise_gate_db, -32.0);
        assert!(reloaded.audio.mic_ptt_enabled);
        assert_eq!(reloaded.audio.mic_ptt_hotkey, "V");
        assert_eq!(reloaded.hotkeys.toggle_manual_record, "Alt+F11");
        assert_eq!(
            reloaded.naming.custom_game_aliases,
            vec![GameAliasRule {
                pattern: "mygame.exe".to_string(),
                display_name: "My Awesome Game".to_string(),
            }]
        );
    }

    #[test]
    fn validate_mic_gain_and_noise_gate_ranges() {
        for valid_gain in [-12.0_f32, 0.0, 18.0] {
            let mut cfg = AppConfig::default();
            cfg.audio.mic_gain_db = valid_gain;
            assert!(cfg.validate().is_ok(), "gain {valid_gain} should be valid");
        }
        for invalid_gain in [-12.1_f32, 18.1, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut cfg = AppConfig::default();
            cfg.audio.mic_gain_db = invalid_gain;
            assert!(
                cfg.validate().is_err(),
                "gain {invalid_gain} should be invalid"
            );
        }

        for valid_gate in [-60.0_f32, -40.0, -10.0] {
            let mut cfg = AppConfig::default();
            cfg.audio.mic_noise_gate_db = valid_gate;
            assert!(cfg.validate().is_ok(), "gate {valid_gate} should be valid");
        }
        for invalid_gate in [-60.1_f32, -9.9, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut cfg = AppConfig::default();
            cfg.audio.mic_noise_gate_db = invalid_gate;
            assert!(
                cfg.validate().is_err(),
                "gate {invalid_gate} should be invalid"
            );
        }
    }
}
