use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use chrono::{DateTime, Local, Utc};
use rustrec_core::{resolve_unique_clip_path, AppConfig, ClipMetadata, GameInfo};
use walkdir::WalkDir;

use crate::error::MediaError;
use crate::probe::probe_video;
use crate::thumbnail::{
    clip_id_for_path, generate_thumbnail, thumbnail_path_for, DEFAULT_THUMB_WIDTH,
};

const SUPPORTED_EXTENSIONS: [&str; 2] = ["mp4", "mkv"];
static LIB_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn is_cross_device_error(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        const ERROR_NOT_SAME_DEVICE: i32 = 17;
        err.kind() == std::io::ErrorKind::CrossesDevices
            || err.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE)
    }
    #[cfg(not(windows))]
    {
        const EXDEV: i32 = 18;
        err.kind() == std::io::ErrorKind::CrossesDevices
            || err.raw_os_error() == Some(EXDEV)
    }
}

/// Aynı dosya sisteminde `rename`, farklı dosya sistemlerinde (`EXDEV` / Windows `ERROR_NOT_SAME_DEVICE`) atomik kopyala + sil yapar.
pub fn move_file_safely(src: &Path, dst: &Path) -> Result<(), MediaError> {
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if is_cross_device_error(&err) => {
            let file_name = dst
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("clip.mp4");
            let seq = LIB_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

            let wrap_io = |stage: &str, from: &Path, to: &Path, e: std::io::Error| {
                std::io::Error::new(
                    e.kind(),
                    format!("{stage} başarısız ({} -> {}): {e}", from.display(), to.display()),
                )
            };

            let copy_res = (|| -> Result<(), std::io::Error> {
                fs::copy(src, &tmp_path).map_err(|e| wrap_io("copy", src, &tmp_path, e))?;
                // Windows'ta FlushFileBuffers (sync_all) GENERIC_WRITE ister;
                // salt-okunur File::open() üzerinde ERROR_ACCESS_DENIED (os error 5) döner.
                let file = OpenOptions::new()
                    .write(true)
                    .open(&tmp_path)
                    .map_err(|e| wrap_io("open", &tmp_path, dst, e))?;
                file.sync_all()
                    .map_err(|e| wrap_io("sync", &tmp_path, dst, e))?;
                drop(file);
                fs::rename(&tmp_path, dst).map_err(|e| wrap_io("rename", &tmp_path, dst, e))?;
                fs::remove_file(src).map_err(|e| wrap_io("remove_file", src, dst, e))?;
                Ok(())
            })();

            if let Err(copy_err) = copy_res {
                let _ = fs::remove_file(&tmp_path);
                return Err(MediaError::Io(copy_err));
            }
            Ok(())
        }
        Err(err) => Err(MediaError::Io(std::io::Error::new(
            err.kind(),
            format!(
                "rename başarısız ({} -> {}): {err}",
                src.display(),
                dst.display()
            ),
        ))),
    }
}

/// Klip klasörlerini temiz tutmak için metadata JSON önbellek dizinini döndürür:
/// `thumbnail_cache_dir`'in kardeş `meta` klasörü (varsayılan `~/.cache/rustrec/meta`).
pub fn metadata_dir_for(config: &AppConfig) -> PathBuf {
    config
        .general
        .thumbnail_cache_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(&config.general.thumbnail_cache_dir)
        .join("meta")
}

pub fn save_clip_metadata(config: &AppConfig, clip: &ClipMetadata) -> Result<PathBuf, MediaError> {
    let meta_dir = metadata_dir_for(config);
    fs::create_dir_all(&meta_dir)?;

    let path = meta_dir.join(format!("{}.json", clip.id));
    let seq = LIB_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = meta_dir.join(format!(".{}.json.tmp.{}.{seq}", clip.id, std::process::id()));
    let json = serde_json::to_string_pretty(clip)?;

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, &path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(MediaError::Io(err));
    }

    Ok(path)
}

pub fn load_clip_metadata(config: &AppConfig, clip_id: &str) -> Option<ClipMetadata> {
    load_clip_metadata_in_dir(&metadata_dir_for(config), clip_id)
}

fn load_clip_metadata_in_dir(meta_dir: &Path, clip_id: &str) -> Option<ClipMetadata> {
    let path = meta_dir.join(format!("{clip_id}.json"));
    let content = fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Verilen klip kimliğine ait tüm önbellek dosyalarını (metadata JSON, küçük resim,
/// ses dalga formu JSON ve kare şeridi klasörü) güvenli biçimde siler.
pub fn delete_clip_caches(config: &AppConfig, clip_id: &str) {
    let meta = metadata_dir_for(config).join(format!("{clip_id}.json"));
    if meta.exists() {
        let _ = fs::remove_file(meta);
    }

    let thumb = thumbnail_path_for(&config.general.thumbnail_cache_dir, clip_id);
    if thumb.exists() {
        let _ = fs::remove_file(thumb);
    }

    let wf = crate::waveform::waveform_cache_dir(config).join(format!("{clip_id}.json"));
    if wf.exists() {
        let _ = fs::remove_file(wf);
    }

    let fs_root = crate::waveform::filmstrip_cache_dir(config);
    let fs_dir = fs_root.join(clip_id);
    if fs_dir.is_dir() {
        let _ = fs::remove_dir_all(fs_dir);
    }

    let sprite = crate::waveform::sprite_path_for(&fs_root, clip_id);
    if sprite.exists() {
        let _ = fs::remove_file(sprite);
    }
}

fn is_hex_clip_id(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Kütüphanede artık bulunmayan kliplere ait yetim önbellek dosyalarını
/// (`meta`, `thumbnails`, `waveforms`, `filmstrips`) temizler; silinen öğe sayısını döner.
/// Devam eden yazma işlemlerini bozmamak için `.` ile başlayan geçici dosyalar atlanır.
pub fn prune_orphaned_caches(config: &AppConfig, active_ids: &HashSet<String>) -> usize {
    let mut removed = 0usize;

    let file_dirs: [(PathBuf, &str); 3] = [
        (metadata_dir_for(config), "json"),
        (config.general.thumbnail_cache_dir.clone(), "jpg"),
        (crate::waveform::waveform_cache_dir(config), "json"),
    ];

    for (dir, expected_ext) in file_dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if is_hidden(&path) || !path.is_file() {
                continue;
            }
            let ext_ok = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case(expected_ext));
            if !ext_ok {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if is_hex_clip_id(stem) && !active_ids.contains(stem) && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }

    let filmstrip_root = crate::waveform::filmstrip_cache_dir(config);
    if let Ok(entries) = fs::read_dir(&filmstrip_root) {
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if is_hidden(&path) {
                continue;
            }
            if path.is_dir() {
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if is_hex_clip_id(name)
                    && !active_ids.contains(name)
                    && fs::remove_dir_all(&path).is_ok()
                {
                    removed += 1;
                }
            } else if path.is_file() {
                let is_jpg = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("jpg"));
                if !is_jpg {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if let Some(clip_id) = stem.strip_suffix("_sprite") {
                    if is_hex_clip_id(clip_id)
                        && !active_ids.contains(clip_id)
                        && fs::remove_file(&path).is_ok()
                    {
                        removed += 1;
                    }
                }
            }
        }
    }

    removed
}

/// Klip dosya adı gövdesini güvenli hale getirir.
/// Linux/macOS'ta saat ayracı `:` korunur; Windows'ta `:` ve ayrılmış aygıt adları (`CON`, `NUL` vb.) korunmaz.
pub fn sanitize_clip_stem(raw: &str) -> String {
    sanitize_clip_stem_for_platform(raw, cfg!(windows))
}

fn sanitize_clip_stem_for_platform(raw: &str, windows_rules: bool) -> String {
    const FORBIDDEN: &[char] = &['/', '\\', '*', '?', '"', '<', '>', '|'];
    let filtered: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || FORBIDDEN.contains(&c) || (windows_rules && c == ':') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let mut stem = filtered
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .to_string();
    if windows_rules && is_windows_reserved_stem(&stem) {
        stem.push('_');
    }
    stem
}

fn is_windows_reserved_stem(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or(stem);
    matches!(
        base.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Klip metadata alanlarını (`favorite`, `description`, `tags` vb.) atomik kaydeder.
pub fn update_clip_metadata(clip: &ClipMetadata, config: &AppConfig) -> Result<(), MediaError> {
    save_clip_metadata(config, clip).map(|_| ())
}

fn is_case_only_rename_for_platform(old_path: &Path, new_path: &Path, case_insensitive: bool) -> bool {
    if !case_insensitive || old_path == new_path || old_path.parent() != new_path.parent() {
        return false;
    }
    let (Some(old_name), Some(new_name)) = (
        old_path.file_name().and_then(|n| n.to_str()),
        new_path.file_name().and_then(|n| n.to_str()),
    ) else {
        return false;
    };
    old_name != new_name && old_name.to_lowercase() == new_name.to_lowercase()
}

/// Klibi aynı klasör içinde yeniden adlandırır; thumbnail/waveform/filmstrip/metadata
/// önbelleğini yeni klip kimliğine taşır.
pub fn rename_clip(
    clip: &ClipMetadata,
    new_stem: &str,
    config: &AppConfig,
) -> Result<ClipMetadata, MediaError> {
    let clean_stem = sanitize_clip_stem(new_stem);
    if clean_stem.is_empty() {
        return Err(MediaError::InvalidRange(
            "dosya adı boş olamaz".to_string(),
        ));
    }

    let parent = clip
        .file_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let ext = clip
        .file_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mp4");
    let new_path = parent.join(format!("{clean_stem}.{ext}"));

    if new_path == clip.file_path {
        return Ok(clip.clone());
    }
    let case_only = is_case_only_rename_for_platform(&clip.file_path, &new_path, cfg!(windows));
    if !case_only && new_path.exists() {
        return Err(MediaError::InvalidRange(format!(
            "\"{clean_stem}.{ext}\" adında bir klip zaten var"
        )));
    }

    fs::rename(&clip.file_path, &new_path)?;

    let old_id = clip.id.clone();
    let new_id = clip_id_for_path(&new_path);

    let new_thumb = if let Some(old_thumb) = &clip.thumbnail_path {
        let target = thumbnail_path_for(&config.general.thumbnail_cache_dir, &new_id);
        if old_thumb.exists() && fs::rename(old_thumb, &target).is_ok() {
            Some(target)
        } else if old_thumb.exists() {
            Some(old_thumb.clone())
        } else {
            None
        }
    } else {
        None
    };

    // Waveform, filmstrip ve metadata önbelleğini yeni klip kimliğine taşı
    if old_id != new_id {
        let wf_dir = crate::waveform::waveform_cache_dir(config);
        let old_wf = wf_dir.join(format!("{old_id}.json"));
        if old_wf.exists() {
            let _ = fs::rename(old_wf, wf_dir.join(format!("{new_id}.json")));
        }
        let fs_dir = crate::waveform::filmstrip_cache_dir(config);
        let old_fs = fs_dir.join(&old_id);
        if old_fs.is_dir() {
            let target_fs = fs_dir.join(&new_id);
            if target_fs.exists() {
                let _ = fs::remove_dir_all(&target_fs);
            }
            let _ = fs::rename(old_fs, target_fs);
        }
        let old_sprite = crate::waveform::sprite_path_for(&fs_dir, &old_id);
        if old_sprite.exists() {
            let target_sprite = crate::waveform::sprite_path_for(&fs_dir, &new_id);
            let _ = fs::rename(old_sprite, target_sprite);
        }

        let old_meta = metadata_dir_for(config).join(format!("{old_id}.json"));
        if old_meta.exists() {
            let _ = fs::remove_file(old_meta);
        }
    }

    let mut updated = clip.clone();
    updated.id = new_id;
    updated.file_path = new_path;
    updated.thumbnail_path = new_thumb;
    save_clip_metadata(config, &updated)?;
    Ok(updated)
}

/// Ham kaydedilen klibi `~/Videos/<ProgramAdı>/<ProgramAdı>-GG-AA-YY-SS:DD.mp4` yoluna taşır,
/// `ffprobe` metadata'sını okur, otomatik thumbnail üretir ve önbelleğe kaydeder.
pub fn ingest_raw_clip(
    raw_path: &Path,
    game: GameInfo,
    config: &AppConfig,
    timestamp: DateTime<Local>,
) -> Result<ClipMetadata, MediaError> {
    let ext = raw_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| config.recorder.container.extension());

    let dst_path = resolve_unique_clip_path(
        &config.general.clips_dir,
        &game.folder_name,
        timestamp,
        &config.naming.date_separator,
        ext,
    );

    move_file_safely(raw_path, &dst_path)?;

    let probe = probe_video(&dst_path)?;
    let clip_id = clip_id_for_path(&dst_path);
    let thumb_out = thumbnail_path_for(&config.general.thumbnail_cache_dir, &clip_id);

    let thumbnail_path = match generate_thumbnail(
        &dst_path,
        &thumb_out,
        probe.duration_secs,
        DEFAULT_THUMB_WIDTH,
    ) {
        Ok(path) => Some(path),
        Err(err) => {
            tracing::warn!(
                clip = %dst_path.display(),
                error = %err,
                "Thumbnail üretilemedi, klip metadata'sız thumbnail ile kaydediliyor"
            );
            None
        }
    };

    let clip = ClipMetadata {
        id: clip_id,
        file_path: dst_path,
        thumbnail_path,
        game,
        created_at: timestamp.with_timezone(&Utc),
        duration_secs: probe.duration_secs,
        width: probe.width,
        height: probe.height,
        fps: probe.fps,
        file_size_bytes: probe.file_size_bytes,
        video_codec: probe.video_codec,
        audio_streams: probe.audio_streams,
        favorite: false,
        description: String::new(),
        tags: Vec::new(),
    };

    if let Err(err) = save_clip_metadata(config, &clip) {
        tracing::warn!(clip_id = %clip.id, error = %err, "Klip metadata önbelleğe yazılamadı");
    }

    Ok(clip)
}

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with('.'))
}

fn is_supported_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| SUPPORTED_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

struct UncachedVideo {
    path: PathBuf,
    clip_id: String,
    created_at: DateTime<Utc>,
}

fn probe_and_cache_clip(item: UncachedVideo, config: &AppConfig) -> Option<ClipMetadata> {
    let probe = match probe_video(&item.path) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(path = %item.path.display(), error = %err, "Video taranamadı, atlanıyor");
            return None;
        }
    };

    let folder_name = item
        .path
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .unwrap_or("Desktop")
        .to_string();

    let thumb_out = thumbnail_path_for(&config.general.thumbnail_cache_dir, &item.clip_id);
    let thumbnail_path = if thumb_out.exists() {
        Some(thumb_out)
    } else {
        generate_thumbnail(
            &item.path,
            &thumb_out,
            probe.duration_secs,
            DEFAULT_THUMB_WIDTH,
        )
        .ok()
    };

    let clip = ClipMetadata {
        id: item.clip_id,
        file_path: item.path,
        thumbnail_path,
        game: GameInfo {
            name: folder_name.clone(),
            folder_name,
            steam_app_id: None,
            window_class: None,
            window_title: None,
            pid: None,
        },
        created_at: item.created_at,
        duration_secs: probe.duration_secs,
        width: probe.width,
        height: probe.height,
        fps: probe.fps,
        file_size_bytes: probe.file_size_bytes,
        video_codec: probe.video_codec,
        audio_streams: probe.audio_streams,
        favorite: false,
        description: String::new(),
        tags: Vec::new(),
    };

    let _ = save_clip_metadata(config, &clip);
    Some(clip)
}

/// `clips_dir/<ProgramAdı>/*.{mp4,mkv}` kliplerini tarar ve en yeniden eskiye sıralar.
pub fn scan_library(config: &AppConfig) -> Result<Vec<ClipMetadata>, MediaError> {
    let clips_dir = &config.general.clips_dir;
    if !clips_dir.exists() {
        return Ok(Vec::new());
    }

    let meta_dir = metadata_dir_for(config);
    let mut clips = Vec::new();
    let mut active_ids = HashSet::new();
    let mut uncached: Vec<UncachedVideo> = Vec::new();

    for entry in WalkDir::new(clips_dir)
        .min_depth(2)
        .max_depth(2)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_hidden(e.path()))
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !is_supported_video(path) {
            continue;
        }

        let file_meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(_) => fs::metadata(path)?,
        };
        let file_size = file_meta.len();
        let clip_id = clip_id_for_path(path);
        active_ids.insert(clip_id.clone());

        if let Some(mut cached) = load_clip_metadata_in_dir(&meta_dir, &clip_id) {
            if cached.file_path == path && cached.file_size_bytes == file_size {
                let thumb_valid = cached
                    .thumbnail_path
                    .as_deref()
                    .is_some_and(|p| p.exists());
                if !thumb_valid {
                    let thumb_out =
                        thumbnail_path_for(&config.general.thumbnail_cache_dir, &clip_id);
                    if thumb_out.exists() {
                        cached.thumbnail_path = Some(thumb_out);
                        let _ = save_clip_metadata(config, &cached);
                    } else if let Ok(generated) = generate_thumbnail(
                        path,
                        &thumb_out,
                        cached.duration_secs,
                        DEFAULT_THUMB_WIDTH,
                    ) {
                        cached.thumbnail_path = Some(generated);
                        let _ = save_clip_metadata(config, &cached);
                    }
                }
                clips.push(cached);
                continue;
            }
        }

        let created_at = file_meta
            .modified()
            .ok()
            .or_else(|| file_meta.created().ok())
            .map(DateTime::<Utc>::from)
            .unwrap_or_else(Utc::now);

        uncached.push(UncachedVideo {
            path: path.to_path_buf(),
            clip_id,
            created_at,
        });
    }

    if uncached.len() <= 1 {
        for item in uncached {
            if let Some(clip) = probe_and_cache_clip(item, config) {
                clips.push(clip);
            }
        }
    } else {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(2, 4)
            .min(uncached.len());
        let queue = Mutex::new(uncached);
        let probed = Mutex::new(Vec::new());

        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| loop {
                    let next = queue.lock().ok().and_then(|mut q| q.pop());
                    let Some(item) = next else {
                        break;
                    };
                    if let Some(clip) = probe_and_cache_clip(item, config) {
                        if let Ok(mut out) = probed.lock() {
                            out.push(clip);
                        }
                    }
                });
            }
        });

        if let Ok(mut out) = probed.into_inner() {
            clips.append(&mut out);
        }
    }

    if clips_dir.is_dir() {
        let _ = prune_orphaned_caches(config, &active_ids);
    }

    clips.sort_by_key(|a| std::cmp::Reverse(a.created_at));
    Ok(clips)
}

/// Klip klasörünün içerik parmak izi: ekleme, silme, yeniden adlandırma, klasör taşıma ve
/// dosya boyutu/değişiklik zamanı güncellemelerinin tamamını algılar.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClipsDirFingerprint {
    pub clips_dir: PathBuf,
    pub count: usize,
    pub content_hash: u64,
}

fn fnv1a_update(hash: &mut u64, bytes: &[u8]) {
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

/// `scan_library` ile uyumlu şekilde `clips_dir/<ProgramAdı>/*.{mp4,mkv}` yapısının
/// kararlı içerik parmak izini hesaplar (gizli dosya/klasörleri atlar).
pub fn compute_clips_dir_fingerprint(clips_dir: &Path) -> ClipsDirFingerprint {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

    let Ok(entries) = fs::read_dir(clips_dir) else {
        return ClipsDirFingerprint {
            clips_dir: clips_dir.to_path_buf(),
            count: 0,
            content_hash: FNV_OFFSET,
        };
    };

    let mut records: Vec<(String, String, u64, u128)> = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if is_hidden(&path) || !path.is_dir() {
            continue;
        }
        let Ok(sub) = fs::read_dir(&path) else {
            continue;
        };
        let dir_key = entry.file_name().to_string_lossy().into_owned();
        for file in sub.filter_map(Result::ok) {
            let fpath = file.path();
            if is_hidden(&fpath) || !is_supported_video(&fpath) {
                continue;
            }
            let Ok(meta) = file.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let mtime_nanos = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            records.push((
                dir_key.clone(),
                file.file_name().to_string_lossy().into_owned(),
                meta.len(),
                mtime_nanos,
            ));
        }
    }

    records.sort();
    let mut hash = FNV_OFFSET;
    for (dir_key, file_key, len, mtime_nanos) in &records {
        fnv1a_update(&mut hash, dir_key.as_bytes());
        fnv1a_update(&mut hash, b"/");
        fnv1a_update(&mut hash, file_key.as_bytes());
        fnv1a_update(&mut hash, &[0]);
        fnv1a_update(&mut hash, &len.to_le_bytes());
        fnv1a_update(&mut hash, &mtime_nanos.to_le_bytes());
    }

    ClipsDirFingerprint {
        clips_dir: clips_dir.to_path_buf(),
        count: records.len(),
        content_hash: hash,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::process::Command;
    use tempfile::TempDir;

    fn create_test_mp4(path: &Path) {
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=640x360:d=2:r=30",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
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
                "2",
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
        assert!(status.success(), "test mp4 oluşturulamadı");
    }

    #[test]
    fn ingest_and_scan_library_end_to_end() {
        let temp = TempDir::new().unwrap();
        let raw_dir = temp.path().join("raw");
        let clips_dir = temp.path().join("Videos");
        let cache_dir = temp.path().join("cache");
        fs::create_dir_all(&raw_dir).unwrap();

        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = clips_dir.clone();
        cfg.general.thumbnail_cache_dir = cache_dir.join("thumbnails");
        cfg.general.temp_dir = raw_dir.clone();

        let raw1 = raw_dir.join("raw1.mp4");
        let raw2 = raw_dir.join("raw2.mp4");
        create_test_mp4(&raw1);
        create_test_mp4(&raw2);

        let game = GameInfo {
            name: "Counter-Strike 2".to_string(),
            folder_name: "Counter-Strike 2".to_string(),
            steam_app_id: Some(730),
            window_class: Some("cs2".to_string()),
            window_title: Some("Counter-Strike 2".to_string()),
            pid: Some(1234),
        };

        let ts1 = Local.with_ymd_and_hms(2026, 12, 21, 21, 0, 10).single().unwrap();
        let ts2 = Local.with_ymd_and_hms(2026, 12, 21, 21, 0, 45).single().unwrap();

        let clip1 = ingest_raw_clip(&raw1, game.clone(), &cfg, ts1).unwrap();
        let clip2 = ingest_raw_clip(&raw2, game, &cfg, ts2).unwrap();

        assert_eq!(clip1.created_at, ts1.with_timezone(&Utc));
        assert_eq!(clip2.created_at, ts2.with_timezone(&Utc));

        assert_eq!(
            clip1.file_path,
            clips_dir
                .join("Counter-Strike 2")
                .join("Counter-Strike 2-21-12-26-21:00.mp4")
        );
        assert_eq!(
            clip2.file_path,
            clips_dir
                .join("Counter-Strike 2")
                .join("Counter-Strike 2-21-12-26-21:00_2.mp4")
        );
        assert!(!raw1.exists());
        assert!(!raw2.exists());

        // Klip klasöründe yalnızca .mp4 dosyaları olmalı (JSON çöplüğü yok)
        let mut names: Vec<String> = fs::read_dir(clips_dir.join("Counter-Strike 2"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "Counter-Strike 2-21-12-26-21:00.mp4",
                "Counter-Strike 2-21-12-26-21:00_2.mp4"
            ]
        );

        assert_eq!(clip1.audio_streams.len(), 2);
        assert_eq!(clip1.width, 640);
        assert_eq!(clip1.height, 360);
        assert!(clip1.duration_secs > 1.5);

        let thumb1 = clip1.thumbnail_path.as_ref().expect("thumbnail üretilmeli");
        assert!(thumb1.starts_with(&cfg.general.thumbnail_cache_dir));
        assert!(fs::metadata(thumb1).unwrap().len() > 0);

        let scanned = scan_library(&cfg).unwrap();
        assert_eq!(scanned.len(), 2);
        assert_eq!(scanned[0].id, clip2.id);
        assert_eq!(scanned[1].id, clip1.id);
        assert_eq!(scanned[0].created_at, ts2.with_timezone(&Utc));
        assert_eq!(scanned[1].created_at, ts1.with_timezone(&Utc));
        assert!(scanned[0].thumbnail_path.as_ref().unwrap().exists());
        assert!(scanned[1].thumbnail_path.as_ref().unwrap().exists());
    }

    #[test]
    fn scan_library_fallback_uses_file_mtime_for_exact_time_of_day() {
        let temp = TempDir::new().unwrap();
        let clips_dir = temp.path().join("Videos");
        let cache_dir = temp.path().join("cache");
        let game_dir = clips_dir.join("Valorant");
        fs::create_dir_all(&game_dir).unwrap();

        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = clips_dir;
        cfg.general.thumbnail_cache_dir = cache_dir.join("thumbnails");
        cfg.general.temp_dir = cache_dir.join("tmp");

        let clip_path = game_dir.join("Valorant-14-07-25-16:37.mp4");
        create_test_mp4(&clip_path);

        let expected_utc = Utc.with_ymd_and_hms(2025, 7, 14, 16, 37, 22).unwrap();
        let mtime = std::time::SystemTime::from(expected_utc);
        File::options()
            .write(true)
            .open(&clip_path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();

        let scanned = scan_library(&cfg).unwrap();
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].created_at, expected_utc);
    }

    #[test]
    fn scan_library_never_indexes_one_off_discord_exports() {
        let temp = TempDir::new().unwrap();
        let clips_dir = temp.path().join("Videos");
        let cache_dir = temp.path().join("cache");
        fs::create_dir_all(&clips_dir).unwrap();

        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = clips_dir.clone();
        cfg.general.thumbnail_cache_dir = cache_dir.join("thumbnails");
        cfg.general.temp_dir = cache_dir.join("tmp");

        let original = clips_dir.join("CS2").join("CS2-21-12-26.mp4");
        let discord_out = crate::discord::prepare_one_off_discord_output(&cfg, &original);
        fs::create_dir_all(discord_out.parent().unwrap()).unwrap();
        create_test_mp4(&discord_out);
        assert!(discord_out.exists());

        let scanned = scan_library(&cfg).unwrap();
        assert!(
            scanned.is_empty(),
            "tek kullanımlık Discord çıktısı kütüphane taramasına asla dahil edilmemeli"
        );
    }

    #[test]
    fn scan_library_handles_missing_and_empty_clips_dir() {
        let temp = TempDir::new().unwrap();
        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = temp.path().join("does-not-exist");
        cfg.general.thumbnail_cache_dir = temp.path().join("cache").join("thumbnails");

        assert!(scan_library(&cfg).unwrap().is_empty());

        fs::create_dir_all(cfg.general.clips_dir.join(".trash")).unwrap();
        fs::write(cfg.general.clips_dir.join(".trash").join("ignored.mp4"), b"x").unwrap();
        fs::create_dir_all(cfg.general.clips_dir.join("CS2")).unwrap();
        fs::write(cfg.general.clips_dir.join("CS2").join("notes.txt"), b"hello").unwrap();

        assert!(scan_library(&cfg).unwrap().is_empty());
    }

    #[test]
    fn rename_and_update_clip_metadata_moves_caches() {
        let temp = TempDir::new().unwrap();
        let raw_dir = temp.path().join("raw");
        fs::create_dir_all(&raw_dir).unwrap();

        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = temp.path().join("Videos");
        cfg.general.thumbnail_cache_dir = temp.path().join("cache").join("thumbnails");
        cfg.general.temp_dir = raw_dir.clone();

        let raw = raw_dir.join("raw.mp4");
        create_test_mp4(&raw);

        let game = GameInfo {
            name: "CS2".to_string(),
            folder_name: "CS2".to_string(),
            steam_app_id: Some(730),
            window_class: Some("cs2".to_string()),
            window_title: Some("CS2".to_string()),
            pid: Some(1234),
        };
        let ts = Local.with_ymd_and_hms(2026, 12, 21, 21, 0, 0).single().unwrap();
        let mut clip = ingest_raw_clip(&raw, game, &cfg, ts).unwrap();
        clip.favorite = true;
        clip.description = "Üçlü vuruş".to_string();
        clip.tags = vec!["ace".to_string(), "deagle".to_string()];
        update_clip_metadata(&clip, &cfg).unwrap();

        let fs_dir = crate::waveform::filmstrip_cache_dir(&cfg);
        fs::create_dir_all(&fs_dir).unwrap();
        let old_sprite = crate::waveform::sprite_path_for(&fs_dir, &clip.id);
        fs::write(&old_sprite, b"sprite").unwrap();

        let renamed = rename_clip(&clip, "CS2 / Ace: 21:00", &cfg).unwrap();
        assert!(renamed.file_path.exists());
        assert!(!clip.file_path.exists());
        assert_eq!(
            renamed.file_path.file_name().and_then(|n| n.to_str()),
            Some("CS2 Ace: 21:00.mp4")
        );
        assert!(renamed.favorite);
        assert_eq!(renamed.description, "Üçlü vuruş");
        assert_eq!(renamed.tags, vec!["ace", "deagle"]);
        assert!(load_clip_metadata(&cfg, &clip.id).is_none());
        assert!(load_clip_metadata(&cfg, &renamed.id).is_some());
        assert!(renamed.thumbnail_path.as_ref().is_some_and(|p| p.exists()));
        assert!(!old_sprite.exists());
        assert!(crate::waveform::sprite_path_for(&fs_dir, &renamed.id).exists());
    }

    #[test]
    fn delete_clip_caches_and_prune_orphaned_caches_work() {
        let temp = TempDir::new().unwrap();
        let cache_dir = temp.path().join("cache");

        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = temp.path().join("Videos");
        cfg.general.thumbnail_cache_dir = cache_dir.join("thumbnails");
        cfg.general.temp_dir = cache_dir.join("tmp");

        let active_id = "0123456789abcdef";
        let orphan_id = "fedcba9876543210";

        let meta_dir = metadata_dir_for(&cfg);
        let thumb_dir = cfg.general.thumbnail_cache_dir.clone();
        let wf_dir = crate::waveform::waveform_cache_dir(&cfg);
        let fs_dir = crate::waveform::filmstrip_cache_dir(&cfg);

        fs::create_dir_all(&meta_dir).unwrap();
        fs::create_dir_all(&thumb_dir).unwrap();
        fs::create_dir_all(&wf_dir).unwrap();
        fs::create_dir_all(fs_dir.join(active_id)).unwrap();
        fs::create_dir_all(fs_dir.join(orphan_id)).unwrap();

        for id in [active_id, orphan_id] {
            fs::write(meta_dir.join(format!("{id}.json")), b"{}").unwrap();
            fs::write(thumb_dir.join(format!("{id}.jpg")), b"jpg").unwrap();
            fs::write(wf_dir.join(format!("{id}.json")), b"[]").unwrap();
            fs::write(fs_dir.join(id).join("f_01.jpg"), b"frame").unwrap();
            fs::write(crate::waveform::sprite_path_for(&fs_dir, id), b"sprite").unwrap();
        }
        // Geçici .tmp dosyası asla yetim temizliğine kurban gitmemeli
        let inflight_tmp = wf_dir.join(".inflight.json.tmp.1");
        fs::write(&inflight_tmp, b"[]").unwrap();
        let inflight_sprite = fs_dir.join(".0123456789abcdef_sprite.tmp.1.jpg");
        fs::write(&inflight_sprite, b"tmp").unwrap();

        let mut active = HashSet::new();
        active.insert(active_id.to_string());
        let removed = prune_orphaned_caches(&cfg, &active);
        assert_eq!(removed, 5);

        assert!(!meta_dir.join(format!("{orphan_id}.json")).exists());
        assert!(!thumb_dir.join(format!("{orphan_id}.jpg")).exists());
        assert!(!wf_dir.join(format!("{orphan_id}.json")).exists());
        assert!(!fs_dir.join(orphan_id).exists());
        assert!(!crate::waveform::sprite_path_for(&fs_dir, orphan_id).exists());

        assert!(meta_dir.join(format!("{active_id}.json")).exists());
        assert!(thumb_dir.join(format!("{active_id}.jpg")).exists());
        assert!(wf_dir.join(format!("{active_id}.json")).exists());
        assert!(fs_dir.join(active_id).exists());
        assert!(crate::waveform::sprite_path_for(&fs_dir, active_id).exists());
        assert!(inflight_tmp.exists());
        assert!(inflight_sprite.exists());

        delete_clip_caches(&cfg, active_id);
        assert!(!meta_dir.join(format!("{active_id}.json")).exists());
        assert!(!thumb_dir.join(format!("{active_id}.jpg")).exists());
        assert!(!wf_dir.join(format!("{active_id}.json")).exists());
        assert!(!fs_dir.join(active_id).exists());
        assert!(!crate::waveform::sprite_path_for(&fs_dir, active_id).exists());
    }

    #[test]
    fn clips_dir_fingerprint_detects_add_rename_move_delete_and_ignores_hidden() {
        let temp = TempDir::new().unwrap();
        let clips_dir = temp.path().join("Videos");
        let cs2_dir = clips_dir.join("CS2");
        let val_dir = clips_dir.join("Valorant");
        let hidden_dir = clips_dir.join(".tmp_hidden");
        fs::create_dir_all(&cs2_dir).unwrap();
        fs::create_dir_all(&val_dir).unwrap();
        fs::create_dir_all(&hidden_dir).unwrap();

        let fp0 = compute_clips_dir_fingerprint(&clips_dir);
        assert_eq!(fp0.count, 0);

        fs::write(hidden_dir.join("ignored.mp4"), b"hidden").unwrap();
        fs::write(cs2_dir.join(".inprogress.mp4"), b"tmp").unwrap();
        assert_eq!(compute_clips_dir_fingerprint(&clips_dir), fp0);

        let clip_a = cs2_dir.join("CS2-21-12-26-23:04.mp4");
        fs::write(&clip_a, b"video-data").unwrap();
        let fp1 = compute_clips_dir_fingerprint(&clips_dir);
        assert_eq!(fp1.count, 1);
        assert_ne!(fp1, fp0);

        let clip_renamed = cs2_dir.join("CS2-clutch.mp4");
        fs::rename(&clip_a, &clip_renamed).unwrap();
        let fp2 = compute_clips_dir_fingerprint(&clips_dir);
        assert_eq!(fp2.count, 1);
        assert_ne!(fp2, fp1);

        let clip_moved = val_dir.join("CS2-clutch.mp4");
        fs::rename(&clip_renamed, &clip_moved).unwrap();
        let fp3 = compute_clips_dir_fingerprint(&clips_dir);
        assert_eq!(fp3.count, 1);
        assert_ne!(fp3, fp2);

        fs::remove_file(&clip_moved).unwrap();
        let fp4 = compute_clips_dir_fingerprint(&clips_dir);
        assert_eq!(fp4.count, 0);
        assert_eq!(fp4, fp0);
    }

    #[test]
    fn move_file_safely_moves_across_directories_and_cleans_source() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src_dir").join("clip.mp4");
        let dst = temp.path().join("nested").join("dst_dir").join("clip.mp4");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, b"sample-mp4-bytes").unwrap();

        move_file_safely(&src, &dst).unwrap();

        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"sample-mp4-bytes");
    }

    #[test]
    fn sanitize_clip_stem_handles_windows_rules_and_trailing_dots() {
        assert_eq!(
            sanitize_clip_stem_for_platform("CS2-21-12-26-23:04", false),
            "CS2-21-12-26-23:04"
        );
        assert_eq!(
            sanitize_clip_stem_for_platform("CS2-21-12-26-23:04...", true),
            "CS2-21-12-26-23 04"
        );
        assert_eq!(sanitize_clip_stem_for_platform("CON", true), "CON_");
        assert_eq!(sanitize_clip_stem_for_platform("nul.mp4", true), "nul.mp4_");
        assert_eq!(sanitize_clip_stem_for_platform("..test.. ", false), "test");
    }

    #[test]
    fn case_only_rename_detection_respects_platform_case_sensitivity() {
        let a = Path::new("/clips/CS2/ace.mp4");
        let b = Path::new("/clips/CS2/Ace.mp4");
        let c = Path::new("/clips/CS2/other.mp4");
        let d = Path::new("/clips/Valorant/Ace.mp4");

        assert!(is_case_only_rename_for_platform(a, b, true));
        assert!(!is_case_only_rename_for_platform(a, b, false));
        assert!(!is_case_only_rename_for_platform(a, a, true));
        assert!(!is_case_only_rename_for_platform(a, c, true));
        assert!(!is_case_only_rename_for_platform(a, d, true));
    }
}
