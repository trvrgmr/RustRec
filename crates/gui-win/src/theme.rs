use std::collections::BTreeMap;
use std::f32::consts::TAU;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use eframe::egui::{
    self, epaint::Shadow, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId,
    Margin, Painter, Pos2, Rect, Stroke, Style, TextStyle, Vec2, Visuals,
};
use rustrec_core::ClipMetadata;

pub const BG_STAGE: Color32 = Color32::from_rgb(0x0b, 0x0e, 0x14);
pub const BG_DECK: Color32 = Color32::from_rgb(0x12, 0x16, 0x20);
pub const BG_PANEL: Color32 = Color32::from_rgb(0x15, 0x1a, 0x26);
pub const BG_CARD: Color32 = Color32::from_rgb(0x1b, 0x22, 0x30);
pub const BG_CARD_HOVER: Color32 = Color32::from_rgb(0x24, 0x2d, 0x40);
pub const BG_INPUT: Color32 = Color32::from_rgb(0x0f, 0x13, 0x1c);
pub const BG_DISABLED: Color32 = Color32::from_rgb(0x20, 0x27, 0x36);

pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(0x27, 0x30, 0x43);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(0x35, 0x41, 0x5a);

pub const ACCENT_TEAL: Color32 = Color32::from_rgb(0x2d, 0xd4, 0xbf);
pub const ACCENT_DISCORD: Color32 = Color32::from_rgb(0x58, 0x65, 0xf2);
pub const ACCENT_RED: Color32 = Color32::from_rgb(0xef, 0x44, 0x44);
pub const ACCENT_STAR: Color32 = Color32::from_rgb(0xf5, 0xb9, 0x42);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xf1, 0xf5, 0xf9);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x94, 0xa3, 0xb8);
pub const TEXT_ON_ACCENT: Color32 = Color32::from_rgb(0x07, 0x12, 0x14);

const MONTHS_TR: [&str; 12] = [
    "Oca", "Şub", "Mar", "Nis", "May", "Haz", "Tem", "Ağu", "Eyl", "Eki", "Kas", "Ara",
];

fn install_system_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut changed = false;

    for candidate in [
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ] {
        let p = Path::new(candidate);
        if let Ok(bytes) = fs::read(p) {
            fonts
                .font_data
                .insert("win_sans".to_owned(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "win_sans".to_owned());
            changed = true;
            break;
        }
    }

    for candidate in [
        r"C:\Windows\Fonts\consola.ttf",
        r"C:\Windows\Fonts\cour.ttf",
    ] {
        let p = Path::new(candidate);
        if let Ok(bytes) = fs::read(p) {
            fonts
                .font_data
                .insert("win_mono".to_owned(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .insert(0, "win_mono".to_owned());
            changed = true;
            break;
        }
    }

    if changed {
        ctx.set_fonts(fonts);
    }
}

pub fn apply_dark_theme(ctx: &egui::Context) {
    install_system_fonts(ctx);

    let mut visuals = Visuals::dark();
    visuals.dark_mode = true;
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.hyperlink_color = ACCENT_TEAL;
    visuals.warn_fg_color = ACCENT_STAR;
    visuals.error_fg_color = ACCENT_RED;

    visuals.window_fill = BG_PANEL;
    visuals.panel_fill = BG_STAGE;
    visuals.extreme_bg_color = BG_INPUT;
    visuals.faint_bg_color = BG_CARD;
    visuals.code_bg_color = BG_INPUT;
    visuals.window_stroke = Stroke::new(1.0_f32, BORDER_STRONG);
    visuals.window_corner_radius = CornerRadius::same(12);
    visuals.menu_corner_radius = CornerRadius::same(10);
    visuals.window_shadow = Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(130),
    };
    visuals.popup_shadow = Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: Color32::from_black_alpha(120),
    };

    visuals.widgets.noninteractive.bg_fill = BG_DECK;
    visuals.widgets.noninteractive.weak_bg_fill = BG_DECK;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = BG_CARD;
    visuals.widgets.inactive.weak_bg_fill = BG_CARD;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

    visuals.widgets.hovered.bg_fill = BG_CARD_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BG_CARD_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BORDER_STRONG);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

    visuals.widgets.active.bg_fill = Color32::from_rgb(0x2b, 0x36, 0x4d);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(0x2b, 0x36, 0x4d);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_TEAL);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);

    visuals.widgets.open.bg_fill = BG_CARD_HOVER;
    visuals.widgets.open.weak_bg_fill = BG_CARD_HOVER;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACCENT_TEAL);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.open.corner_radius = CornerRadius::same(8);

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(0x2d, 0xd4, 0xbf, 0x38);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_TEAL);

    let mut style = Style {
        visuals,
        ..Default::default()
    };
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.interact_size.y = 30.0;
    style.spacing.window_margin = Margin::same(16);
    style.spacing.menu_margin = Margin::same(8);
    style.spacing.slider_width = 120.0;
    style.spacing.scroll = egui::style::ScrollStyle::floating();

    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(18.0, FontFamily::Proportional),
    );
    style
        .text_styles
        .insert(TextStyle::Body, FontId::new(13.5, FontFamily::Proportional));
    style.text_styles.insert(
        TextStyle::Button,
        FontId::new(13.0, FontFamily::Proportional),
    );
    style
        .text_styles
        .insert(TextStyle::Small, FontId::new(11.5, FontFamily::Proportional));
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(12.5, FontFamily::Monospace),
    );

    // Windows / Wine açık tema gönderse bile koyu stil zorlanır (siyah üstüne siyah yazı önlenir).
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_style_of(egui::Theme::Dark, style.clone());
    ctx.set_style_of(egui::Theme::Light, style);
}

pub fn section_card_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(12))
}

pub fn draw_check_icon(painter: &Painter, center: Pos2, size: f32, color: Color32) {
    let s = size * 0.5;
    let p1 = Pos2::new(center.x - s * 0.75, center.y + s * 0.05);
    let p2 = Pos2::new(center.x - s * 0.15, center.y + s * 0.62);
    let p3 = Pos2::new(center.x + s * 0.80, center.y - s * 0.55);
    let stroke = Stroke::new((size * 0.18).max(1.8), color);
    painter.line_segment([p1, p2], stroke);
    painter.line_segment([p2, p3], stroke);
}

pub fn draw_star_icon(painter: &Painter, center: Pos2, radius: f32, filled: bool, color: Color32) {
    let inner = radius * 0.44;
    let mut pts = Vec::with_capacity(10);
    for i in 0..10 {
        let angle = -TAU * 0.25 + (i as f32) * (TAU / 10.0);
        let r = if i % 2 == 0 { radius } else { inner };
        pts.push(Pos2::new(
            center.x + angle.cos() * r,
            center.y + angle.sin() * r,
        ));
    }
    if filled {
        painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
    } else {
        painter.add(egui::Shape::closed_line(pts, Stroke::new(1.4_f32, color)));
    }
}

pub fn draw_play_icon(painter: &Painter, center: Pos2, radius: f32, color: Color32) {
    let pts = vec![
        Pos2::new(center.x - radius * 0.42, center.y - radius * 0.68),
        Pos2::new(center.x + radius * 0.78, center.y),
        Pos2::new(center.x - radius * 0.42, center.y + radius * 0.68),
    ];
    painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}

pub fn draw_pill_badge(
    painter: &Painter,
    rect: Rect,
    bg: Color32,
    border: Option<Stroke>,
    radius: u8,
) {
    painter.rect_filled(rect, CornerRadius::same(radius), bg);
    if let Some(stroke) = border {
        painter.rect_stroke(
            rect,
            CornerRadius::same(radius),
            stroke,
            egui::StrokeKind::Inside,
        );
    }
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
