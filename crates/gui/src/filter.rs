use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use rustrec_core::{AppConfig, ClipMetadata};
use rustrec_media::delete_clip_caches;

const MONTHS_TR: [&str; 12] = [
    "Oca", "Şub", "Mar", "Nis", "May", "Haz", "Tem", "Ağu", "Eyl", "Eki", "Kas", "Ara",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortOrder {
    #[default]
    Newest,
    Oldest,
    Largest,
    Longest,
}

impl SortOrder {
    pub fn from_index(index: u32) -> Self {
        match index {
            1 => Self::Oldest,
            2 => Self::Largest,
            3 => Self::Longest,
            _ => Self::Newest,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct FilterState {
    pub selected_game: Option<String>,
    pub query: String,
    pub sort: SortOrder,
    pub favorites_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateBucket {
    Today,
    Yesterday,
    ThisWeek,
    ThisMonth,
    Older,
}

impl DateBucket {
    pub fn label(self) -> &'static str {
        match self {
            Self::Today => "Bugün",
            Self::Yesterday => "Dün",
            Self::ThisWeek => "Bu Hafta",
            Self::ThisMonth => "Bu Ay",
            Self::Older => "Daha Eski",
        }
    }
}

pub fn total_library_size_bytes(clips: &[ClipMetadata]) -> u64 {
    clips.iter().map(|c| c.file_size_bytes).sum()
}

pub fn date_bucket_for(created_at: DateTime<Utc>, now_local: DateTime<Local>) -> DateBucket {
    let created_local = created_at.with_timezone(&Local);
    let today = now_local.date_naive();
    let clip_date = created_local.date_naive();
    let days = (today - clip_date).num_days();
    if days <= 0 {
        DateBucket::Today
    } else if days == 1 {
        DateBucket::Yesterday
    } else if days < 7 {
        DateBucket::ThisWeek
    } else if clip_date.year() == today.year() && clip_date.month() == today.month() {
        DateBucket::ThisMonth
    } else {
        DateBucket::Older
    }
}

/// Sıralı klip listesini ardışık tarih başlıklarıyla gruplar.
pub fn group_clips_by_date(
    clips: &[ClipMetadata],
    now_local: DateTime<Local>,
) -> Vec<(DateBucket, Vec<ClipMetadata>)> {
    let mut groups: Vec<(DateBucket, Vec<ClipMetadata>)> = Vec::new();
    for clip in clips {
        let bucket = date_bucket_for(clip.created_at, now_local);
        if let Some((last_bucket, items)) = groups.last_mut() {
            if *last_bucket == bucket {
                items.push(clip.clone());
                continue;
            }
        }
        groups.push((bucket, vec![clip.clone()]));
    }
    groups
}

/// Klipleri program klasörlerine göre gruplar ve alfabetik olarak sayılarını döner.
pub fn group_game_counts(clips: &[ClipMetadata]) -> Vec<(String, usize)> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for clip in clips {
        *counts.entry(clip.game.folder_name.clone()).or_insert(0) += 1;
    }
    counts.into_iter().collect()
}

/// Seçili oyun, arama sorgusu ve sıralama ölçütüne göre klipleri filtreler.
pub fn filter_and_sort_clips(clips: &[ClipMetadata], filter: &FilterState) -> Vec<ClipMetadata> {
    let normalized_query = filter.query.trim().to_lowercase();
    let tokens: Vec<&str> = normalized_query.split_whitespace().collect();

    let mut result: Vec<ClipMetadata> = clips
        .iter()
        .filter(|clip| {
            if filter.favorites_only && !clip.favorite {
                return false;
            }
            if let Some(game) = &filter.selected_game {
                if &clip.game.folder_name != game {
                    return false;
                }
            }
            if !tokens.is_empty() {
                let file_name = clip
                    .file_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_lowercase)
                    .unwrap_or_default();
                let game_name = clip.game.name.to_lowercase();
                let folder_name = clip.game.folder_name.to_lowercase();
                let description = clip.description.to_lowercase();
                let tags_joined = clip.tags.join(" ").to_lowercase();
                let window_title = clip
                    .game
                    .window_title
                    .as_deref()
                    .map(str::to_lowercase)
                    .unwrap_or_default();
                let window_class = clip
                    .game
                    .window_class
                    .as_deref()
                    .map(str::to_lowercase)
                    .unwrap_or_default();

                let all_tokens_match = tokens.iter().all(|tok| {
                    file_name.contains(tok)
                        || game_name.contains(tok)
                        || folder_name.contains(tok)
                        || description.contains(tok)
                        || tags_joined.contains(tok)
                        || window_title.contains(tok)
                        || window_class.contains(tok)
                });
                if !all_tokens_match {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();

    match filter.sort {
        SortOrder::Newest => result.sort_by_key(|c| std::cmp::Reverse(c.created_at)),
        SortOrder::Oldest => result.sort_by_key(|c| c.created_at),
        SortOrder::Largest => result.sort_by_key(|c| std::cmp::Reverse(c.file_size_bytes)),
        SortOrder::Longest => result.sort_by(|a, b| {
            b.duration_secs
                .partial_cmp(&a.duration_secs)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
    }

    result
}

pub fn format_duration(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "00:00".to_string();
    }
    let total = secs.round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

pub fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return "0 KB".to_string();
    }
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.0} KB", (b / KB).max(1.0))
    }
}

/// Klip tarih ve saat bilgisini yerel saat diliminde okunaklı Türkçe biçimde döndürür
/// (örn. `21 Ara 2026 · 22:14`).
pub fn format_clip_datetime(created_at: DateTime<Utc>) -> String {
    let local = created_at.with_timezone(&Local);
    format_datetime_tr(&local)
}

/// Herhangi bir zaman dilimindeki `DateTime` değerini `GG Aaa YYYY · SS:DD` biçiminde döndürür.
pub fn format_datetime_tr<Tz: chrono::TimeZone>(dt: &DateTime<Tz>) -> String {
    let month_idx = (dt.month().saturating_sub(1) as usize).min(MONTHS_TR.len() - 1);
    let month = MONTHS_TR[month_idx];
    format!(
        "{:02} {} {} · {:02}:{:02}",
        dt.day(),
        month,
        dt.year(),
        dt.hour(),
        dt.minute()
    )
}

pub fn clip_display_title(clip: &ClipMetadata) -> String {
    clip.file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| clip.game.name.clone())
}

pub fn clip_game_display_name(clip: &ClipMetadata) -> &str {
    let trimmed = clip.game.name.trim();
    if trimmed.is_empty() {
        &clip.game.folder_name
    } else {
        trimmed
    }
}

/// Klip video dosyasını ve tüm ilişkili önbellek dosyalarını (thumbnail, metadata JSON,
/// waveform JSON, filmstrip klasörü) silerek yetim önbellek bırakmaz.
pub fn delete_clip_files(clip: &ClipMetadata, config: &AppConfig) -> io::Result<()> {
    if clip.file_path.exists() {
        fs::remove_file(&clip.file_path)?;
    }
    if let Some(thumb) = &clip.thumbnail_path {
        if thumb.exists() {
            let _ = fs::remove_file(thumb);
        }
    }
    delete_clip_caches(config, &clip.id);
    Ok(())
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

fn is_hidden_name(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|s| s.starts_with('.'))
}

/// `scan_library` ile birebir uyumlu şekilde `clips_dir/<ProgramAdı>/*.{mp4,mkv}` yapısının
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
        let dir_name = entry.file_name();
        if is_hidden_name(&dir_name) {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(sub) = fs::read_dir(&path) else {
            continue;
        };
        let dir_key = dir_name.to_string_lossy().into_owned();
        for file in sub.filter_map(Result::ok) {
            let file_name = file.file_name();
            if is_hidden_name(&file_name) {
                continue;
            }
            let fpath = file.path();
            let is_video = fpath.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
                ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mkv")
            });
            if !is_video {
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
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            records.push((
                dir_key.clone(),
                file_name.to_string_lossy().into_owned(),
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
    use chrono::{Duration, TimeZone, Utc};
    use rustrec_core::GameInfo;
    use rustrec_media::{filmstrip_cache_dir, metadata_dir_for, waveform_cache_dir};
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn sample_clip(
        id: &str,
        folder: &str,
        stem: &str,
        age_secs: i64,
        size: u64,
        dur: f64,
    ) -> ClipMetadata {
        ClipMetadata {
            id: id.to_string(),
            file_path: PathBuf::from(format!("/Videos/{folder}/{stem}.mp4")),
            thumbnail_path: None,
            game: GameInfo {
                name: folder.to_string(),
                folder_name: folder.to_string(),
                steam_app_id: None,
                window_class: None,
                window_title: None,
                pid: None,
            },
            created_at: Utc::now() - Duration::seconds(age_secs),
            duration_secs: dur,
            width: 1920,
            height: 1080,
            fps: 60.0,
            file_size_bytes: size,
            video_codec: "h264".to_string(),
            audio_streams: Vec::new(),
            favorite: false,
            description: String::new(),
            tags: Vec::new(),
        }
    }

    #[test]
    fn group_and_filter_clips_works() {
        let clips = vec![
            sample_clip("1", "CS2", "CS2-21-12-26-23:04", 10, 50_000_000, 60.0),
            sample_clip("2", "CS2", "CS2-21-12-26-23:04_2", 100, 20_000_000, 120.0),
            sample_clip("3", "ELDEN RING", "ELDEN RING-21-12-26-23:10", 5, 90_000_000, 30.0),
        ];

        assert_eq!(
            group_game_counts(&clips),
            vec![("CS2".to_string(), 2), ("ELDEN RING".to_string(), 1)]
        );

        let by_game = filter_and_sort_clips(
            &clips,
            &FilterState {
                selected_game: Some("CS2".to_string()),
                query: String::new(),
                sort: SortOrder::Longest,
                favorites_only: false,
            },
        );
        assert_eq!(by_game.len(), 2);
        assert_eq!(by_game[0].id, "2");
        assert_eq!(by_game[1].id, "1");

        let by_query = filter_and_sort_clips(
            &clips,
            &FilterState {
                selected_game: None,
                query: "elden".to_string(),
                sort: SortOrder::Newest,
                favorites_only: false,
            },
        );
        assert_eq!(by_query.len(), 1);
        assert_eq!(by_query[0].id, "3");

        let by_size = filter_and_sort_clips(
            &clips,
            &FilterState {
                selected_game: None,
                query: String::new(),
                sort: SortOrder::Largest,
                favorites_only: false,
            },
        );
        assert_eq!(by_size[0].id, "3");
        assert_eq!(by_size[2].id, "2");
    }

    #[test]
    fn game_search_matches_name_folder_window_title_and_multiword() {
        let mut cs2 = sample_clip("1", "CS2", "CS2-21-12-26", 10, 50_000_000, 60.0);
        cs2.game.name = "Counter-Strike 2".to_string();
        cs2.game.window_title = Some("Counter-Strike 2 - Mirage".to_string());

        let mut witcher = sample_clip("2", "Witcher3", "Witcher3-21-12-26", 20, 40_000_000, 45.0);
        witcher.game.name = "The Witcher 3: Wild Hunt".to_string();
        witcher.game.window_class = Some("witcher3.exe".to_string());

        let clips = vec![cs2, witcher];

        let res = filter_and_sort_clips(
            &clips,
            &FilterState {
                selected_game: None,
                query: "counter mirage".to_string(),
                sort: SortOrder::Newest,
                favorites_only: false,
            },
        );
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].id, "1");

        let res_witcher = filter_and_sort_clips(
            &clips,
            &FilterState {
                selected_game: Some("Witcher3".to_string()),
                query: "wild hunt".to_string(),
                sort: SortOrder::Newest,
                favorites_only: false,
            },
        );
        assert_eq!(res_witcher.len(), 1);
        assert_eq!(res_witcher[0].id, "2");

        let res_mismatch = filter_and_sort_clips(
            &clips,
            &FilterState {
                selected_game: Some("CS2".to_string()),
                query: "witcher".to_string(),
                sort: SortOrder::Newest,
                favorites_only: false,
            },
        );
        assert!(res_mismatch.is_empty());
    }

    #[test]
    fn format_datetime_tr_formats_turkish_date_and_time_of_day() {
        let dt_dec = Utc.with_ymd_and_hms(2026, 12, 21, 22, 14, 0).unwrap();
        assert_eq!(format_datetime_tr(&dt_dec), "21 Ara 2026 · 22:14");

        let dt_jan = Utc.with_ymd_and_hms(2026, 1, 5, 8, 7, 30).unwrap();
        assert_eq!(format_datetime_tr(&dt_jan), "05 Oca 2026 · 08:07");

        let dt_aug = Utc.with_ymd_and_hms(2026, 8, 19, 0, 5, 0).unwrap();
        assert_eq!(format_datetime_tr(&dt_aug), "19 Ağu 2026 · 00:05");

        let dt_feb = Utc.with_ymd_and_hms(2026, 2, 14, 15, 45, 0).unwrap();
        assert_eq!(format_datetime_tr(&dt_feb), "14 Şub 2026 · 15:45");
    }

    #[test]
    fn format_helpers_produce_clean_strings() {
        assert_eq!(format_duration(0.0), "00:00");
        assert_eq!(format_duration(102.4), "01:42");
        assert_eq!(format_duration(3661.0), "01:01:01");
        assert_eq!(format_size(0), "0 KB");
        assert_eq!(format_size(500), "1 KB");
        assert_eq!(format_size(50 * 1024 * 1024), "50.0 MB");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn delete_clip_files_removes_video_thumb_meta_waveform_and_filmstrip() {
        let temp = TempDir::new().unwrap();
        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = temp.path().join("Videos");
        cfg.general.thumbnail_cache_dir = temp.path().join("cache").join("thumbnails");

        let video = cfg.general.clips_dir.join("CS2").join("CS2-21-12-26.mp4");
        let thumb = cfg.general.thumbnail_cache_dir.join("deadbeef.jpg");
        let meta = metadata_dir_for(&cfg).join("deadbeef.json");
        let waveform = waveform_cache_dir(&cfg).join("deadbeef.json");
        let filmstrip_dir = filmstrip_cache_dir(&cfg).join("deadbeef");
        let filmstrip_frame = filmstrip_dir.join("f_01.jpg");

        fs::create_dir_all(video.parent().unwrap()).unwrap();
        fs::create_dir_all(thumb.parent().unwrap()).unwrap();
        fs::create_dir_all(meta.parent().unwrap()).unwrap();
        fs::create_dir_all(waveform.parent().unwrap()).unwrap();
        fs::create_dir_all(&filmstrip_dir).unwrap();
        fs::write(&video, b"v").unwrap();
        fs::write(&thumb, b"t").unwrap();
        fs::write(&meta, b"{}").unwrap();
        fs::write(&waveform, b"[0.1,0.5]").unwrap();
        fs::write(&filmstrip_frame, b"jpg").unwrap();

        let mut clip = sample_clip("deadbeef", "CS2", "CS2-21-12-26", 0, 1, 1.0);
        clip.file_path = video.clone();
        clip.thumbnail_path = Some(thumb.clone());

        delete_clip_files(&clip, &cfg).unwrap();
        assert!(!video.exists());
        assert!(!thumb.exists());
        assert!(!meta.exists());
        assert!(!waveform.exists());
        assert!(!filmstrip_dir.exists());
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

        // Gizli dizin ve gizli dosyalar yok sayılmalı
        fs::write(hidden_dir.join("ignored.mp4"), b"hidden").unwrap();
        fs::write(cs2_dir.join(".inprogress.mp4"), b"tmp").unwrap();
        assert_eq!(compute_clips_dir_fingerprint(&clips_dir), fp0);

        // Yeni klip ekleme
        let clip_a = cs2_dir.join("CS2-21-12-26-23:04.mp4");
        fs::write(&clip_a, b"video-data").unwrap();
        let fp1 = compute_clips_dir_fingerprint(&clips_dir);
        assert_eq!(fp1.count, 1);
        assert_ne!(fp1, fp0);

        // Yeniden adlandırma (aynı sayı, aynı mtime — yalnızca ad değişir)
        let clip_renamed = cs2_dir.join("CS2-clutch.mp4");
        fs::rename(&clip_a, &clip_renamed).unwrap();
        let fp2 = compute_clips_dir_fingerprint(&clips_dir);
        assert_eq!(fp2.count, 1);
        assert_ne!(fp2, fp1, "yeniden adlandırma parmak izini değiştirmeli");

        // Farklı alt klasöre taşıma (aynı dosya adı, farklı klasör)
        let clip_moved = val_dir.join("CS2-clutch.mp4");
        fs::rename(&clip_renamed, &clip_moved).unwrap();
        let fp3 = compute_clips_dir_fingerprint(&clips_dir);
        assert_eq!(fp3.count, 1);
        assert_ne!(fp3, fp2, "alt klasör değişikliği parmak izini değiştirmeli");

        // Silme
        fs::remove_file(&clip_moved).unwrap();
        let fp4 = compute_clips_dir_fingerprint(&clips_dir);
        assert_eq!(fp4.count, 0);
        assert_eq!(fp4, fp0);
    }

    #[test]
    fn favorites_tags_description_and_date_grouping() {
        let now_local = Local.with_ymd_and_hms(2026, 12, 22, 15, 0, 0).unwrap();
        let today = now_local.to_utc();
        let yesterday = (now_local - chrono::Duration::days(1)).to_utc();
        let this_week = (now_local - chrono::Duration::days(4)).to_utc();
        let this_month = (now_local - chrono::Duration::days(12)).to_utc();
        let older = (now_local - chrono::Duration::days(40)).to_utc();

        assert_eq!(date_bucket_for(today, now_local), DateBucket::Today);
        assert_eq!(date_bucket_for(yesterday, now_local), DateBucket::Yesterday);
        assert_eq!(date_bucket_for(this_week, now_local), DateBucket::ThisWeek);
        assert_eq!(
            date_bucket_for(this_month, now_local),
            DateBucket::ThisMonth
        );
        assert_eq!(date_bucket_for(older, now_local), DateBucket::Older);

        let mut fav = sample_clip("a", "CS2", "a", 0, 100, 10.0);
        fav.created_at = today;
        fav.favorite = true;
        fav.description = "triple deagle".to_string();
        fav.tags = vec!["clutch".to_string(), "mirage".to_string()];

        let mut old = sample_clip("b", "CS2", "b", 0, 250, 20.0);
        old.created_at = older;

        let clips = vec![fav, old];
        assert_eq!(total_library_size_bytes(&clips), 350);

        let favs = filter_and_sort_clips(
            &clips,
            &FilterState {
                favorites_only: true,
                query: "clutch deagle".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(favs.len(), 1);
        assert_eq!(favs[0].id, "a");

        let groups = group_clips_by_date(&clips, now_local);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, DateBucket::Today);
        assert_eq!(groups[1].0, DateBucket::Older);
    }
}
