use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use rustrec_core::AppConfig;

use crate::error::MediaError;
use crate::progress::ffmpeg_path_arg;

const FFMPEG_BIN: &str = "ffmpeg";
pub const DEFAULT_WAVEFORM_BUCKETS: usize = 160;
pub const DEFAULT_FILMSTRIP_FRAMES: usize = 10;
pub const DEFAULT_HOVER_FRAMES: usize = DEFAULT_FILMSTRIP_FRAMES;
pub const DEFAULT_SPRITE_FRAME_WIDTH: u32 = 240;
pub const DEFAULT_SPRITE_FRAME_HEIGHT: u32 = 135;
static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Yatay birleştirilmiş filmstrip sprite görselinin dosya ve ızgara bilgisi.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpriteSheetInfo {
    pub path: PathBuf,
    pub frame_count: usize,
    pub frame_width: u32,
    pub frame_height: u32,
}

/// Klip kimliğine göre tek dosyalık sprite görselinin önbellek yolunu döndürür
/// (`<cache_dir>/<clip_id>_sprite.jpg`).
pub fn sprite_path_for(cache_dir: &Path, clip_id: &str) -> PathBuf {
    cache_dir.join(format!("{clip_id}_sprite.jpg"))
}

/// Ses dalga formu JSON önbellek dizinini döndürür (`~/.cache/rustrec/waveforms`).
pub fn waveform_cache_dir(config: &AppConfig) -> PathBuf {
    config
        .general
        .thumbnail_cache_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(&config.general.thumbnail_cache_dir)
        .join("waveforms")
}

/// Video kare şeridi (filmstrip) önbellek dizinini döndürür (`~/.cache/rustrec/filmstrips`).
pub fn filmstrip_cache_dir(config: &AppConfig) -> PathBuf {
    config
        .general
        .thumbnail_cache_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(&config.general.thumbnail_cache_dir)
        .join("filmstrips")
}

/// S16LE mono PCM bayt dizisinden `buckets` adet normalize edilmiş (`0.0..=1.0`)
/// ses tepe (peak) değeri üretir.
pub fn compute_peaks_from_pcm_s16le(bytes: &[u8], buckets: usize) -> Vec<f32> {
    if buckets == 0 {
        return Vec::new();
    }
    let sample_count = bytes.len() / 2;
    if sample_count == 0 {
        return vec![0.0; buckets];
    }

    let mut peaks = vec![0.0f32; buckets];
    let mut global_max = 0.0f32;

    for (idx, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let sample = i16::from_le_bytes(*chunk);
        let abs = (f32::from(sample).abs() / 32768.0).clamp(0.0, 1.0);
        let bucket = (idx * buckets) / sample_count;
        if let Some(slot) = peaks.get_mut(bucket.min(buckets - 1)) {
            if abs > *slot {
                *slot = abs;
            }
            if abs > global_max {
                global_max = abs;
            }
        }
    }

    if global_max > 0.02 {
        for p in &mut peaks {
            *p = (*p / global_max).clamp(0.0, 1.0);
        }
    }

    peaks
}

/// Video dosyasından ses dalga formu tepe değerlerini çıkarır ve JSON olarak önbellekler.
/// Videoda ses yoksa veya çıkarılamazsa sıfır vektörü döndürür.
pub fn extract_waveform_peaks(
    video_path: &Path,
    cache_dir: &Path,
    clip_id: &str,
    buckets: usize,
) -> Result<Vec<f32>, MediaError> {
    if buckets == 0 {
        return Ok(Vec::new());
    }

    let cache_path = cache_dir.join(format!("{clip_id}.json"));

    if let Ok(content) = fs::read_to_string(&cache_path) {
        if let Ok(cached) = serde_json::from_str::<Vec<f32>>(&content) {
            if cached.len() == buckets && cached.iter().all(|v| v.is_finite()) {
                return Ok(cached);
            }
        }
    }

    if !video_path.is_file() {
        return Err(MediaError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("video dosyası bulunamadı: {}", video_path.display()),
        )));
    }

    fs::create_dir_all(cache_dir)?;

    let ffmpeg = rustrec_core::resolve_bundled_binary(FFMPEG_BIN);
    let mut cmd = Command::new(&ffmpeg);
    rustrec_core::configure_background_command(&mut cmd);
    let output = cmd
        .args(["-v", "error", "-threads", "1", "-i"])
        .arg(ffmpeg_path_arg(video_path))
        .args(["-vn", "-ac", "1", "-ar", "2000", "-f", "s16le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                MediaError::BinaryNotFound(FFMPEG_BIN.to_string())
            } else {
                MediaError::Io(e)
            }
        })?;

    let peaks = if output.status.success() && !output.stdout.is_empty() {
        compute_peaks_from_pcm_s16le(&output.stdout, buckets)
    } else {
        vec![0.0; buckets]
    };

    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = cache_dir.join(format!(".{clip_id}.json.tmp.{}.{seq}", std::process::id()));
    if let Ok(json) = serde_json::to_string(&peaks) {
        let write_res = (|| -> Result<(), std::io::Error> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, &cache_path)?;
            Ok(())
        })();
        if write_res.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
    }

    Ok(peaks)
}

/// Video dosyasındaki belirli bir ses izinden (`0:a:{stream_index}`) 8000 Hz mono S16LE
/// dalga formu tepe değerlerini çıkarır ve `<cache_dir>/<clip_id>_a{stream_index}.json`
/// olarak atomik biçimde önbellekler.
pub fn extract_track_waveform_peaks(
    video_path: &Path,
    cache_dir: &Path,
    clip_id: &str,
    stream_index: usize,
    buckets: usize,
) -> Result<Vec<f32>, MediaError> {
    if buckets == 0 {
        return Ok(Vec::new());
    }

    let cache_path = cache_dir.join(format!("{clip_id}_a{stream_index}.json"));

    if let Ok(content) = fs::read_to_string(&cache_path) {
        if let Ok(cached) = serde_json::from_str::<Vec<f32>>(&content) {
            if cached.len() == buckets && cached.iter().all(|v| v.is_finite()) {
                return Ok(cached);
            }
        }
    }

    if !video_path.is_file() {
        return Err(MediaError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("video dosyası bulunamadı: {}", video_path.display()),
        )));
    }

    fs::create_dir_all(cache_dir)?;

    let map_arg = format!("0:a:{stream_index}");
    let ffmpeg = rustrec_core::resolve_bundled_binary(FFMPEG_BIN);
    let mut cmd = Command::new(&ffmpeg);
    rustrec_core::configure_background_command(&mut cmd);
    let output = cmd
        .args(["-v", "error", "-threads", "1", "-i"])
        .arg(ffmpeg_path_arg(video_path))
        .args([
            "-map", &map_arg, "-vn", "-ac", "1", "-ar", "8000", "-f", "s16le", "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                MediaError::BinaryNotFound(FFMPEG_BIN.to_string())
            } else {
                MediaError::Io(e)
            }
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(MediaError::CommandFailed {
            command: format!(
                "{FFMPEG_BIN} waveform track {stream_index} {}",
                video_path.display()
            ),
            code: output.status.code(),
            stderr: if stderr.is_empty() {
                format!("ses izi {stream_index} dalga formu çıkarılamadı")
            } else {
                stderr
            },
        });
    }

    let peaks = if !output.stdout.is_empty() {
        compute_peaks_from_pcm_s16le(&output.stdout, buckets)
    } else {
        vec![0.0; buckets]
    };

    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = cache_dir.join(format!(
        ".{clip_id}_a{stream_index}.json.tmp.{}.{seq}",
        std::process::id()
    ));
    if let Ok(json) = serde_json::to_string(&peaks) {
        let write_res = (|| -> Result<(), std::io::Error> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, &cache_path)?;
            Ok(())
        })();
        if write_res.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
    }

    Ok(peaks)
}

/// Verilen düzenlenebilir ses izi indeksleri için kanal bazlı dalga formlarını çıkarır.
/// Tek bir iz başarısız olursa diğer izleri döndürmeye devam eder.
pub fn extract_editable_track_waveforms(
    video_path: &Path,
    cache_dir: &Path,
    clip_id: &str,
    editable_indices: &[usize],
    buckets: usize,
) -> Vec<(usize, Vec<f32>)> {
    editable_indices
        .iter()
        .copied()
        .filter_map(|idx| {
            match extract_track_waveform_peaks(video_path, cache_dir, clip_id, idx, buckets) {
                Ok(peaks) => Some((idx, peaks)),
                Err(err) => {
                    tracing::debug!(
                        path = %video_path.display(),
                        stream_index = idx,
                        error = %err,
                        "Ses izi dalga formu çıkarılamadı"
                    );
                    None
                }
            }
        })
        .collect()
}

fn list_cached_frames(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut frames: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("jpg"))
        })
        .collect();
    frames.sort();
    frames
}

fn run_filmstrip_ffmpeg(
    video_path: &Path,
    pattern: &Path,
    vf: &str,
    count: usize,
    nokey_only: bool,
) -> Result<Vec<PathBuf>, MediaError> {
    let ffmpeg = rustrec_core::resolve_bundled_binary(FFMPEG_BIN);
    let mut cmd = Command::new(&ffmpeg);
    rustrec_core::configure_background_command(&mut cmd);
    cmd.args(["-y", "-v", "error", "-threads", "1"]);
    if nokey_only {
        cmd.args(["-skip_frame", "nokey"]);
    }
    let output = cmd
        .arg("-i")
        .arg(ffmpeg_path_arg(video_path))
        .args([
            "-vf",
            vf,
            "-frames:v",
            &count.to_string(),
            "-q:v",
            "6",
        ])
        .arg(ffmpeg_path_arg(pattern))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                MediaError::BinaryNotFound(FFMPEG_BIN.to_string())
            } else {
                MediaError::Io(e)
            }
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(MediaError::CommandFailed {
            command: format!("{FFMPEG_BIN} filmstrip {}", video_path.display()),
            code: output.status.code(),
            stderr: if stderr.is_empty() {
                "filmstrip kareleri üretilemedi".to_string()
            } else {
                stderr
            },
        });
    }

    let parent = pattern.parent().unwrap_or_else(|| Path::new("."));
    Ok(list_cached_frames(parent))
}

/// Video dosyasından tek hızlı `ffmpeg` geçişiyle 160×90 kare şeridi (filmstrip) üretir
/// ve `<cache_dir>/<clip_id>/f_01.jpg..` altında önbellekler.
pub fn extract_filmstrip_frames(
    video_path: &Path,
    cache_dir: &Path,
    clip_id: &str,
    duration_secs: f64,
    frame_count: usize,
) -> Result<Vec<PathBuf>, MediaError> {
    let count = frame_count.clamp(1, 32);
    let target_dir = cache_dir.join(clip_id);

    let existing = list_cached_frames(&target_dir);
    if existing.len() >= count {
        return Ok(existing.into_iter().take(count).collect());
    }
    if !existing.is_empty() && duration_secs <= 1.0 {
        return Ok(existing);
    }

    if !video_path.is_file() {
        return Err(MediaError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("video dosyası bulunamadı: {}", video_path.display()),
        )));
    }

    fs::create_dir_all(cache_dir)?;
    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_dir = cache_dir.join(format!(".{clip_id}.tmp.{}.{seq}", std::process::id()));
    if tmp_dir.exists() {
        let _ = fs::remove_dir_all(&tmp_dir);
    }
    fs::create_dir_all(&tmp_dir)?;

    let safe_dur = if duration_secs.is_finite() && duration_secs > 0.2 {
        duration_secs
    } else {
        1.0
    };
    let fps = (count as f64 / safe_dur).clamp(0.05, 30.0);
    let vf = format!(
        "fps={fps:.4},scale=160:90:force_original_aspect_ratio=increase,crop=160:90"
    );
    let pattern = tmp_dir.join("f_%02d.jpg");

    let min_nokey_frames = (count / 2).max(1);
    let produced = if safe_dur >= 6.0 {
        match run_filmstrip_ffmpeg(video_path, &pattern, &vf, count, true) {
            Ok(frames) if frames.len() >= min_nokey_frames => frames,
            Err(MediaError::BinaryNotFound(bin)) => {
                let _ = fs::remove_dir_all(&tmp_dir);
                return Err(MediaError::BinaryNotFound(bin));
            }
            _ => {
                let _ = fs::remove_dir_all(&tmp_dir);
                if let Err(err) = fs::create_dir_all(&tmp_dir) {
                    return Err(MediaError::Io(err));
                }
                match run_filmstrip_ffmpeg(video_path, &pattern, &vf, count, false) {
                    Ok(frames) => frames,
                    Err(err) => {
                        let _ = fs::remove_dir_all(&tmp_dir);
                        return Err(err);
                    }
                }
            }
        }
    } else {
        match run_filmstrip_ffmpeg(video_path, &pattern, &vf, count, false) {
            Ok(frames) => frames,
            Err(err) => {
                let _ = fs::remove_dir_all(&tmp_dir);
                return Err(err);
            }
        }
    };

    if produced.is_empty() {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Ok(Vec::new());
    }

    if fs::rename(&tmp_dir, &target_dir).is_err() {
        // Başka bir iş parçacığı hedef klasörü eşzamanlı oluşturduysa veya eski kare sayısı yetersizse ele al.
        let concurrent = list_cached_frames(&target_dir);
        if concurrent.len() >= count {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Ok(concurrent.into_iter().take(count).collect());
        }
        let _ = fs::remove_dir_all(&target_dir);
        if let Err(err) = fs::rename(&tmp_dir, &target_dir) {
            let _ = fs::remove_dir_all(&tmp_dir);
            let fallback = list_cached_frames(&target_dir);
            if !fallback.is_empty() {
                return Ok(fallback.into_iter().take(count).collect());
            }
            return Err(MediaError::Io(err));
        }
    }

    Ok(list_cached_frames(&target_dir))
}

fn read_jpeg_dimensions(path: &Path) -> Option<(u32, u32)> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i < bytes.len() {
        if bytes[i] != 0xFF {
            return None;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if i + 2 > bytes.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            return None;
        }
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && seg_len >= 7 {
            let height = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            if width > 0 && height > 0 {
                return Some((width, height));
            }
            return None;
        }
        i += seg_len;
    }
    None
}

fn load_cached_sprite(
    sprite_path: &Path,
    expected_frames: usize,
    duration_secs: f64,
) -> Option<SpriteSheetInfo> {
    let meta = fs::metadata(sprite_path).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    let (width, height) = read_jpeg_dimensions(sprite_path)?;
    let height_ok = height > 0
        && height <= DEFAULT_SPRITE_FRAME_HEIGHT
        && DEFAULT_SPRITE_FRAME_HEIGHT - height <= 2;
    if !height_ok || width < DEFAULT_SPRITE_FRAME_WIDTH {
        return None;
    }
    let actual_frames = (width / DEFAULT_SPRITE_FRAME_WIDTH) as usize;
    if actual_frames >= expected_frames || (actual_frames > 0 && duration_secs <= 1.0) {
        Some(SpriteSheetInfo {
            path: sprite_path.to_path_buf(),
            frame_count: actual_frames,
            frame_width: DEFAULT_SPRITE_FRAME_WIDTH,
            frame_height: height,
        })
    } else {
        None
    }
}

fn run_sprite_ffmpeg(
    video_path: &Path,
    output_path: &Path,
    vf: &str,
    nokey_only: bool,
) -> Result<SpriteSheetInfo, MediaError> {
    let ffmpeg = rustrec_core::resolve_bundled_binary(FFMPEG_BIN);
    let mut cmd = Command::new(&ffmpeg);
    rustrec_core::configure_background_command(&mut cmd);
    cmd.args(["-y", "-v", "error", "-threads", "1"]);
    if nokey_only {
        cmd.args(["-skip_frame", "nokey"]);
    }
    let output = cmd
        .arg("-i")
        .arg(ffmpeg_path_arg(video_path))
        .args(["-vf", vf, "-frames:v", "1", "-q:v", "6"])
        .arg(ffmpeg_path_arg(output_path))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                MediaError::BinaryNotFound(FFMPEG_BIN.to_string())
            } else {
                MediaError::Io(e)
            }
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(MediaError::CommandFailed {
            command: format!("{FFMPEG_BIN} sprite {}", video_path.display()),
            code: output.status.code(),
            stderr: if stderr.is_empty() {
                "filmstrip sprite görseli üretilemedi".to_string()
            } else {
                stderr
            },
        });
    }

    let (width, height) = read_jpeg_dimensions(output_path).ok_or_else(|| MediaError::CommandFailed {
        command: format!("{FFMPEG_BIN} sprite {}", video_path.display()),
        code: Some(0),
        stderr: "boş veya geçersiz sprite görseli üretildi".to_string(),
    })?;
    let frame_count = (width / DEFAULT_SPRITE_FRAME_WIDTH).max(1) as usize;
    Ok(SpriteSheetInfo {
        path: output_path.to_path_buf(),
        frame_count,
        frame_width: DEFAULT_SPRITE_FRAME_WIDTH,
        frame_height: height,
    })
}

fn effective_sprite_count(requested: usize, duration_secs: f64) -> usize {
    let count = requested.clamp(1, 32);
    let safe_dur = if duration_secs.is_finite() && duration_secs > 0.2 {
        duration_secs
    } else {
        1.0
    };
    let max_frames_for_dur = (safe_dur * 15.0).ceil().max(1.0) as usize;
    count.min(max_frames_for_dur).max(1)
}

/// Video dosyasından tek `ffmpeg` geçişiyle yatay birleştirilmiş sprite görseli
/// (`tile={N}x1`, kare başına 240×135) üretir ve `<cache_dir>/<clip_id>_sprite.jpg`
/// olarak atomik biçimde önbellekler.
pub fn extract_filmstrip_sprite(
    video_path: &Path,
    cache_dir: &Path,
    clip_id: &str,
    duration_secs: f64,
    frame_count: usize,
) -> Result<SpriteSheetInfo, MediaError> {
    let safe_dur = if duration_secs.is_finite() && duration_secs > 0.2 {
        duration_secs
    } else {
        1.0
    };
    let count = effective_sprite_count(frame_count, safe_dur);
    let target_path = sprite_path_for(cache_dir, clip_id);

    if let Some(cached) = load_cached_sprite(&target_path, count, duration_secs) {
        return Ok(cached);
    }

    if !video_path.is_file() {
        return Err(MediaError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("video dosyası bulunamadı: {}", video_path.display()),
        )));
    }

    fs::create_dir_all(cache_dir)?;
    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path =
        cache_dir.join(format!(".{clip_id}_sprite.tmp.{}.{seq}.jpg", std::process::id()));

    let fps = (count as f64 / safe_dur).clamp(0.05, 30.0);
    let w = DEFAULT_SPRITE_FRAME_WIDTH;
    let h = DEFAULT_SPRITE_FRAME_HEIGHT;
    let vf = format!(
        "fps={fps:.4},scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h},tile={count}x1"
    );

    let produced = if safe_dur >= 6.0 {
        match run_sprite_ffmpeg(video_path, &tmp_path, &vf, true) {
            Ok(info) => info,
            Err(MediaError::BinaryNotFound(bin)) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(MediaError::BinaryNotFound(bin));
            }
            Err(_) => {
                let _ = fs::remove_file(&tmp_path);
                match run_sprite_ffmpeg(video_path, &tmp_path, &vf, false) {
                    Ok(info) => info,
                    Err(err) => {
                        let _ = fs::remove_file(&tmp_path);
                        return Err(err);
                    }
                }
            }
        }
    } else {
        match run_sprite_ffmpeg(video_path, &tmp_path, &vf, false) {
            Ok(info) => info,
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }
        }
    };

    if let Err(err) = fs::rename(&tmp_path, &target_path) {
        let _ = fs::remove_file(&tmp_path);
        if let Some(concurrent) = load_cached_sprite(&target_path, count, duration_secs) {
            return Ok(concurrent);
        }
        return Err(MediaError::Io(err));
    }

    Ok(SpriteSheetInfo {
        path: target_path,
        frame_count: produced.frame_count,
        frame_width: DEFAULT_SPRITE_FRAME_WIDTH,
        frame_height: produced.frame_height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_sine_mp4(path: &Path, duration_secs: u32) {
        let color = format!("color=c=teal:s=320x180:d={duration_secs}:r=30");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &color,
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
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
            .arg(ffmpeg_path_arg(path))
            .status()
            .expect("ffmpeg çalıştırılabilmeli");
        assert!(status.success());
    }

    #[test]
    fn compute_peaks_normalizes_and_handles_empty() {
        assert_eq!(compute_peaks_from_pcm_s16le(&[], 4), vec![0.0; 4]);
        let mut bytes = Vec::new();
        for s in [0i16, 16384, -8192, 4096] {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        let peaks = compute_peaks_from_pcm_s16le(&bytes, 4);
        assert_eq!(peaks.len(), 4);
        assert!((peaks[1] - 1.0).abs() < 1e-4);
        assert!((peaks[2] - 0.5).abs() < 1e-4);
    }

    #[test]
    fn extract_waveform_and_filmstrip_end_to_end() {
        let temp = TempDir::new().unwrap();
        let video = temp.path().join("CS2-21-12-26-23:04.mp4");
        create_sine_mp4(&video, 3);

        let wf_dir = temp.path().join("waveforms");
        let peaks = extract_waveform_peaks(&video, &wf_dir, "clipabc", 64).unwrap();
        assert_eq!(peaks.len(), 64);
        assert!(peaks.iter().any(|&p| p > 0.5), "sinüs dalgası tepe değeri üretmeli");
        assert!(wf_dir.join("clipabc.json").exists());
        // Önbellekten tekrar okuma
        let cached_peaks = extract_waveform_peaks(&video, &wf_dir, "clipabc", 64).unwrap();
        assert_eq!(peaks, cached_peaks);

        let fs_dir = temp.path().join("filmstrips");
        let frames = extract_filmstrip_frames(&video, &fs_dir, "clipabc", 3.0, 6).unwrap();
        assert!(frames.len() >= 5, "en az 5 kare üretilmeli, gelen: {}", frames.len());
        for frame in &frames {
            assert!(frame.exists());
            assert!(fs::metadata(frame).unwrap().len() > 0);
        }

        let sprite = extract_filmstrip_sprite(&video, &fs_dir, "clipabc", 3.0, 6).unwrap();
        assert_eq!(sprite.path, sprite_path_for(&fs_dir, "clipabc"));
        assert!(sprite.path.exists());
        assert_eq!(sprite.frame_width, DEFAULT_SPRITE_FRAME_WIDTH);
        assert!(
            sprite.frame_height == DEFAULT_SPRITE_FRAME_HEIGHT
                || sprite.frame_height + 1 == DEFAULT_SPRITE_FRAME_HEIGHT,
            "beklenen yükseklik 134..=135, gelen: {}",
            sprite.frame_height
        );
        assert_eq!(sprite.frame_count, 6);
        let (w, h) = read_jpeg_dimensions(&sprite.path).unwrap();
        assert_eq!(w, DEFAULT_SPRITE_FRAME_WIDTH * 6);
        assert_eq!(h, sprite.frame_height);

        // Önbellekten tekrar okuma
        let cached_sprite = extract_filmstrip_sprite(&video, &fs_dir, "clipabc", 3.0, 6).unwrap();
        assert_eq!(cached_sprite, sprite);
    }

    #[test]
    fn missing_video_errors_without_creating_poisoned_cache_and_concurrent_filmstrip_is_safe() {
        let temp = TempDir::new().unwrap();
        let missing = temp.path().join("does-not-exist.mp4");
        let wf_dir = temp.path().join("waveforms");
        let fs_dir = temp.path().join("filmstrips");

        assert!(extract_waveform_peaks(&missing, &wf_dir, "missing1", 32).is_err());
        assert!(!wf_dir.join("missing1.json").exists());
        assert!(extract_filmstrip_frames(&missing, &fs_dir, "missing1", 3.0, 4).is_err());
        assert!(extract_filmstrip_sprite(&missing, &fs_dir, "missing1", 3.0, 4).is_err());
        assert!(!sprite_path_for(&fs_dir, "missing1").exists());

        let video = temp.path().join("concurrent.mp4");
        create_sine_mp4(&video, 2);

        let handles: Vec<_> = (0..3)
            .map(|_| {
                let v = video.clone();
                let d = fs_dir.clone();
                std::thread::spawn(move || extract_filmstrip_frames(&v, &d, "sameid", 2.0, 4))
            })
            .collect();
        for h in handles {
            let frames = h.join().unwrap().unwrap();
            assert!(!frames.is_empty());
        }

        let sprite_handles: Vec<_> = (0..3)
            .map(|_| {
                let v = video.clone();
                let d = fs_dir.clone();
                std::thread::spawn(move || extract_filmstrip_sprite(&v, &d, "sameid", 2.0, 4))
            })
            .collect();
        for h in sprite_handles {
            let sprite = h.join().unwrap().unwrap();
            assert_eq!(sprite.frame_count, 4);
            assert!(sprite.path.exists());
        }
    }

    #[test]
    fn sprite_handles_short_long_and_corrupt_videos() {
        let temp = TempDir::new().unwrap();
        let fs_dir = temp.path().join("fs");

        // 0.4 sn kısa klip: effective_count = 6 (12 yerine) olmalı ve siyah boş kare olmamalı.
        let short_video = temp.path().join("short.mp4");
        let status_short = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=orange:s=320x180:d=0.4:r=30",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(ffmpeg_path_arg(&short_video))
            .status()
            .expect("ffmpeg çalıştırılabilmeli");
        assert!(status_short.success());
        let short_sprite = extract_filmstrip_sprite(&short_video, &fs_dir, "shortid", 0.4, 12).unwrap();
        assert_eq!(short_sprite.frame_count, 6);
        assert!(short_sprite.path.exists());

        // 7 sn uzun klip: -skip_frame nokey yolunu da çalıştırır.
        let long_video = temp.path().join("long.mp4");
        create_sine_mp4(&long_video, 7);
        let long_sprite = extract_filmstrip_sprite(&long_video, &fs_dir, "longid", 7.0, 8).unwrap();
        assert_eq!(long_sprite.frame_count, 8);
        assert!(long_sprite.path.exists());

        // 0 byte bozuk dosya: hata dönmeli, önbellek bırakmamalı.
        let corrupt = temp.path().join("corrupt.mp4");
        fs::write(&corrupt, b"").unwrap();
        assert!(extract_filmstrip_sprite(&corrupt, &fs_dir, "badid", 5.0, 6).is_err());
        assert!(!sprite_path_for(&fs_dir, "badid").exists());
    }

    #[test]
    fn extract_track_waveform_peaks_two_track_sine_vs_silence_and_cache() {
        let temp = TempDir::new().unwrap();
        let video = temp.path().join("two_track_wf.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=navy:s=320x180:d=3:r=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=3",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-map",
                "2:a:0",
                "-t",
                "3",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
            ])
            .arg(ffmpeg_path_arg(&video))
            .status()
            .expect("ffmpeg çalıştırılabilmeli");
        assert!(status.success());

        let wf_dir = temp.path().join("waveforms");
        let t0 = extract_track_waveform_peaks(&video, &wf_dir, "trackclip", 0, 64).unwrap();
        let t1 = extract_track_waveform_peaks(&video, &wf_dir, "trackclip", 1, 64).unwrap();

        assert_eq!(t0.len(), 64);
        assert_eq!(t1.len(), 64);
        let t0_max = t0.iter().copied().fold(0.0f32, f32::max);
        let t1_max = t1.iter().copied().fold(0.0f32, f32::max);
        assert!(t0_max > 0.5, "track 0 sinüs max > 0.5 olmalı, gelen: {t0_max}");
        assert!(t1_max < 0.05, "track 1 sessizlik max < 0.05 olmalı, gelen: {t1_max}");
        assert!(wf_dir.join("trackclip_a0.json").exists());
        assert!(wf_dir.join("trackclip_a1.json").exists());

        // Önbellekten okuma
        let t0_cached = extract_track_waveform_peaks(&video, &wf_dir, "trackclip", 0, 64).unwrap();
        assert_eq!(t0, t0_cached);

        // Toplu çıkarım
        let all = extract_editable_track_waveforms(&video, &wf_dir, "trackclip", &[0, 1], 64);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].0, 0);
        assert_eq!(all[1].0, 1);

        // Eksik ve bozuk dosyalarda önbellek zehirlenmemeli
        let missing = temp.path().join("missing.mp4");
        assert!(extract_track_waveform_peaks(&missing, &wf_dir, "miss", 0, 32).is_err());
        assert!(!wf_dir.join("miss_a0.json").exists());

        let corrupt = temp.path().join("corrupt.mp4");
        fs::write(&corrupt, b"not a video").unwrap();
        assert!(extract_track_waveform_peaks(&corrupt, &wf_dir, "bad", 0, 32).is_err());
        assert!(!wf_dir.join("bad_a0.json").exists());
    }
}
