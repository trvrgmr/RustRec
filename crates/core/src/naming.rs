use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};

const FALLBACK_NAME: &str = "Desktop";
const FORBIDDEN_CHARS: &[char] = &['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

/// Klasör ve dosya adlarında güvenli olacak şekilde program adını temizler.
/// Boş kalırsa `"Desktop"` döner.
pub fn sanitize_name(raw: &str) -> String {
    let filtered: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || FORBIDDEN_CHARS.contains(&c) {
                ' '
            } else {
                c
            }
        })
        .collect();

    let collapsed = filtered.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_start_matches('.').trim();

    if trimmed.is_empty() {
        FALLBACK_NAME.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Klip dosya adı gövdesini üretir: `<ProgramAdı>-GG<sep>AA<sep>YY-SS:DD`.
///
/// Linux dosya sistemlerinde `/` karakteri klasör ayırıcısı olduğundan
/// dosya adında varsayılan olarak `-` kullanılır (ör. `CS2-21-12-26-23:04`).
pub fn format_clip_stem(program_name: &str, timestamp: DateTime<Local>, date_sep: &str) -> String {
    let sanitized = sanitize_name(program_name);
    let date_part = format!(
        "{}{}{}{}{}",
        timestamp.format("%d"),
        date_sep,
        timestamp.format("%m"),
        date_sep,
        timestamp.format("%y")
    );
    let time_part = timestamp.format("%H:%M");
    format!("{sanitized}-{date_part}-{time_part}")
}

/// Kliplerin kaydedileceği program klasörü: `<clips_dir>/<ProgramAdı>`.
pub fn clip_directory(clips_dir: &Path, program_name: &str) -> PathBuf {
    clips_dir.join(sanitize_name(program_name))
}

/// Çakışma korumalı klip dosya yolu üretir.
/// Aynı dakika içinde aynı program için birden fazla klip varsa `_2`, `_3`, ... son eki ekler.
pub fn resolve_unique_clip_path(
    clips_dir: &Path,
    program_name: &str,
    timestamp: DateTime<Local>,
    date_sep: &str,
    extension: &str,
) -> PathBuf {
    let dir = clip_directory(clips_dir, program_name);
    let stem = format_clip_stem(program_name, timestamp, date_sep);
    let ext = extension.trim_start_matches('.');

    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }

    let mut counter: u32 = 2;
    loop {
        let candidate = dir.join(format!("{stem}_{counter}.{ext}"));
        if !candidate.exists() {
            return candidate;
        }
        counter += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::fs;
    use tempfile::TempDir;

    fn sample_time() -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, 21, 21, 30, 0)
            .single()
            .expect("geçerli tarih")
    }

    #[test]
    fn sanitize_name_removes_forbidden_and_collapses_whitespace() {
        assert_eq!(sanitize_name("  CS:2 / Test*?\"<>|\\  "), "CS 2 Test");
        assert_eq!(sanitize_name("..hidden\t\napp"), "hidden app");
        assert_eq!(sanitize_name("Counter-Strike 2"), "Counter-Strike 2");
        assert_eq!(sanitize_name("   ///...  "), "Desktop");
        assert_eq!(sanitize_name(""), "Desktop");
    }

    #[test]
    fn format_clip_stem_uses_day_month_short_year_and_time() {
        let ts = sample_time();
        assert_eq!(format_clip_stem("CS2", ts, "-"), "CS2-21-12-26-21:30");
        assert_eq!(format_clip_stem("CS2", ts, "."), "CS2-21.12.26-21:30");
        assert_eq!(
            format_clip_stem("Hollow: Knight", ts, "-"),
            "Hollow Knight-21-12-26-21:30"
        );
    }

    #[test]
    fn clip_directory_places_directly_under_clips_dir() {
        let base = Path::new("/home/yunus/Videos");
        assert_eq!(
            clip_directory(base, "CS2"),
            PathBuf::from("/home/yunus/Videos/CS2")
        );
    }

    #[test]
    fn resolve_unique_clip_path_appends_suffix_on_collision() {
        let temp = TempDir::new().unwrap();
        let ts = sample_time();

        let p1 = resolve_unique_clip_path(temp.path(), "CS2", ts, "-", "mp4");
        assert_eq!(p1, temp.path().join("CS2").join("CS2-21-12-26-21:30.mp4"));

        fs::create_dir_all(p1.parent().unwrap()).unwrap();
        fs::write(&p1, b"clip1").unwrap();

        let p2 = resolve_unique_clip_path(temp.path(), "CS2", ts, "-", ".mp4");
        assert_eq!(p2, temp.path().join("CS2").join("CS2-21-12-26-21:30_2.mp4"));

        fs::write(&p2, b"clip2").unwrap();

        let p3 = resolve_unique_clip_path(temp.path(), "CS2", ts, "-", "mp4");
        assert_eq!(p3, temp.path().join("CS2").join("CS2-21-12-26-21:30_3.mp4"));

        let next_min = Local
            .with_ymd_and_hms(2026, 12, 21, 21, 31, 0)
            .single()
            .expect("geçerli tarih");
        let p4 = resolve_unique_clip_path(temp.path(), "CS2", next_min, "-", "mp4");
        assert_eq!(p4, temp.path().join("CS2").join("CS2-21-12-26-21:31.mp4"));
    }
}
