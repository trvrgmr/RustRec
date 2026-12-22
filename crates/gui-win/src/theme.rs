use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use eframe::egui::{self, Color32, CornerRadius, Stroke, Visuals};
use rustrec_core::ClipMetadata;

pub const BG_STAGE: Color32 = Color32::from_rgb(0x0d, 0x0f, 0x12);
pub const BG_DECK: Color32 = Color32::from_rgb(0x16, 0x19, 0x1f);
pub const BG_PANEL: Color32 = Color32::from_rgb(0x18, 0x1b, 0x21);
pub const BG_CARD: Color32 = Color32::from_rgb(0x1c, 0x20, 0x28);
pub const BG_CARD_HOVER: Color32 = Color32::from_rgb(0x25, 0x2a, 0x35);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(0x26, 0x2b, 0x36);
pub const ACCENT_TEAL: Color32 = Color32::from_rgb(0x2d, 0xd4, 0xbf);
pub const ACCENT_DISCORD: Color32 = Color32::from_rgb(0x58, 0x65, 0xf2);
pub const ACCENT_RED: Color32 = Color32::from_rgb(0xe0, 0x4f, 0x4f);
pub const ACCENT_STAR: Color32 = Color32::from_rgb(0xf5, 0xb9, 0x42);
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xee, 0xf2, 0xf6);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x8b, 0x94, 0x9e);

const MONTHS_TR: [&str; 12] = [
    "Oca", "Şub", "Mar", "Nis", "May", "Haz", "Tem", "Ağu", "Eyl", "Eki", "Kas", "Ara",
];

pub fn apply_dark_theme(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();
    visuals.window_fill = BG_PANEL;
    visuals.panel_fill = BG_STAGE;
    visuals.extreme_bg_color = BG_STAGE;
    visuals.faint_bg_color = BG_CARD;
    visuals.widgets.noninteractive.bg_fill = BG_DECK;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_fill = BG_CARD;
    visuals.widgets.inactive.weak_bg_fill = BG_CARD;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
    visuals.widgets.hovered.bg_fill = BG_CARD_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BG_CARD_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_TEAL);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
    visuals.widgets.active.bg_fill = ACCENT_TEAL;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, BG_STAGE);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(0x2d, 0xd4, 0xbf, 0x40);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_TEAL);
    visuals.window_corner_radius = CornerRadius::same(8);
    ctx.set_visuals(visuals);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortOrder {
    #[default]
    Newest,
    Oldest,
    Largest,
    Longest,
}

impl SortOrder {
    pub fn label(self) -> &'static str {
        match self {
            Self::Newest => "En Yeni",
            Self::Oldest => "En Eski",
            Self::Largest => "En Büyük",
            Self::Longest => "En Uzun",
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

pub fn group_game_counts(clips: &[ClipMetadata]) -> Vec<(String, usize)> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for clip in clips {
        *counts.entry(clip.game.folder_name.clone()).or_insert(0) += 1;
    }
    counts.into_iter().collect()
}

pub fn filter_and_sort_clips(clips: &[ClipMetadata], filter: &FilterState) -> Vec<ClipMetadata> {
    let norm = filter.query.trim().to_lowercase();
    let tokens: Vec<&str> = norm.split_whitespace().collect();

    let mut out: Vec<ClipMetadata> = clips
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
                let hay = format!(
                    "{} {} {} {} {} {} {}",
                    clip.file_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(""),
                    clip.game.name,
                    clip.game.folder_name,
                    clip.description,
                    clip.tags.join(" "),
                    clip.game.window_title.as_deref().unwrap_or(""),
                    clip.game.window_class.as_deref().unwrap_or(""),
                )
                .to_lowercase();
                if !tokens.iter().all(|t| hay.contains(t)) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();

    match filter.sort {
        SortOrder::Newest => out.sort_by_key(|c| std::cmp::Reverse(c.created_at)),
        SortOrder::Oldest => out.sort_by_key(|c| c.created_at),
        SortOrder::Largest => out.sort_by_key(|c| std::cmp::Reverse(c.file_size_bytes)),
        SortOrder::Longest => out.sort_by(|a, b| {
            b.duration_secs
                .partial_cmp(&a.duration_secs)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
    }
    out
}

pub fn total_library_size_bytes(clips: &[ClipMetadata]) -> u64 {
    clips.iter().map(|c| c.file_size_bytes).sum()
}

pub fn format_duration(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if bytes == 0 {
        "0 KB".to_string()
    } else if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.0} KB", (b / KB).max(1.0))
    }
}

pub fn format_clip_datetime(created_at: DateTime<Utc>) -> String {
    let local = created_at.with_timezone(&Local);
    let m_idx = (local.month0() as usize).min(11);
    format!(
        "{:02} {} {} · {:02}:{:02}",
        local.day(),
        MONTHS_TR[m_idx],
        local.year(),
        local.hour(),
        local.minute()
    )
}

pub fn clip_display_title(clip: &ClipMetadata) -> String {
    clip.file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| clip.game.name.clone())
}
