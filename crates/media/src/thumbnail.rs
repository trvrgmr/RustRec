use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use crate::error::MediaError;
use crate::progress::ffmpeg_path_arg;

const FFMPEG_BIN: &str = "ffmpeg";
pub const DEFAULT_THUMB_WIDTH: u32 = 480;
static THUMB_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Dosya yolundan kararlı 16 karakterlik hex klip kimliği üretir.
pub fn clip_id_for_path(path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(path.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..8])
}

pub fn thumbnail_path_for(cache_dir: &Path, clip_id: &str) -> PathBuf {
    cache_dir.join(format!("{clip_id}.jpg"))
}

pub fn pick_thumbnail_timestamp(duration_secs: f64) -> f64 {
    if !duration_secs.is_finite() || duration_secs <= 1.0 {
        0.0
    } else {
        (duration_secs * 0.25).min(10.0)
    }
}

fn run_ffmpeg_thumb(
    video_path: &Path,
    output_path: &Path,
    timestamp_secs: f64,
    max_width: u32,
) -> Result<(), MediaError> {
    let ts = format!("{timestamp_secs:.3}");
    let scale = format!("scale={max_width}:-2");

    let ffmpeg = rustrec_core::resolve_bundled_binary(FFMPEG_BIN);
    let mut cmd = Command::new(&ffmpeg);
    rustrec_core::configure_background_command(&mut cmd);
    let output = cmd
        .args(["-y", "-v", "error", "-ss", &ts, "-i"])
        .arg(ffmpeg_path_arg(video_path))
        .args(["-frames:v", "1", "-vf", &scale, "-q:v", "3"])
        .arg(ffmpeg_path_arg(output_path))
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                MediaError::BinaryNotFound(FFMPEG_BIN.to_string())
            } else {
                MediaError::Io(e)
            }
        })?;

    if !output.status.success() {
        return Err(MediaError::CommandFailed {
            command: format!("{FFMPEG_BIN} thumbnail {}", video_path.display()),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let ok = fs::metadata(output_path).is_ok_and(|m| m.len() > 0);
    if !ok {
        return Err(MediaError::CommandFailed {
            command: format!("{FFMPEG_BIN} thumbnail {}", video_path.display()),
            code: Some(0),
            stderr: "boş veya eksik thumbnail dosyası üretildi".to_string(),
        });
    }

    Ok(())
}

/// `ffmpeg` ile video dosyasından küçük resim üretip atomik olarak `output_path` konumuna taşır.
pub fn generate_thumbnail(
    video_path: &Path,
    output_path: &Path,
    duration_secs: f64,
    max_width: u32,
) -> Result<PathBuf, MediaError> {
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let stem = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("thumb");
    let seq = THUMB_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{stem}.tmp.{}.{seq}.jpg", std::process::id()));

    let target_ts = pick_thumbnail_timestamp(duration_secs);
    let result = run_ffmpeg_thumb(video_path, &tmp_path, target_ts, max_width).or_else(|err| {
        if target_ts > 0.0 {
            let _ = fs::remove_file(&tmp_path);
            run_ffmpeg_thumb(video_path, &tmp_path, 0.0, max_width)
        } else {
            Err(err)
        }
    });

    if let Err(err) = result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, output_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(MediaError::Io(err));
    }

    Ok(output_path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_id_is_stable_16_hex_chars() {
        let id1 = clip_id_for_path(Path::new("/home/yunus/Videos/CS2/CS2-21-12-26.mp4"));
        let id2 = clip_id_for_path(Path::new("/home/yunus/Videos/CS2/CS2-21-12-26.mp4"));
        let id3 = clip_id_for_path(Path::new("/home/yunus/Videos/CS2/CS2-21-12-26_2.mp4"));
        assert_eq!(id1, id2);
        assert_ne!(id1, id3);
        assert_eq!(id1.len(), 16);
        assert!(id1.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn pick_thumbnail_timestamp_bounds() {
        assert_eq!(pick_thumbnail_timestamp(0.5), 0.0);
        assert_eq!(pick_thumbnail_timestamp(1.0), 0.0);
        assert!((pick_thumbnail_timestamp(8.0) - 2.0).abs() < 1e-6);
        assert_eq!(pick_thumbnail_timestamp(120.0), 10.0);
    }
}
