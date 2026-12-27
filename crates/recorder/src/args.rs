use std::path::{Path, PathBuf};

use rustrec_core::{
    normalize_app_match_key, sanitize_app_list, AppConfig, AudioConfig, CaptureTarget,
    DesktopAudioMode,
};

use crate::error::RecorderError;

/// `gpu-screen-recorder` replay sürecini başlatırken kullanılan çalışma zamanı seçenekleri.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchOptions {
    pub output_dir: PathBuf,
    pub ipc_socket: Option<PathBuf>,
    pub post_save_script: Option<PathBuf>,
    pub portal_token_path: Option<PathBuf>,
}

impl LaunchOptions {
    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            output_dir: config.general.temp_dir.clone(),
            ipc_socket: None,
            post_save_script: None,
            portal_token_path: None,
        }
    }
}

/// PipeWire / PulseAudio ses kaynağı kimliğini `gpu-screen-recorder` `-a` formatına çevirir.
///
/// `default_output`, `default_input`, önekli (`device:`, `app:`, `app-inverse:`)
/// veya birleşik (`|`) kaynaklar olduğu gibi bırakılır; çıplak cihaz kimliklerine
/// `device:` öneki eklenir.
pub fn format_audio_source(source: &str) -> String {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    if trimmed == "default_output"
        || trimmed == "default_input"
        || trimmed.starts_with("device:")
        || trimmed.starts_with("app:")
        || trimmed.starts_with("app-inverse:")
        || trimmed.contains('|')
    {
        trimmed.to_string()
    } else {
        format!("device:{trimmed}")
    }
}

/// `AudioConfig` ayarlarından Linux `gpu-screen-recorder` için ayrı `-a` ses izi
/// kaynaklarını üretir (masaüstü/uygulama ayrıştırma, ayrı uygulama kanalı ve mikrofon).
pub fn resolve_linux_audio_tracks(audio: &AudioConfig) -> Vec<String> {
    let mut tracks = Vec::new();
    let desktop_apps = sanitize_app_list(&audio.desktop_apps);
    let app_apps = sanitize_app_list(&audio.app_track.apps);

    let join_prefixed = |prefix: &str, apps: &[String]| -> String {
        apps.iter()
            .map(|a| format!("{prefix}:{}", normalize_app_match_key(a)))
            .collect::<Vec<_>>()
            .join("|")
    };

    if audio.desktop.enabled {
        match audio.desktop_mode {
            DesktopAudioMode::AllDesktop => {
                if audio.app_track.enabled
                    && audio.app_track.exclude_from_desktop
                    && !app_apps.is_empty()
                {
                    tracks.push(join_prefixed("app-inverse", &app_apps));
                } else {
                    let formatted = format_audio_source(&audio.desktop.source);
                    if !formatted.is_empty() {
                        tracks.push(formatted);
                    }
                }
            }
            DesktopAudioMode::ExcludeApps => {
                let mut excluded = desktop_apps.clone();
                if audio.app_track.enabled && audio.app_track.exclude_from_desktop {
                    excluded.extend(app_apps.iter().cloned());
                }
                let merged = sanitize_app_list(&excluded);
                if !merged.is_empty() {
                    tracks.push(join_prefixed("app-inverse", &merged));
                } else {
                    let formatted = format_audio_source(&audio.desktop.source);
                    if !formatted.is_empty() {
                        tracks.push(formatted);
                    }
                }
            }
            DesktopAudioMode::IncludeApps => {
                if !desktop_apps.is_empty() {
                    tracks.push(join_prefixed("app", &desktop_apps));
                } else {
                    let formatted = format_audio_source(&audio.desktop.source);
                    if !formatted.is_empty() {
                        tracks.push(formatted);
                    }
                }
            }
        }
    }

    if audio.app_track.enabled && !app_apps.is_empty() {
        tracks.push(join_prefixed("app", &app_apps));
    }

    if audio.microphone.enabled {
        let formatted = format_audio_source(&audio.microphone.source);
        if !formatted.is_empty() {
            tracks.push(formatted);
        }
    }

    tracks
}

/// Verilen yapılandırma ve çalışma zamanı seçeneklerinden `gpu-screen-recorder`
/// replay buffer komut satırı argümanlarını üretir.
pub fn build_replay_args(
    config: &AppConfig,
    opts: &LaunchOptions,
) -> Result<Vec<String>, RecorderError> {
    config.validate()?;

    let mut args = Vec::new();

    args.push("-w".to_string());
    args.push(config.recorder.capture_target.as_gsr_arg().to_string());

    if matches!(config.recorder.capture_target, CaptureTarget::Portal) {
        if let Some(token_path) = &opts.portal_token_path {
            args.push("-restore-portal-session".to_string());
            args.push("yes".to_string());
            args.push("-portal-session-token-filepath".to_string());
            args.push(token_path.to_string_lossy().into_owned());
        }
    }

    args.push("-c".to_string());
    args.push(config.recorder.container.as_str().to_string());

    args.push("-f".to_string());
    args.push(config.recorder.fps.to_string());

    let res = config.recorder.resolution;
    if res.width > 0 && res.height > 0 {
        args.push("-s".to_string());
        args.push(res.as_gsr_arg());
    }

    args.push("-k".to_string());
    args.push(config.recorder.codec.as_gsr_arg().to_string());

    args.push("-q".to_string());
    args.push(config.recorder.quality.as_gsr_arg().to_string());

    args.push("-r".to_string());
    args.push(config.recorder.replay_seconds.to_string());

    args.push("-replay-storage".to_string());
    args.push(config.recorder.replay_storage.as_gsr_arg().to_string());

    args.push("-restart-replay-on-save".to_string());
    args.push(yes_no(config.recorder.restart_replay_on_save).to_string());

    args.push("-cursor".to_string());
    args.push(yes_no(config.recorder.record_cursor).to_string());

    let audio_tracks = resolve_linux_audio_tracks(&config.audio);
    let has_audio = !audio_tracks.is_empty();
    for formatted in audio_tracks {
        args.push("-a".to_string());
        args.push(formatted);
    }

    if has_audio {
        args.push("-ac".to_string());
        args.push(config.audio.audio_codec.clone());
        args.push("-ab".to_string());
        args.push(config.audio.audio_bitrate_kbps.to_string());
    }

    if let Some(ipc_socket) = &opts.ipc_socket {
        args.push("-ipc".to_string());
        args.push(ipc_socket.to_string_lossy().into_owned());
    }

    if let Some(script) = &opts.post_save_script {
        args.push("-sc".to_string());
        args.push(script.to_string_lossy().into_owned());
    }

    args.push("-o".to_string());
    args.push(opts.output_dir.to_string_lossy().into_owned());

    Ok(args)
}

/// Tam oturum / uzun manuel kayıt için `gpu-screen-recorder` komut satırı argümanlarını üretir.
/// Replay bayrakları (`-r`, `-replay-storage`, `-restart-replay-on-save`, `-ipc`, `-sc`) eklenmez.
pub fn build_manual_record_args(
    config: &AppConfig,
    output_file: &Path,
    portal_token_path: Option<&Path>,
) -> Result<Vec<String>, RecorderError> {
    config.validate()?;

    let mut args = Vec::new();

    args.push("-w".to_string());
    args.push(config.recorder.capture_target.as_gsr_arg().to_string());

    if matches!(config.recorder.capture_target, CaptureTarget::Portal) {
        if let Some(token_path) = portal_token_path {
            args.push("-restore-portal-session".to_string());
            args.push("yes".to_string());
            args.push("-portal-session-token-filepath".to_string());
            args.push(token_path.to_string_lossy().into_owned());
        }
    }

    args.push("-c".to_string());
    args.push(config.recorder.container.as_str().to_string());

    args.push("-f".to_string());
    args.push(config.recorder.fps.to_string());

    let res = config.recorder.resolution;
    if res.width > 0 && res.height > 0 {
        args.push("-s".to_string());
        args.push(res.as_gsr_arg());
    }

    args.push("-k".to_string());
    args.push(config.recorder.codec.as_gsr_arg().to_string());

    args.push("-q".to_string());
    args.push(config.recorder.quality.as_gsr_arg().to_string());

    args.push("-cursor".to_string());
    args.push(yes_no(config.recorder.record_cursor).to_string());

    let audio_tracks = resolve_linux_audio_tracks(&config.audio);
    let has_audio = !audio_tracks.is_empty();
    for formatted in audio_tracks {
        args.push("-a".to_string());
        args.push(formatted);
    }

    if has_audio {
        args.push("-ac".to_string());
        args.push(config.audio.audio_codec.clone());
        args.push("-ab".to_string());
        args.push(config.audio.audio_bitrate_kbps.to_string());
    }

    args.push("-o".to_string());
    args.push(output_file.to_string_lossy().into_owned());

    Ok(args)
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustrec_core::Resolution;

    fn flag_values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        args.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].as_str())
            .collect()
    }

    #[test]
    fn format_audio_source_handles_special_and_raw_ids() {
        assert_eq!(format_audio_source(""), "");
        assert_eq!(format_audio_source("   "), "");
        assert_eq!(format_audio_source("default_output"), "default_output");
        assert_eq!(format_audio_source("default_input"), "default_input");
        assert_eq!(
            format_audio_source("device:alsa_input.usb-mic"),
            "device:alsa_input.usb-mic"
        );
        assert_eq!(format_audio_source("app:cs2"), "app:cs2");
        assert_eq!(format_audio_source("app-inverse:discord"), "app-inverse:discord");
        assert_eq!(
            format_audio_source("default_output|app:firefox"),
            "default_output|app:firefox"
        );
        assert_eq!(
            format_audio_source("alsa_input.usb-0600_USBFC1S-RGB-00.mono-fallback"),
            "device:alsa_input.usb-0600_USBFC1S-RGB-00.mono-fallback"
        );
    }

    #[test]
    fn build_replay_args_emits_two_separate_audio_tracks_by_default() {
        let cfg = AppConfig::default();
        let opts = LaunchOptions {
            output_dir: PathBuf::from("/tmp/out"),
            ipc_socket: Some(PathBuf::from("/run/user/1000/rustrec/gsr.sock")),
            post_save_script: Some(PathBuf::from("/usr/local/bin/hook.sh")),
            portal_token_path: None,
        };

        let args = build_replay_args(&cfg, &opts).unwrap();
        assert_eq!(flag_values(&args, "-w"), vec!["screen"]);
        assert_eq!(flag_values(&args, "-c"), vec!["mp4"]);
        assert_eq!(flag_values(&args, "-f"), vec!["60"]);
        assert_eq!(flag_values(&args, "-r"), vec!["120"]);
        assert_eq!(flag_values(&args, "-replay-storage"), vec!["ram"]);
        assert_eq!(flag_values(&args, "-a"), vec!["default_output", "default_input"]);
        assert_eq!(flag_values(&args, "-ac"), vec!["opus"]);
        assert_eq!(flag_values(&args, "-ab"), vec!["128"]);
        assert_eq!(flag_values(&args, "-ipc"), vec!["/run/user/1000/rustrec/gsr.sock"]);
        assert_eq!(flag_values(&args, "-sc"), vec!["/usr/local/bin/hook.sh"]);
        assert_eq!(flag_values(&args, "-o"), vec!["/tmp/out"]);
        assert!(flag_values(&args, "-s").is_empty());
        assert!(flag_values(&args, "-restore-portal-session").is_empty());
    }

    #[test]
    fn build_replay_args_handles_single_audio_and_no_audio() {
        let mut cfg = AppConfig::default();
        cfg.audio.microphone.enabled = false;
        cfg.audio.desktop.source = "bluez_output.B0_38_E2_5B_56_BD.1.monitor".to_string();
        let opts = LaunchOptions::from_config(&cfg);

        let args = build_replay_args(&cfg, &opts).unwrap();
        assert_eq!(
            flag_values(&args, "-a"),
            vec!["device:bluez_output.B0_38_E2_5B_56_BD.1.monitor"]
        );
        assert_eq!(flag_values(&args, "-ac"), vec!["opus"]);

        cfg.audio.desktop.enabled = false;
        let args = build_replay_args(&cfg, &opts).unwrap();
        assert!(flag_values(&args, "-a").is_empty());
        assert!(flag_values(&args, "-ac").is_empty());
        assert!(flag_values(&args, "-ab").is_empty());
    }

    #[test]
    fn build_replay_args_includes_resolution_and_portal_token_when_set() {
        let mut cfg = AppConfig::default();
        cfg.recorder.resolution = Resolution {
            width: 1920,
            height: 1080,
        };
        cfg.recorder.capture_target = CaptureTarget::Portal;

        let mut opts = LaunchOptions::from_config(&cfg);
        opts.portal_token_path = Some(PathBuf::from("/tmp/portal.token"));

        let args = build_replay_args(&cfg, &opts).unwrap();
        assert_eq!(flag_values(&args, "-w"), vec!["portal"]);
        assert_eq!(flag_values(&args, "-s"), vec!["1920x1080"]);
        assert_eq!(flag_values(&args, "-restore-portal-session"), vec!["yes"]);
        assert_eq!(
            flag_values(&args, "-portal-session-token-filepath"),
            vec!["/tmp/portal.token"]
        );
    }

    #[test]
    fn resolve_linux_audio_tracks_handles_per_app_modes() {
        let mut cfg = AppConfig::default();
        assert_eq!(
            resolve_linux_audio_tracks(&cfg.audio),
            vec!["default_output", "default_input"]
        );

        // ExcludeApps + Spotify
        cfg.audio.desktop_mode = DesktopAudioMode::ExcludeApps;
        cfg.audio.desktop_apps = vec!["Spotify.exe".to_string()];
        assert_eq!(
            resolve_linux_audio_tracks(&cfg.audio),
            vec!["app-inverse:spotify", "default_input"]
        );

        // ExcludeApps + app_track (exclude_from_desktop = true) -> merged inverse + separate app track + mic
        cfg.audio.app_track.enabled = true;
        cfg.audio.app_track.apps = vec!["Discord".to_string(), "Spotify".to_string()];
        cfg.audio.app_track.exclude_from_desktop = true;
        assert_eq!(
            resolve_linux_audio_tracks(&cfg.audio),
            vec![
                "app-inverse:spotify|app-inverse:discord",
                "app:discord|app:spotify",
                "default_input",
            ]
        );

        // ExcludeApps + app_track (exclude_from_desktop = false) -> desktop excludes only desktop_apps
        cfg.audio.app_track.exclude_from_desktop = false;
        assert_eq!(
            resolve_linux_audio_tracks(&cfg.audio),
            vec![
                "app-inverse:spotify",
                "app:discord|app:spotify",
                "default_input",
            ]
        );

        // AllDesktop + app_track (exclude_from_desktop = true)
        cfg.audio.desktop_mode = DesktopAudioMode::AllDesktop;
        cfg.audio.desktop_apps.clear();
        cfg.audio.app_track.apps = vec!["Vesktop".to_string()];
        cfg.audio.app_track.exclude_from_desktop = true;
        assert_eq!(
            resolve_linux_audio_tracks(&cfg.audio),
            vec!["app-inverse:vesktop", "app:vesktop", "default_input"]
        );

        // IncludeApps
        cfg.audio.desktop_mode = DesktopAudioMode::IncludeApps;
        cfg.audio.desktop_apps = vec!["cs2".to_string(), "valorant.exe".to_string()];
        cfg.audio.app_track.enabled = false;
        assert_eq!(
            resolve_linux_audio_tracks(&cfg.audio),
            vec!["app:cs2|app:valorant", "default_input"]
        );
    }

    #[test]
    fn build_replay_args_rejects_invalid_config() {
        let mut cfg = AppConfig::default();
        cfg.recorder.replay_seconds = 1;
        let opts = LaunchOptions::from_config(&cfg);
        assert!(matches!(
            build_replay_args(&cfg, &opts),
            Err(RecorderError::InvalidConfig(_))
        ));
    }

    #[test]
    fn build_manual_record_args_omits_replay_flags_and_sets_output_file() {
        let mut cfg = AppConfig::default();
        cfg.recorder.capture_target = CaptureTarget::Portal;
        cfg.recorder.resolution = Resolution {
            width: 1920,
            height: 1080,
        };
        cfg.audio.desktop_mode = DesktopAudioMode::ExcludeApps;
        cfg.audio.desktop_apps = vec!["Spotify".to_string()];

        let out = Path::new("/tmp/rustrec/manual_2026.mp4");
        let token = Path::new("/tmp/rustrec/portal.token");
        let args = build_manual_record_args(&cfg, out, Some(token)).unwrap();

        assert_eq!(flag_values(&args, "-w"), vec!["portal"]);
        assert_eq!(flag_values(&args, "-c"), vec!["mp4"]);
        assert_eq!(flag_values(&args, "-f"), vec!["60"]);
        assert_eq!(flag_values(&args, "-s"), vec!["1920x1080"]);
        assert_eq!(flag_values(&args, "-restore-portal-session"), vec!["yes"]);
        assert_eq!(
            flag_values(&args, "-portal-session-token-filepath"),
            vec!["/tmp/rustrec/portal.token"]
        );
        assert_eq!(
            flag_values(&args, "-a"),
            vec!["app-inverse:spotify", "default_input"]
        );
        assert_eq!(flag_values(&args, "-ac"), vec!["opus"]);
        assert_eq!(flag_values(&args, "-ab"), vec!["128"]);
        assert_eq!(flag_values(&args, "-o"), vec!["/tmp/rustrec/manual_2026.mp4"]);

        for forbidden in [
            "-r",
            "-replay-storage",
            "-restart-replay-on-save",
            "-ipc",
            "-sc",
        ] {
            assert!(
                !args.iter().any(|a| a == forbidden),
                "manuel kayıt {forbidden} bayrağını içermemeli: {args:?}"
            );
        }
    }
}
