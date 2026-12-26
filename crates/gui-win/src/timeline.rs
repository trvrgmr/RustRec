use std::path::PathBuf;
use std::time::Instant;

use eframe::egui::{self, Color32, CornerRadius, CursorIcon, Pos2, Rect, Sense, Stroke, Vec2};

use crate::theme::ACCENT_TEAL;

const PAD_X: f32 = 10.0;
const TRACK_H: f32 = 52.0;
const HANDLE_W: f32 = 7.0;
const HANDLE_HIT_PX: f32 = 12.0;
const MIN_GAP_SECS: f64 = 0.25;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragKind {
    Start,
    End,
    Playhead,
}

pub struct TimelineAction {
    pub seek: Option<(f64, bool)>,
    pub range_changed: bool,
}

pub struct TrimTimeline {
    pub duration: f64,
    pub position: f64,
    pub start: f64,
    pub end: f64,
    waveform: Vec<f32>,
    filmstrip: Vec<egui::TextureHandle>,
    dragging: Option<DragKind>,
    last_drag_seek: Option<Instant>,
}

impl TrimTimeline {
    pub fn new(duration: f64) -> Self {
        let d = duration.max(0.0);
        Self {
            duration: d,
            position: 0.0,
            start: 0.0,
            end: d,
            waveform: Vec::new(),
            filmstrip: Vec::new(),
            dragging: None,
            last_drag_seek: None,
        }
    }

    pub fn set_waveform(&mut self, peaks: Vec<f32>) {
        self.waveform = peaks;
    }

    pub fn set_filmstrip(&mut self, ctx: &egui::Context, paths: &[PathBuf]) {
        self.filmstrip.clear();
        for (i, p) in paths.iter().enumerate() {
            if let Ok(img) = image::open(p) {
                let rgba = img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                let color_img = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                self.filmstrip.push(ctx.load_texture(
                    format!("timeline_fs_{i}"),
                    color_img,
                    egui::TextureOptions::LINEAR,
                ));
            }
        }
    }

    pub fn clear_media(&mut self) {
        self.waveform.clear();
        self.filmstrip.clear();
    }

    pub fn set_in_at_playhead(&mut self) {
        let max_s = (self.end - MIN_GAP_SECS).max(0.0);
        self.start = self.position.clamp(0.0, max_s);
    }

    pub fn set_out_at_playhead(&mut self) {
        let min_e = (self.start + MIN_GAP_SECS).min(self.duration);
        self.end = self.position.clamp(min_e, self.duration);
    }

    fn time_to_x(&self, rect: Rect, t: f64) -> f32 {
        let usable = (rect.width() - PAD_X * 2.0).max(1.0);
        let ratio = if self.duration > 0.0 {
            (t / self.duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        rect.left() + PAD_X + ratio * usable
    }

    fn x_to_time(&self, rect: Rect, x: f32) -> f64 {
        let usable = (rect.width() - PAD_X * 2.0).max(1.0);
        let ratio = ((x - rect.left() - PAD_X) / usable).clamp(0.0, 1.0) as f64;
        ratio * self.duration.max(0.0)
    }

    fn hit_test_handle(&self, x: f32, sx: f32, ex: f32) -> Option<DragKind> {
        if self.duration <= 0.0 {
            return None;
        }
        let d_start = (x - sx).abs();
        let d_end = (x - ex).abs();

        // İki tutamaç çakıştığında sağ taraftan tıklama Bitiş tutamacını açabilsin
        if (ex - sx).abs() < 1.0 && x > ex && d_end <= HANDLE_HIT_PX {
            return Some(DragKind::End);
        }

        if d_start <= HANDLE_HIT_PX && d_start <= d_end {
            Some(DragKind::Start)
        } else if d_end <= HANDLE_HIT_PX {
            Some(DragKind::End)
        } else {
            None
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui) -> TimelineAction {
        let mut action = TimelineAction {
            seek: None,
            range_changed: false,
        };

        let desired = Vec2::new(ui.available_width(), TRACK_H + 12.0);
        let (rect, response) = ui.allocate_exact_size(desired, Sense::click_and_drag());
        let track = Rect::from_min_max(
            Pos2::new(rect.left() + PAD_X, rect.top() + 6.0),
            Pos2::new(rect.right() - PAD_X, rect.top() + 6.0 + TRACK_H),
        );
        let painter = ui.painter_at(rect);

        // Track background
        painter.rect_filled(track, CornerRadius::same(6), Color32::from_rgb(0x11, 0x14, 0x1a));

        // Filmstrip thumbnails
        if !self.filmstrip.is_empty() {
            let n = self.filmstrip.len() as f32;
            let cell_w = track.width() / n;
            for (i, tex) in self.filmstrip.iter().enumerate() {
                let cell = Rect::from_min_max(
                    Pos2::new(track.left() + i as f32 * cell_w, track.top()),
                    Pos2::new(track.left() + (i + 1) as f32 * cell_w, track.bottom()),
                );
                painter.image(
                    tex.id(),
                    cell,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 195),
                );
            }
            painter.rect_filled(
                track,
                CornerRadius::same(6),
                Color32::from_rgba_unmultiplied(10, 12, 16, 105),
            );
        }

        let sx = self.time_to_x(rect, self.start);
        let ex = self.time_to_x(rect, self.end);

        // Waveform bars
        if !self.waveform.is_empty() {
            let count = self.waveform.len();
            let bar_step = track.width() / count as f32;
            let cy = track.center().y;
            let max_half = track.height() * 0.42;
            for (i, &peak) in self.waveform.iter().enumerate() {
                let x = track.left() + (i as f32 + 0.5) * bar_step;
                let half = (peak.clamp(0.0, 1.0) * max_half).max(1.0);
                let color = if x >= sx && x <= ex {
                    Color32::from_rgba_unmultiplied(0x2d, 0xd4, 0xbf, 215)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 70)
                };
                painter.line_segment(
                    [Pos2::new(x, cy - half), Pos2::new(x, cy + half)],
                    Stroke::new((bar_step * 0.65).clamp(1.0, 3.0), color),
                );
            }
        }

        // Dim regions outside trim range
        if sx > track.left() {
            painter.rect_filled(
                Rect::from_min_max(track.left_top(), Pos2::new(sx, track.bottom())),
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(0, 0, 0, 155),
            );
        }
        if ex < track.right() {
            painter.rect_filled(
                Rect::from_min_max(Pos2::new(ex, track.top()), track.right_bottom()),
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(0, 0, 0, 155),
            );
        }

        // Selection frame + handles
        let sel_rect = Rect::from_min_max(Pos2::new(sx, track.top()), Pos2::new(ex, track.bottom()));
        painter.rect_stroke(
            sel_rect,
            CornerRadius::same(4),
            Stroke::new(2.0_f32, ACCENT_TEAL),
            egui::StrokeKind::Inside,
        );
        let left_handle = Rect::from_min_max(
            Pos2::new(sx - HANDLE_W * 0.5, track.top()),
            Pos2::new(sx + HANDLE_W * 0.5, track.bottom()),
        );
        let right_handle = Rect::from_min_max(
            Pos2::new(ex - HANDLE_W * 0.5, track.top()),
            Pos2::new(ex + HANDLE_W * 0.5, track.bottom()),
        );
        painter.rect_filled(left_handle, CornerRadius::same(3), ACCENT_TEAL);
        painter.rect_filled(right_handle, CornerRadius::same(3), ACCENT_TEAL);

        // Playhead
        let px = self.time_to_x(rect, self.position);
        painter.line_segment(
            [Pos2::new(px, rect.top() + 2.0), Pos2::new(px, rect.bottom() - 2.0)],
            Stroke::new(2.0_f32, Color32::WHITE),
        );

        // Hover cursor
        if let Some(pos) = response.hover_pos() {
            if (pos.x - sx).abs() <= HANDLE_HIT_PX || (pos.x - ex).abs() <= HANDLE_HIT_PX {
                ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
            } else {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
        }

        // Drag/Click interaction
        if response.drag_started() {
            if let Some(pos) = response.interact_pointer_pos() {
                match self.hit_test_handle(pos.x, sx, ex) {
                    Some(DragKind::Start) => {
                        self.dragging = Some(DragKind::Start);
                    }
                    Some(DragKind::End) => {
                        self.dragging = Some(DragKind::End);
                    }
                    _ => {
                        self.dragging = Some(DragKind::Playhead);
                        let t = self.x_to_time(rect, pos.x);
                        self.position = t;
                        self.last_drag_seek = Some(Instant::now());
                        action.seek = Some((t, false));
                    }
                }
            }
        } else if response.dragged() {
            if let Some(pos) = response.interact_pointer_pos() {
                let t = self.x_to_time(rect, pos.x);
                match self.dragging {
                    Some(DragKind::Start) => {
                        let max_s = (self.end - MIN_GAP_SECS).max(0.0);
                        self.start = t.clamp(0.0, max_s);
                        action.range_changed = true;
                    }
                    Some(DragKind::End) => {
                        let min_e = (self.start + MIN_GAP_SECS).min(self.duration);
                        self.end = t.clamp(min_e, self.duration);
                        action.range_changed = true;
                    }
                    Some(DragKind::Playhead) => {
                        self.position = t;
                        let now = Instant::now();
                        let due = self
                            .last_drag_seek
                            .is_none_or(|prev| now.duration_since(prev).as_millis() >= 40);
                        if due {
                            self.last_drag_seek = Some(now);
                            action.seek = Some((t, false));
                        }
                    }
                    None => {}
                }
            }
        } else if response.drag_stopped() {
            if self.dragging == Some(DragKind::Playhead) {
                action.seek = Some((self.position, true));
            }
            self.dragging = None;
        } else if response.clicked() {
            if let Some(pos) = response.interact_pointer_pos() {
                let t = self.x_to_time(rect, pos.x);
                self.position = t;
                action.seek = Some((t, true));
            }
        }

        action
    }
}
