use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use eframe::egui::{self, Color32, CornerRadius, Margin, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use rustrec_core::{AppConfig, ClipMetadata};
use rustrec_media::{
    extract_filmstrip_sprite, filmstrip_cache_dir, SpriteSheetInfo, DEFAULT_HOVER_FRAMES,
};

use crate::theme::{
    clip_display_title, draw_check_icon, draw_pill_badge, draw_play_icon, draw_star_icon,
    format_clip_datetime, format_duration, format_size, group_clips_by_date, section_card_frame,
    SortOrder, ACCENT_PRIMARY, ACCENT_STAR, ACCENT_TEAL, BG_CARD, BG_CARD_HOVER, BG_INPUT,
    BORDER_STRONG, BORDER_SUBTLE, TEXT_MUTED, TEXT_ON_ACCENT, TEXT_ON_PRIMARY, TEXT_PRIMARY,
};

const MAX_HOVER_CLIPS: usize = 12;
const MAX_THUMB_TEXTURES: usize = 64;
static HOVER_FFMPEG_BUSY: AtomicBool = AtomicBool::new(false);

struct HoverGateGuard;
impl Drop for HoverGateGuard {
    fn drop(&mut self) {
        HOVER_FFMPEG_BUSY.store(false, Ordering::Release);
    }
}

struct HoverSprite {
    texture: egui::TextureHandle,
    frame_count: usize,
}

pub enum GalleryEvent {
    OpenClip(ClipMetadata),
    ToggleFavorite(ClipMetadata),
    ToggleSelect(String),
    DeleteClips(Vec<ClipMetadata>),
    StartReplay,
}

pub struct GalleryCache {
    thumbs: HashMap<String, (PathBuf, egui::TextureHandle)>,
    thumb_order: VecDeque<String>,
    hover_sprites: HashMap<String, HoverSprite>,
    hover_order: VecDeque<String>,
    in_flight: HashSet<String>,
    hover_rx: Vec<(String, mpsc::Receiver<Option<SpriteSheetInfo>>)>,
    hovered_clip: Option<(String, Instant)>,
    last_row_for_thumb_h: Option<(f32, f32)>,
}

impl Default for GalleryCache {
    fn default() -> Self {
        Self {
            thumbs: HashMap::new(),
            thumb_order: VecDeque::new(),
            hover_sprites: HashMap::new(),
            hover_order: VecDeque::new(),
            in_flight: HashSet::new(),
            hover_rx: Vec::new(),
            hovered_clip: None,
            last_row_for_thumb_h: None,
        }
    }
}

impl GalleryCache {
    pub fn retain_clips(&mut self, active_ids: &HashSet<String>) {
        self.thumbs.retain(|k, _| active_ids.contains(k));
        self.thumb_order.retain(|k| active_ids.contains(k));
        self.hover_sprites.retain(|k, _| active_ids.contains(k));
        self.hover_order.retain(|k| active_ids.contains(k));
    }

    pub fn evict_clip(&mut self, id: &str) {
        self.thumbs.remove(id);
        self.thumb_order.retain(|k| k != id);
        self.hover_sprites.remove(id);
        self.hover_order.retain(|k| k != id);
    }

    fn touch_lru(order: &mut VecDeque<String>, id: &str) {
        if order.back().map(String::as_str) == Some(id) {
            return;
        }
        order.retain(|k| k != id);
        order.push_back(id.to_owned());
    }

    fn poll_hover_results(&mut self, ctx: &egui::Context) {
        let mut remaining = Vec::new();
        for (id, rx) in self.hover_rx.drain(..) {
            match rx.try_recv() {
                Ok(Some(info)) => {
                    self.in_flight.remove(&id);
                    if info.frame_count > 0 {
                        if let Ok(img) = image::open(&info.path) {
                            let rgba = img.to_rgba8();
                            let size = [rgba.width() as usize, rgba.height() as usize];
                            let ci = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                            let texture = ctx.load_texture(
                                format!("hover_sprite_{id}"),
                                ci,
                                egui::TextureOptions::LINEAR,
                            );
                            while self.hover_order.len() >= MAX_HOVER_CLIPS {
                                if let Some(old) = self.hover_order.pop_front() {
                                    self.hover_sprites.remove(&old);
                                }
                            }
                            self.hover_order.push_back(id.clone());
                            self.hover_sprites.insert(
                                id,
                                HoverSprite {
                                    texture,
                                    frame_count: info.frame_count,
                                },
                            );
                        }
                    }
                }
                Ok(None) => {
                    self.in_flight.remove(&id);
                }
                Err(mpsc::TryRecvError::Empty) => {
                    remaining.push((id, rx));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.in_flight.remove(&id);
                }
            }
        }
        self.hover_rx = remaining;
    }

    fn thumb_for(&mut self, ctx: &egui::Context, clip: &ClipMetadata) -> Option<&egui::TextureHandle> {
        let Some(thumb_path) = clip.thumbnail_path.as_deref() else {
            return None;
        };
        let cache_hit = self
            .thumbs
            .get(&clip.id)
            .is_some_and(|(cached_path, _)| cached_path == thumb_path);
        if cache_hit {
            Self::touch_lru(&mut self.thumb_order, &clip.id);
        } else {
            let img = image::open(thumb_path).ok()?;
            let rgba = img.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            let ci = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
            let tex = ctx.load_texture(
                format!("thumb_{}", clip.id),
                ci,
                egui::TextureOptions::LINEAR,
            );
            while self.thumb_order.len() >= MAX_THUMB_TEXTURES {
                if let Some(old) = self.thumb_order.pop_front() {
                    self.thumbs.remove(&old);
                }
            }
            self.thumb_order.retain(|k| k != &clip.id);
            self.thumb_order.push_back(clip.id.clone());
            self.thumbs
                .insert(clip.id.clone(), (thumb_path.to_path_buf(), tex));
        }
        self.thumbs.get(&clip.id).map(|(_, tex)| tex)
    }

    fn maybe_start_hover_extract(
        &mut self,
        ctx: &egui::Context,
        clip: &ClipMetadata,
        config: &AppConfig,
    ) {
        if self.hover_sprites.contains_key(&clip.id) {
            Self::touch_lru(&mut self.hover_order, &clip.id);
            return;
        }
        if self.in_flight.contains(&clip.id) {
            return;
        }
        let now = Instant::now();
        match &self.hovered_clip {
            Some((id, since)) if id == &clip.id => {
                if now.duration_since(*since) < Duration::from_millis(220) {
                    ctx.request_repaint_after(Duration::from_millis(60));
                    return;
                }
            }
            _ => {
                self.hovered_clip = Some((clip.id.clone(), now));
                ctx.request_repaint_after(Duration::from_millis(220));
                return;
            }
        }
        if HOVER_FFMPEG_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        }
        self.in_flight.insert(clip.id.clone());
        let (tx, rx) = mpsc::channel();
        let path = clip.file_path.clone();
        let id = clip.id.clone();
        let dur = clip.duration_secs;
        let cache_dir = filmstrip_cache_dir(config);
        let repaint_ctx = ctx.clone();
        thread::spawn(move || {
            let _guard = HoverGateGuard;
            let sprite =
                extract_filmstrip_sprite(&path, &cache_dir, &id, dur, DEFAULT_HOVER_FRAMES).ok();
            let _ = tx.send(sprite);
            repaint_ctx.request_repaint();
        });
        self.hover_rx.push((clip.id.clone(), rx));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn show_gallery(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    visible: &[ClipMetadata],
    config: &AppConfig,
    sort: SortOrder,
    is_recording: bool,
    selection_mode: bool,
    selected_ids: &HashSet<String>,
    focused_index: &mut Option<usize>,
    cache: &mut GalleryCache,
) -> Option<GalleryEvent> {
    cache.poll_hover_results(ctx);

    let mut event: Option<GalleryEvent> = None;

    if visible.is_empty() {
        ui.centered_and_justified(|ui| {
            let card = section_card_frame()
                .inner_margin(Margin::symmetric(36, 28))
                .corner_radius(CornerRadius::same(14));
            card.show(ui, |ui| {
                ui.set_max_width(420.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("Henüz klip yok")
                            .size(20.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(
                            "Kaydı başlatıp kısayol tuşuna bastığında kliplerin oyun adına göre burada düzenli şekilde listelenir.",
                        )
                        .size(13.0)
                        .color(TEXT_MUTED),
                    );
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        let key_frame = egui::Frame::NONE
                            .fill(BG_INPUT)
                            .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(8, 3));
                        key_frame.show(ui, |ui| {
                            ui.label(
                                RichText::new(&config.hotkeys.save_clip)
                                    .monospace()
                                    .size(12.0)
                                    .color(ACCENT_TEAL),
                            );
                        });
                        ui.label(RichText::new("Klip kaydet").size(12.0).color(TEXT_MUTED));
                        ui.add_space(12.0);
                        key_frame.show(ui, |ui| {
                            ui.label(
                                RichText::new(&config.hotkeys.toggle_replay)
                                    .monospace()
                                    .size(12.0)
                                    .color(ACCENT_TEAL),
                            );
                        });
                        ui.label(
                            RichText::new("Başlat / Durdur")
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                    });
                    if !is_recording {
                        ui.add_space(18.0);
                        let cta = egui::Button::new(
                            RichText::new("Kaydı Başlat")
                                .strong()
                                .size(14.0)
                                .color(TEXT_ON_PRIMARY),
                        )
                        .fill(ACCENT_PRIMARY)
                        .min_size(Vec2::new(180.0, 38.0));
                        if ui.add(cta).clicked() {
                            event = Some(GalleryEvent::StartReplay);
                        }
                    }
                });
            });
        });
        return event;
    }

    // Klavye navigasyonu
    if let Some(idx) = *focused_index {
        if idx >= visible.len() {
            *focused_index = Some(visible.len() - 1);
        }
    }
    if !ctx.wants_keyboard_input() {
        let len = visible.len();
        ctx.input(|i| {
            if i.key_pressed(egui::Key::ArrowLeft) {
                let next = match *focused_index {
                    None => 0,
                    Some(c) => c.saturating_sub(1),
                };
                *focused_index = Some(next);
            } else if i.key_pressed(egui::Key::ArrowRight) {
                let next = match *focused_index {
                    None => 0,
                    Some(c) => (c + 1).min(len - 1),
                };
                *focused_index = Some(next);
            } else if i.key_pressed(egui::Key::ArrowUp) {
                let next = match *focused_index {
                    None => 0,
                    Some(c) => c.saturating_sub(4),
                };
                *focused_index = Some(next);
            } else if i.key_pressed(egui::Key::ArrowDown) {
                let next = match *focused_index {
                    None => 0,
                    Some(c) => (c + 4).min(len - 1),
                };
                *focused_index = Some(next);
            } else if i.key_pressed(egui::Key::Enter) {
                if let Some(idx) = *focused_index {
                    if let Some(clip) = visible.get(idx) {
                        event = Some(GalleryEvent::OpenClip(clip.clone()));
                    }
                }
            } else if i.key_pressed(egui::Key::Delete) {
                let targets: Vec<ClipMetadata> = if !selected_ids.is_empty() {
                    visible
                        .iter()
                        .filter(|c| selected_ids.contains(&c.id))
                        .cloned()
                        .collect()
                } else if let Some(idx) = *focused_index {
                    visible.get(idx).cloned().into_iter().collect()
                } else {
                    Vec::new()
                };
                if !targets.is_empty() {
                    event = Some(GalleryEvent::DeleteClips(targets));
                }
            }
        });
    }

    let groups: Vec<(Option<&'static str>, Vec<(usize, &ClipMetadata)>)> =
        if matches!(sort, SortOrder::Newest | SortOrder::Oldest) {
            let now = Local::now();
            let grouped = group_clips_by_date(visible, now);
            let mut global_idx = 0usize;
            grouped
                .into_iter()
                .map(|(bucket, items)| {
                    let slice = &visible[global_idx..global_idx + items.len()];
                    let indexed: Vec<(usize, &ClipMetadata)> = slice
                        .iter()
                        .enumerate()
                        .map(|(offset, c)| (global_idx + offset, c))
                        .collect();
                    global_idx += items.len();
                    (Some(bucket.label()), indexed)
                })
                .collect()
        } else {
            vec![(None, visible.iter().enumerate().collect())]
        };

    let spacing = 14.0;
    let cols = 4usize;
    let card_w = ((ui.available_width() - spacing * (cols as f32 - 1.0)) / cols as f32)
        .floor()
        .max(180.0);
    let thumb_h = (card_w * 9.0 / 16.0).round();
    let est_row_h = cache
        .last_row_for_thumb_h
        .filter(|(cached_th, _)| (cached_th - thumb_h).abs() < 1.0)
        .map(|(_, row_h)| row_h)
        .unwrap_or(thumb_h + 56.0);

    egui::ScrollArea::vertical().show(ui, |ui| {
        let clip_rect = ui.clip_rect();
        let cull_margin = est_row_h * 1.5;
        let visible_min_y = clip_rect.top() - cull_margin;
        let visible_max_y = clip_rect.bottom() + cull_margin;

        for (header, items) in groups {
            if let Some(title) = header {
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(title)
                            .size(14.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new(format!("({})", items.len()))
                            .size(12.0)
                            .color(TEXT_MUTED),
                    );
                });
                ui.add_space(6.0);
            }

            for chunk in items.chunks(cols) {
                let row_top = ui.cursor().top();
                if (row_top + est_row_h) < visible_min_y || row_top > visible_max_y {
                    ui.allocate_space(Vec2::new(ui.available_width(), est_row_h));
                    ui.add_space(spacing);
                    continue;
                }

                let row_resp = ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    for &(idx, clip) in chunk {
                        let is_selected = selected_ids.contains(&clip.id);
                        let is_focused = *focused_index == Some(idx);

                        let hover_id = ui.id().with(("card_hover", &clip.id));
                        let was_hovered = ui
                            .ctx()
                            .memory(|m| m.data.get_temp::<bool>(hover_id).unwrap_or(false));

                        let border = if is_selected {
                            Stroke::new(1.5_f32, ACCENT_TEAL)
                        } else if is_focused {
                            Stroke::new(2.0_f32, Color32::from_rgba_unmultiplied(241, 245, 249, 180))
                        } else if was_hovered {
                            Stroke::new(1.0_f32, BORDER_STRONG)
                        } else {
                            Stroke::new(1.0_f32, BORDER_SUBTLE)
                        };

                        let fill = if is_selected {
                            Color32::from_rgb(0x16, 0x2a, 0x30)
                        } else if was_hovered {
                            BG_CARD_HOVER
                        } else {
                            BG_CARD
                        };

                        let frame = egui::Frame::NONE
                            .fill(fill)
                            .stroke(border)
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(Margin::same(0));

                        let card_resp = frame.show(ui, |ui| {
                            ui.vertical(|ui| {
                                ui.set_width(card_w);
                                ui.spacing_mut().item_spacing.y = 0.0;

                            let (thumb_rect, thumb_resp) = ui.allocate_exact_size(
                                Vec2::new(card_w, thumb_h),
                                Sense::click(),
                            );
                            let painter = ui.painter_at(thumb_rect);
                            painter.rect_filled(
                                thumb_rect,
                                CornerRadius {
                                    nw: 10,
                                    ne: 10,
                                    sw: 0,
                                    se: 0,
                                },
                                Color32::from_rgb(0x0d, 0x11, 0x18),
                            );

                            let hovered = thumb_resp.hovered() || ui.rect_contains_pointer(thumb_rect);
                            if hovered {
                                cache.maybe_start_hover_extract(ctx, clip, config);
                            }

                            let full_uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
                            let mut scrub_frac = None;
                            let drawn: Option<(&egui::TextureHandle, Rect)> = if hovered {
                                if let (Some(pos), Some(sprite)) =
                                    (thumb_resp.hover_pos(), cache.hover_sprites.get(&clip.id))
                                {
                                    let ratio = ((pos.x - thumb_rect.left()) / thumb_rect.width())
                                        .clamp(0.0, 0.999);
                                    scrub_frac = Some(ratio);
                                    let count = sprite.frame_count.max(1);
                                    let fi = ((ratio * count as f32) as usize).min(count - 1);
                                    let u0 = fi as f32 / count as f32;
                                    let u1 = (fi + 1) as f32 / count as f32;
                                    Some((
                                        &sprite.texture,
                                        Rect::from_min_max(Pos2::new(u0, 0.0), Pos2::new(u1, 1.0)),
                                    ))
                                } else {
                                    cache.thumb_for(ctx, clip).map(|t| (t, full_uv))
                                }
                            } else {
                                cache.thumb_for(ctx, clip).map(|t| (t, full_uv))
                            };

                            if let Some((tex, uv)) = drawn {
                                painter.image(tex.id(), thumb_rect, uv, Color32::WHITE);
                            }

                            // Hover oynatma simgesi (vektör)
                            if hovered && !selection_mode {
                                painter.circle_filled(
                                    thumb_rect.center(),
                                    20.0,
                                    Color32::from_rgba_unmultiplied(11, 14, 20, 175),
                                );
                                painter.circle_stroke(
                                    thumb_rect.center(),
                                    20.0,
                                    Stroke::new(1.2_f32, Color32::from_rgba_unmultiplied(241, 245, 249, 150)),
                                );
                                draw_play_icon(&painter, thumb_rect.center(), 10.0, TEXT_PRIMARY);
                            }

                            // Hover scrub ilerleme çubuğu
                            if let Some(frac) = scrub_frac {
                                let bar_h = 3.0;
                                let bar_bg = Rect::from_min_max(
                                    Pos2::new(thumb_rect.left(), thumb_rect.bottom() - bar_h),
                                    thumb_rect.right_bottom(),
                                );
                                painter.rect_filled(
                                    bar_bg,
                                    CornerRadius::ZERO,
                                    Color32::from_rgba_unmultiplied(0, 0, 0, 160),
                                );
                                let bar_fg = Rect::from_min_max(
                                    bar_bg.left_top(),
                                    Pos2::new(
                                        bar_bg.left() + bar_bg.width() * frac,
                                        bar_bg.bottom(),
                                    ),
                                );
                                painter.rect_filled(bar_fg, CornerRadius::ZERO, ACCENT_TEAL);
                            }

                            // Sol alt oyun rozeti
                            let game_label = clip.game.name.clone();
                            let game_galley = painter.layout_no_wrap(
                                game_label,
                                egui::FontId::proportional(10.5),
                                TEXT_PRIMARY,
                            );
                            let game_w = game_galley.size().x.min(card_w * 0.55);
                            let game_pill = Rect::from_min_size(
                                Pos2::new(
                                    thumb_rect.left() + 8.0,
                                    thumb_rect.bottom() - game_galley.size().y - 12.0,
                                ),
                                Vec2::new(game_w + 10.0, game_galley.size().y + 4.0),
                            );
                            draw_pill_badge(
                                &painter,
                                game_pill,
                                Color32::from_rgba_unmultiplied(11, 14, 20, 200),
                                Some(Stroke::new(
                                    1.0_f32,
                                    Color32::from_rgba_unmultiplied(241, 245, 249, 45),
                                )),
                                5,
                            );
                            painter
                                .with_clip_rect(game_pill.shrink2(Vec2::new(4.0, 0.0)))
                                .galley(game_pill.min + Vec2::new(5.0, 2.0), game_galley, TEXT_PRIMARY);

                            // Sağ alt süre rozeti
                            let dur_text = format_duration(clip.duration_secs);
                            let pill_pos =
                                Pos2::new(thumb_rect.right() - 8.0, thumb_rect.bottom() - 8.0);
                            let galley = painter.layout_no_wrap(
                                dur_text,
                                egui::FontId::proportional(11.0),
                                TEXT_PRIMARY,
                            );
                            let pill_rect = Rect::from_min_size(
                                Pos2::new(
                                    pill_pos.x - galley.size().x - 10.0,
                                    pill_pos.y - galley.size().y - 4.0,
                                ),
                                galley.size() + Vec2::new(10.0, 4.0),
                            );
                            draw_pill_badge(
                                &painter,
                                pill_rect,
                                Color32::from_rgba_unmultiplied(11, 14, 20, 210),
                                None,
                                5,
                            );
                            painter.galley(
                                pill_rect.min + Vec2::new(5.0, 2.0),
                                galley,
                                TEXT_PRIMARY,
                            );

                            // Sol üst seçim onay kutusu (vektör tik)
                            if selection_mode || is_selected || hovered {
                                let chk_rect = Rect::from_min_size(
                                    thumb_rect.left_top() + Vec2::new(8.0, 8.0),
                                    Vec2::splat(22.0),
                                );
                                let chk_resp = ui.interact(
                                    chk_rect,
                                    ui.id().with(("chk", &clip.id)),
                                    Sense::click(),
                                );
                                draw_pill_badge(
                                    &painter,
                                    chk_rect,
                                    if is_selected {
                                        ACCENT_TEAL
                                    } else {
                                        Color32::from_rgba_unmultiplied(11, 14, 20, 180)
                                    },
                                    Some(Stroke::new(
                                        1.2_f32,
                                        if is_selected {
                                            ACCENT_TEAL
                                        } else {
                                            Color32::from_rgba_unmultiplied(241, 245, 249, 130)
                                        },
                                    )),
                                    5,
                                );
                                if is_selected {
                                    draw_check_icon(&painter, chk_rect.center(), 12.0, TEXT_ON_ACCENT);
                                }
                                if chk_resp.clicked() {
                                    event = Some(GalleryEvent::ToggleSelect(clip.id.clone()));
                                }
                            }

                            // Sağ üst favori yıldızı (vektör yıldız)
                            if clip.favorite || hovered {
                                let fav_rect = Rect::from_min_size(
                                    Pos2::new(thumb_rect.right() - 30.0, thumb_rect.top() + 8.0),
                                    Vec2::splat(22.0),
                                );
                                let fav_resp = ui.interact(
                                    fav_rect,
                                    ui.id().with(("fav", &clip.id)),
                                    Sense::click(),
                                );
                                painter.circle_filled(
                                    fav_rect.center(),
                                    11.0,
                                    Color32::from_rgba_unmultiplied(11, 14, 20, 190),
                                );
                                draw_star_icon(
                                    &painter,
                                    fav_rect.center(),
                                    6.5,
                                    clip.favorite,
                                    if clip.favorite {
                                        ACCENT_STAR
                                    } else {
                                        TEXT_PRIMARY
                                    },
                                );
                                    if fav_resp.clicked() {
                                        event = Some(GalleryEvent::ToggleFavorite(clip.clone()));
                                    }
                                }

                                // Alt başlık alanı
                                egui::Frame::NONE
                                    .inner_margin(Margin::symmetric(12, 9))
                                    .show(ui, |ui| {
                                        ui.set_width((card_w - 24.0).max(40.0));
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            let title = clip_display_title(clip);
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(title)
                                                        .size(13.0)
                                                        .strong()
                                                        .color(TEXT_PRIMARY),
                                                )
                                                .truncate(),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(format!(
                                                        "{} · {}",
                                                        format_clip_datetime(clip.created_at),
                                                        format_size(clip.file_size_bytes)
                                                    ))
                                                    .size(11.5)
                                                    .color(TEXT_MUTED),
                                                )
                                                .truncate(),
                                            );
                                        });
                                    });

                                if thumb_resp.clicked() && event.is_none() {
                                    let ctrl = ui.input(|i| i.modifiers.command || i.modifiers.ctrl);
                                    if ctrl || selection_mode {
                                        event = Some(GalleryEvent::ToggleSelect(clip.id.clone()));
                                    } else {
                                        *focused_index = Some(idx);
                                        event = Some(GalleryEvent::OpenClip(clip.clone()));
                                    }
                                }

                                hovered
                            })
                            .inner
                        });

                        let is_hovered = card_resp.inner;
                        ui.ctx().memory_mut(|m| m.data.insert_temp(hover_id, is_hovered));
                    }
                });
                let measured_h = row_resp.response.rect.height();
                if measured_h > thumb_h {
                    cache.last_row_for_thumb_h = Some((thumb_h, measured_h));
                }
                ui.add_space(spacing);
            }
        }
    });

    event
}
