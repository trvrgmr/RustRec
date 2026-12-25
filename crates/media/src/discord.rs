use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustrec_core::{sanitize_name, AppConfig};

use crate::error::MediaError;
use crate::probe::probe_video;
use crate::progress::{ffmpeg_path_arg, run_ffmpeg_with_progress};
use crate::trim::{
    build_mixed_audio_filter, editable_audio_indices, suggest_suffixed_path, validate_trim_range,
    AudioChannelMix,
};

const DISCORD_TMP_DIR_NAME: &str = "discord_tmp";
pub const DEFAULT_DISCORD_TEMP_MAX_AGE: Duration = Duration::from_secs(30 * 60);
static DISCORD_EXPORT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq)]
pub struct DiscordEncodingPlan {
    pub duration_secs: f64,
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    pub scale_height: Option<u32>,
    pub target_fps: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct DiscordExportRequest {
    pub input_path: PathBuf,
    pub output_path: PathBuf,
    pub start_secs: Option<f64>,
    pub end_secs: Option<f64>,
    pub target_mb: f64,
    pub audio_kbps: u32,
    pub audio_mixes: Vec<AudioChannelMix>,
}

pub fn suggest_discord_output_path(original: &Path) -> PathBuf {
    suggest_suffixed_path(original, "discord", "mp4")
}

/// Tek kullanımlık Discord dışa aktarma dosyalarının kök geçici dizinini döndürür:
/// varsayılan yapılandırmada `~/.cache/rustrec/discord_tmp` (kütüphane klasörüne asla yazmaz).
pub fn discord_temp_dir(config: &AppConfig) -> PathBuf {
    let is_default_tmp_leaf = config
        .general
        .temp_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "tmp");

    if is_default_tmp_leaf {
        if let Some(cache_root) = config
            .general
            .temp_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            return cache_root.join(DISCORD_TMP_DIR_NAME);
        }
    }

    config.general.temp_dir.join(DISCORD_TMP_DIR_NAME)
}

/// Tek kullanımlık Discord dışa aktarımı için her çağrıda benzersiz bir alt klasör altında
/// `<original_stem>_discord.mp4` yolunu üretir (kütüphane dizinine yazmaz).
pub fn one_off_discord_output_path(temp_root: &Path, original: &Path) -> PathBuf {
    let raw_stem = original
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");
    let clean_stem = sanitize_name(raw_stem);
    let stem = if clean_stem.is_empty() {
        "clip".to_string()
    } else {
        clean_stem
    };

    let pid = std::process::id();
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = DISCORD_EXPORT_SEQ.fetch_add(1, Ordering::Relaxed);

    temp_root
        .join(format!("{pid}-{unix_ms}-{seq}"))
        .join(format!("{stem}_discord.mp4"))
}

/// Eski/artık tek kullanımlık Discord dosyalarını otomatik temizler ve yeni bir tek kullanımlık
/// çıktı yolu döndürür (`~/.cache/rustrec/discord_tmp/<id>/<stem>_discord.mp4`).
pub fn prepare_one_off_discord_output(config: &AppConfig, original: &Path) -> PathBuf {
    let root = discord_temp_dir(config);
    cleanup_stale_discord_exports(&root, DEFAULT_DISCORD_TEMP_MAX_AGE);
    one_off_discord_output_path(&root, original)
}

/// Önceki tüm tek kullanımlık Discord dosyalarını hemen temizler.
pub fn cleanup_all_discord_exports(config: &AppConfig) {
    let root = discord_temp_dir(config);
    cleanup_stale_discord_exports(&root, Duration::ZERO);
}

/// Üretilen tek kullanımlık Discord dosyasını ve boş kaldıysa anlık alt klasörünü siler.
pub fn remove_one_off_discord_export(path: &Path) {
    if path.exists() {
        if let Err(err) = fs::remove_file(path) {
            tracing::debug!(path = %path.display(), error = %err, "Tek kullanımlık Discord dosyası silinemedi");
        }
    }

    if let Some(parent) = path.parent() {
        let is_root = parent
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == DISCORD_TMP_DIR_NAME);
        if !is_root && parent.is_dir() {
            let _ = fs::remove_dir(parent);
        }
    }
}

/// `discord_tmp` dizinindeki `max_age` süresinden eski dosya ve alt klasörleri temizler.
pub fn cleanup_stale_discord_exports(temp_root: &Path, max_age: Duration) {
    if !temp_root.is_dir() {
        return;
    }

    let now = SystemTime::now();
    let Ok(entries) = fs::read_dir(temp_root) else {
        return;
    };

    for entry in entries.filter_map(Result::ok) {
        let entry_path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };

        if meta.is_dir() {
            let mut latest = meta.modified().unwrap_or(UNIX_EPOCH);
            if let Ok(children) = fs::read_dir(&entry_path) {
                for child in children.filter_map(Result::ok) {
                    if let Ok(child_meta) = child.metadata() {
                        if let Ok(child_mod) = child_meta.modified() {
                            if child_mod > latest {
                                latest = child_mod;
                            }
                        }
                    }
                }
            }
            let age = now.duration_since(latest).unwrap_or(Duration::ZERO);
            if age >= max_age {
                let _ = fs::remove_dir_all(&entry_path);
            }
        } else {
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
            if age >= max_age {
                let _ = fs::remove_file(&entry_path);
            }
        }
    }
}

/// Hedef dosya boyutuna (MB) göre 2-pass H.264 + AAC bitrate ve çözünürlük planı hesaplar.
pub fn calculate_discord_plan(
    duration_secs: f64,
    target_mb: f64,
    desired_audio_kbps: u32,
    has_audio: bool,
) -> Result<DiscordEncodingPlan, MediaError> {
    if !duration_secs.is_finite() || duration_secs <= 0.1 {
        return Err(MediaError::InvalidRange(
            "video süresi 0.1 saniyeden büyük olmalı".to_string(),
        ));
    }
    if !target_mb.is_finite() || !(0.5..=10.0).contains(&target_mb) {
        return Err(MediaError::InvalidRange(format!(
            "hedef boyut 0.5..=10.0 MB aralığında olmalı (verilen: {target_mb})"
        )));
    }

    // %4 kapsayıcı/muxing güvenlik payı
    let total_kbps = (target_mb * 8192.0 * 0.96) / duration_secs;

    let audio_bitrate_kbps = if !has_audio {
        0
    } else if total_kbps < 500.0 {
        desired_audio_kbps.min(48)
    } else if total_kbps < 1000.0 {
        desired_audio_kbps.min(64)
    } else {
        desired_audio_kbps
            .min((total_kbps * 0.25) as u32)
            .max(48)
    };

    let video_bitrate_kbps = (total_kbps - f64::from(audio_bitrate_kbps))
        .floor()
        .clamp(150.0, 25_000.0) as u32;

    let (scale_height, target_fps) = if video_bitrate_kbps < 700 {
        (Some(480), Some(30))
    } else if video_bitrate_kbps < 1800 {
        (Some(720), Some(30))
    } else {
        (None, None)
    };

    Ok(DiscordEncodingPlan {
        duration_secs,
        video_bitrate_kbps,
        audio_bitrate_kbps,
        scale_height,
        target_fps,
    })
}

fn cleanup_passlogs(passlog_prefix: &Path) {
    let prefix = passlog_prefix.to_string_lossy();
    for suffix in ["-0.log", "-0.log.mbtree"] {
        let path = PathBuf::from(format!("{prefix}{suffix}"));
        if path.exists() {
            let _ = fs::remove_file(path);
        }
    }
}

fn cleanup_empty_discord_subdir(parent: &Path) {
    let is_discord_child = parent
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == DISCORD_TMP_DIR_NAME);
    if is_discord_child && parent.is_dir() {
        let _ = fs::remove_dir(parent);
    }
}

/// 2-pass H.264 + tek stereo AAC ile hedef boyut altında (< 10 MB) Discord uyumlu MP4 üretir.
pub fn export_for_discord(
    req: &DiscordExportRequest,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(f64),
) -> Result<PathBuf, MediaError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(MediaError::Cancelled);
    }

    let probe = probe_video(&req.input_path)?;
    let audio_count = probe.audio_streams.len();

    let clamped_end = |e: f64| {
        if probe.duration_secs.is_finite() && probe.duration_secs > 0.1 && e > probe.duration_secs {
            probe.duration_secs
        } else {
            e
        }
    };

    let (trim_start, duration) = match (req.start_secs, req.end_secs) {
        (Some(s), Some(e)) => {
            let dur = validate_trim_range(s, clamped_end(e))?;
            (Some(s), dur)
        }
        (Some(s), None) => {
            let dur = validate_trim_range(s, probe.duration_secs)?;
            (Some(s), dur)
        }
        (None, Some(e)) => {
            let dur = validate_trim_range(0.0, clamped_end(e))?;
            (None, dur)
        }
        (None, None) => (None, probe.duration_secs),
    };

    let editable = editable_audio_indices(&probe.audio_streams);
    let mixed_filter = if !req.audio_mixes.is_empty() {
        build_mixed_audio_filter(audio_count, &req.audio_mixes)
    } else if editable.len() >= 2 {
        let default_mixes: Vec<AudioChannelMix> = editable
            .iter()
            .map(|&idx| AudioChannelMix {
                stream_index: idx,
                volume: 1.0,
                muted: false,
            })
            .collect();
        build_mixed_audio_filter(audio_count, &default_mixes)
    } else if editable.len() == 1 && audio_count >= 2 {
        Some(format!("[0:a:{}]volume=1.00[aout]", editable[0]))
    } else {
        None
    };
    let has_output_audio = if !req.audio_mixes.is_empty() {
        mixed_filter.is_some()
    } else {
        !editable.is_empty()
    };

    let plan = calculate_discord_plan(duration, req.target_mb, req.audio_kbps, has_output_audio)?;

    let parent = req
        .output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let stem = req
        .output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("discord");
    let pid = std::process::id();
    let seq = DISCORD_EXPORT_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_out = parent.join(format!(".{stem}.tmp.{pid}.{seq}.mp4"));
    let passlog_prefix = parent.join(format!(".{stem}.pass.{pid}.{seq}"));

    let maxrate = ((f64::from(plan.video_bitrate_kbps) * 1.25).round() as u32).max(200);
    let bufsize = (plan.video_bitrate_kbps * 2).max(300);

    let mut common_video = Vec::new();
    common_video.push("-y".to_string());
    if let Some(start) = trim_start {
        common_video.push("-ss".to_string());
        common_video.push(format!("{start:.3}"));
    }
    common_video.push("-i".to_string());
    common_video.push(ffmpeg_path_arg(&req.input_path).to_string_lossy().into_owned());
    if trim_start.is_some() || req.end_secs.is_some() {
        common_video.push("-t".to_string());
        common_video.push(format!("{duration:.3}"));
    }
    if let Some(height) = plan.scale_height {
        common_video.push("-vf".to_string());
        common_video.push(format!("scale=-2:{height}"));
    }
    if let Some(fps) = plan.target_fps {
        common_video.push("-r".to_string());
        common_video.push(fps.to_string());
    }

    let video_enc = [
        "-c:v".to_string(),
        "libx264".to_string(),
        "-preset".to_string(),
        "medium".to_string(),
        "-b:v".to_string(),
        format!("{}k", plan.video_bitrate_kbps),
        "-maxrate".to_string(),
        format!("{maxrate}k"),
        "-bufsize".to_string(),
        format!("{bufsize}k"),
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
    ];

    // Pass 1
    let mut pass1_args = common_video.clone();
    pass1_args.extend(["-map".to_string(), "0:v:0".to_string()]);
    pass1_args.extend(video_enc.iter().cloned());
    let null_sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
    pass1_args.extend([
        "-pass".to_string(),
        "1".to_string(),
        "-passlogfile".to_string(),
        passlog_prefix.to_string_lossy().into_owned(),
        "-an".to_string(),
        "-f".to_string(),
        "null".to_string(),
        null_sink.to_string(),
    ]);

    let pass1_res = run_ffmpeg_with_progress(&pass1_args, duration, cancel, |p| {
        on_progress(p * 0.45);
    });
    if let Err(err) = pass1_res {
        cleanup_passlogs(&passlog_prefix);
        let _ = fs::remove_file(&tmp_out);
        cleanup_empty_discord_subdir(parent);
        return Err(err);
    }

    // Pass 2
    let mut pass2_args = common_video;

    if let Some(filter) = mixed_filter {
        pass2_args.push("-filter_complex".to_string());
        pass2_args.push(filter);
        pass2_args.extend([
            "-map".to_string(),
            "0:v:0".to_string(),
            "-map".to_string(),
            "[aout]".to_string(),
        ]);
    } else if audio_count == 1 && req.audio_mixes.is_empty() {
        pass2_args.extend([
            "-map".to_string(),
            "0:v:0".to_string(),
            "-map".to_string(),
            "0:a:0".to_string(),
        ]);
    } else {
        pass2_args.extend(["-map".to_string(), "0:v:0".to_string()]);
    }

    pass2_args.extend(video_enc);
    pass2_args.extend([
        "-pass".to_string(),
        "2".to_string(),
        "-passlogfile".to_string(),
        passlog_prefix.to_string_lossy().into_owned(),
    ]);

    if has_output_audio {
        pass2_args.extend([
            "-c:a".to_string(),
            "aac".to_string(),
            "-ac".to_string(),
            "2".to_string(),
            "-b:a".to_string(),
            format!("{}k", plan.audio_bitrate_kbps),
        ]);
    } else {
        pass2_args.push("-an".to_string());
    }

    pass2_args.extend([
        "-movflags".to_string(),
        "+faststart".to_string(),
        ffmpeg_path_arg(&tmp_out).to_string_lossy().into_owned(),
    ]);

    let pass2_res = run_ffmpeg_with_progress(&pass2_args, duration, cancel, |p| {
        on_progress(0.45 + p * 0.55);
    });
    cleanup_passlogs(&passlog_prefix);

    if let Err(err) = pass2_res {
        let _ = fs::remove_file(&tmp_out);
        cleanup_empty_discord_subdir(parent);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_out, &req.output_path) {
        let _ = fs::remove_file(&tmp_out);
        cleanup_empty_discord_subdir(parent);
        return Err(MediaError::Io(err));
    }

    Ok(req.output_path.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    fn create_test_720p_two_audio(path: &Path, duration_secs: u32) {
        let src = format!("testsrc=size=1280x720:rate=30:duration={duration_secs}");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &src,
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-map",
                "2:a:0",
                "-t",
                &duration_secs.to_string(),
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
            ])
            .arg(path)
            .status()
            .expect("ffmpeg çalıştırılabilmeli");
        assert!(status.success());
    }

    #[test]
    fn calculate_discord_plan_scales_for_short_medium_long_clips() {
        let short = calculate_discord_plan(10.0, 9.5, 96, true).unwrap();
        assert_eq!(short.scale_height, None);
        assert_eq!(short.target_fps, None);
        assert_eq!(short.audio_bitrate_kbps, 96);
        assert!(short.video_bitrate_kbps > 7000);

        let medium = calculate_discord_plan(60.0, 9.5, 96, true).unwrap();
        assert_eq!(medium.scale_height, Some(720));
        assert_eq!(medium.target_fps, Some(30));

        let long = calculate_discord_plan(180.0, 9.5, 96, true).unwrap();
        assert_eq!(long.scale_height, Some(480));
        assert_eq!(long.target_fps, Some(30));
        assert!(long.audio_bitrate_kbps <= 48);

        let silent = calculate_discord_plan(30.0, 9.5, 96, false).unwrap();
        assert_eq!(silent.audio_bitrate_kbps, 0);

        assert!(calculate_discord_plan(0.0, 9.5, 96, true).is_err());
        assert!(calculate_discord_plan(10.0, 15.0, 96, true).is_err());
    }

    #[test]
    fn export_for_discord_two_pass_and_cancel() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("CS2-21-12-26-23:04.mp4");
        create_test_720p_two_audio(&src, 8);

        let out = temp.path().join("discord.mp4");
        let cancel = AtomicBool::new(false);
        let mut saw_progress = false;

        let req = DiscordExportRequest {
            input_path: src.clone(),
            output_path: out.clone(),
            start_secs: Some(1.0),
            end_secs: Some(6.0),
            target_mb: 1.5,
            audio_kbps: 96,
            audio_mixes: Vec::new(),
        };

        export_for_discord(&req, &cancel, |p| {
            if p > 0.0 {
                saw_progress = true;
            }
        })
        .unwrap();

        assert!(saw_progress);
        let size_bytes = fs::metadata(&out).unwrap().len();
        assert!(
            size_bytes < 10 * 1024 * 1024,
            "boyut 10 MB altında olmalı: {size_bytes}"
        );
        assert!(
            size_bytes <= (1.65 * 1024.0 * 1024.0) as u64,
            "hedef 1.5 MB civarında olmalı: {size_bytes}"
        );

        let probe = probe_video(&out).unwrap();
        assert_eq!(probe.video_codec, "h264");
        assert_eq!(probe.audio_streams.len(), 1);
        assert_eq!(probe.audio_streams[0].codec, "aac");
        assert_eq!(probe.audio_streams[0].channels, 2);
        assert!(probe.duration_secs >= 4.5 && probe.duration_secs <= 5.5);

        // Passlog artığı kalmamalı
        for entry in fs::read_dir(temp.path()).unwrap().filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.contains(".log"), "passlog temizlenmeli: {name}");
        }

        // İptal testi (discord_tmp alt klasörü de temiz kalmalı)
        let mut cfg = AppConfig::default();
        cfg.general.temp_dir = temp.path().join("tmp");
        let cancelled_out = prepare_one_off_discord_output(&cfg, &src);
        let cancel_flag = AtomicBool::new(true);
        let cancel_req = DiscordExportRequest {
            input_path: src.clone(),
            output_path: cancelled_out.clone(),
            start_secs: None,
            end_secs: None,
            target_mb: 1.5,
            audio_kbps: 96,
            audio_mixes: Vec::new(),
        };
        assert!(matches!(
            export_for_discord(&cancel_req, &cancel_flag, |_| {}),
            Err(MediaError::Cancelled)
        ));
        assert!(!cancelled_out.exists());
        assert!(!cancelled_out.parent().unwrap().exists());

        // Tüm ses kanalları susturulduğunda çıkış sessiz (-an) olmalı
        let muted_out = temp.path().join("discord_muted.mp4");
        let muted_req = DiscordExportRequest {
            input_path: src,
            output_path: muted_out.clone(),
            start_secs: Some(0.0),
            end_secs: Some(99.0), // video süresini aşan bitiş güvenli biçimde kırpılmalı
            target_mb: 1.5,
            audio_kbps: 96,
            audio_mixes: vec![
                AudioChannelMix {
                    stream_index: 0,
                    volume: 1.0,
                    muted: true,
                },
                AudioChannelMix {
                    stream_index: 1,
                    volume: 0.0,
                    muted: false,
                },
            ],
        };
        export_for_discord(&muted_req, &cancel, |_| {}).unwrap();
        let muted_probe = probe_video(&muted_out).unwrap();
        assert!(muted_probe.audio_streams.is_empty());
    }

    #[test]
    fn one_off_discord_paths_are_under_cache_discord_tmp_and_unique() {
        let default_cfg = AppConfig::default();
        let default_root = discord_temp_dir(&default_cfg);
        assert_eq!(
            default_root.file_name().and_then(|n| n.to_str()),
            Some("discord_tmp")
        );
        assert_eq!(
            default_root.parent(),
            default_cfg.general.temp_dir.parent()
        );
        assert!(!default_root.starts_with(&default_cfg.general.clips_dir));

        let temp = TempDir::new().unwrap();
        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = temp.path().join("Videos");
        cfg.general.temp_dir = temp.path().join("tmp");

        let root = discord_temp_dir(&cfg);
        assert_eq!(root, temp.path().join("discord_tmp"));

        let mut custom_cfg = cfg.clone();
        custom_cfg.general.temp_dir = temp.path().join("custom-scratch");
        assert_eq!(
            discord_temp_dir(&custom_cfg),
            temp.path().join("custom-scratch").join("discord_tmp")
        );

        let original = cfg.general.clips_dir.join("CS2").join("CS2-21-12-26-23:04.mp4");
        let p1 = prepare_one_off_discord_output(&cfg, &original);
        let p2 = prepare_one_off_discord_output(&cfg, &original);

        assert!(p1.starts_with(&root));
        assert!(p2.starts_with(&root));
        assert!(!p1.starts_with(&cfg.general.clips_dir));
        assert_ne!(p1, p2);
        assert_eq!(
            p1.file_name().and_then(|n| n.to_str()),
            Some("CS2-21-12-26-23 04_discord.mp4")
        );

        fs::create_dir_all(p1.parent().unwrap()).unwrap();
        fs::write(&p1, b"tmp1").unwrap();
        cleanup_all_discord_exports(&cfg);
        assert!(!p1.exists());
    }

    #[test]
    fn remove_one_off_discord_export_deletes_file_and_empty_parent_dir() {
        let temp = TempDir::new().unwrap();
        let mut cfg = AppConfig::default();
        cfg.general.temp_dir = temp.path().join("tmp");
        let root = discord_temp_dir(&cfg);

        let out = one_off_discord_output_path(&root, Path::new("/clips/Game/Match.mp4"));
        let parent = out.parent().unwrap().to_path_buf();
        fs::create_dir_all(&parent).unwrap();
        fs::write(&out, b"dummy mp4").unwrap();
        assert!(out.exists());
        assert!(parent.exists());

        remove_one_off_discord_export(&out);
        assert!(!out.exists());
        assert!(!parent.exists());
        assert!(!root.exists() || root.is_dir());
    }

    #[test]
    fn cleanup_stale_discord_exports_removes_old_and_spares_fresh() {
        let temp = TempDir::new().unwrap();
        let mut cfg = AppConfig::default();
        cfg.general.temp_dir = temp.path().join("tmp");
        let root = discord_temp_dir(&cfg);

        let old_out = one_off_discord_output_path(&root, Path::new("/clips/Game/Old.mp4"));
        let old_dir = old_out.parent().unwrap().to_path_buf();
        fs::create_dir_all(&old_dir).unwrap();
        fs::write(&old_out, b"old").unwrap();

        let stray_old_file = root.join("stray.mp4");
        fs::write(&stray_old_file, b"stray").unwrap();

        std::thread::sleep(Duration::from_millis(80));

        let fresh_out = one_off_discord_output_path(&root, Path::new("/clips/Game/Fresh.mp4"));
        let fresh_dir = fresh_out.parent().unwrap().to_path_buf();
        fs::create_dir_all(&fresh_dir).unwrap();
        fs::write(&fresh_out, b"fresh").unwrap();

        cleanup_stale_discord_exports(&root, Duration::from_millis(40));

        assert!(!old_out.exists(), "eski dosya silinmeli");
        assert!(!old_dir.exists(), "eski alt klasör silinmeli");
        assert!(!stray_old_file.exists(), "eski başıboş dosya silinmeli");
        assert!(fresh_out.exists(), "taze dosya korunmalı");
        assert!(fresh_dir.exists(), "taze alt klasör korunmalı");
    }

    #[test]
    fn export_for_discord_three_track_clip_avoids_double_mixing() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("three_track.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=navy:s=640x360:d=3:r=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=3",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000:duration=3",
                "-filter_complex",
                "[1:a:0]asplit=2[d_mix][d_iso];[2:a:0]asplit=2[m_mix][m_iso];[d_mix][m_mix]amix=inputs=2:duration=longest:normalize=0[mixed]",
                "-map",
                "0:v:0",
                "-map",
                "[mixed]",
                "-map",
                "[d_iso]",
                "-map",
                "[m_iso]",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-movflags",
                "+faststart+use_metadata_tags",
                "-metadata:s:a:0",
                "title=Birleşik (Oyun + Mikrofon)",
                "-metadata:s:a:1",
                "title=Oyun / Masaüstü",
                "-metadata:s:a:2",
                "title=Mikrofon",
                "-disposition:a:0",
                "default",
                "-disposition:a:1",
                "0",
                "-disposition:a:2",
                "0",
            ])
            .arg(ffmpeg_path_arg(&src))
            .status()
            .expect("ffmpeg çalışmalı");
        assert!(status.success());

        let probe = probe_video(&src).unwrap();
        assert_eq!(probe.audio_streams.len(), 3);
        assert_eq!(editable_audio_indices(&probe.audio_streams), vec![1, 2]);

        let out = temp.path().join("discord_3track.mp4");
        let cancel = AtomicBool::new(false);
        let req = DiscordExportRequest {
            input_path: src,
            output_path: out.clone(),
            start_secs: None,
            end_secs: None,
            target_mb: 2.0,
            audio_kbps: 96,
            audio_mixes: Vec::new(),
        };
        export_for_discord(&req, &cancel, |_| {}).unwrap();
        let out_probe = probe_video(&out).unwrap();
        assert_eq!(out_probe.audio_streams.len(), 1);
        assert_eq!(out_probe.audio_streams[0].channels, 2);
        assert_eq!(out_probe.audio_streams[0].codec, "aac");
    }
}
