use std::path::PathBuf;
use std::time::Instant;

use eframe::egui::{self, Color32, CornerRadius, CursorIcon, Pos2, Rect, Sense, Stroke, Vec2};

use crate::theme::ACCENT_TEAL;

const PAD_X: f32 = 10.0;
const TRACK_H: f32 = 52.0;
const HANDLE_W: f32 = 7.0;
const HANDLE_HIT_PX: f32 = 12.0;
const MIN_GAP_SECS: f64 = 0.25;
const MAX_UNDO_STEPS: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragKind {
    Start,
    End,
    Playhead,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TrimHandle {
    Start,
    End,
}

pub struct TimelineAction {
    pub seek: Option<(f64, bool)>,
    pub range_changed: bool,
    pub trim_drag_finished: Option<TrimHandle>,
}

pub struct TrimTimeline {
    pub duration: f64,
    pub position: f64,
    pub start: f64,
    pub end: f64,
    waveform: Vec<f32>,
    filmstrip: Vec<egui::TextureHandle>,
    dragging: Option<DragKind>,
    drag_start_range: Option<(f64, f64)>,
    undo_stack: Vec<(f64, f64)>,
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
            drag_start_range: None,
            undo_stack: Vec::new(),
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

    fn push_undo(&mut self, prev: (f64, f64)) {
        if let Some(&last) = self.undo_stack.last() {
            if (last.0 - prev.0).abs() <= 0.001 && (last.1 - prev.1).abs() <= 0.001 {
                return;
            }
        }
        if self.undo_stack.len() >= MAX_UNDO_STEPS {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(prev);
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn is_trimmed(&self) -> bool {
        self.start > 0.05 || (self.duration > 0.0 && self.end < self.duration - 0.05)
    }

    pub fn undo_trim(&mut self) -> bool {
        let Some((s, e)) = self.undo_stack.pop() else {
            return false;
        };
        let dur = self.duration.max(0.0);
        self.start = s.clamp(0.0, dur);
        self.end = e.clamp(self.start, dur);
        true
    }

    pub fn reset_trim(&mut self) -> bool {
        if !self.is_trimmed() {
            return false;
        }
        let prev = (self.start, self.end);
        self.push_undo(prev);
        self.start = 0.0;
        self.end = self.duration.max(0.0);
        true
    }

    pub fn set_in_at_playhead(&mut self) -> bool {
        let max_s = (self.end - MIN_GAP_SECS).max(0.0);
        let next = self.position.clamp(0.0, max_s);
        if (next - self.start).abs() <= 0.001 {
            return false;
        }
        let prev = (self.start, self.end);
        self.push_undo(prev);
        self.start = next;
        true
    }

    pub fn set_out_at_playhead(&mut self) -> bool {
        let min_e = (self.start + MIN_GAP_SECS).min(self.duration);
        let next = self.position.clamp(min_e, self.duration);
        if (next - self.end).abs() <= 0.001 {
            return false;
        }
        let prev = (self.start, self.end);
        self.push_undo(prev);
        self.end = next;
        true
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
            trim_drag_finished: None,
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
                        self.drag_start_range = Some((self.start, self.end));
                    }
                    Some(DragKind::End) => {
                        self.dragging = Some(DragKind::End);
                        self.drag_start_range = Some((self.start, self.end));
                    }
                    _ => {
                        self.dragging = Some(DragKind::Playhead);
                        self.drag_start_range = None;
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
            match self.dragging {
                Some(DragKind::Playhead) => {
                    action.seek = Some((self.position, true));
                }
                Some(DragKind::Start) => {
                    if let Some(prev) = self.drag_start_range.take() {
                        if (prev.0 - self.start).abs() > 0.001
                            || (prev.1 - self.end).abs() > 0.001
                        {
                            self.push_undo(prev);
                            action.trim_drag_finished = Some(TrimHandle::Start);
                        }
                    }
                }
                Some(DragKind::End) => {
                    if let Some(prev) = self.drag_start_range.take() {
                        if (prev.0 - self.start).abs() > 0.001
                            || (prev.1 - self.end).abs() > 0.001
                        {
                            self.push_undo(prev);
                            action.trim_drag_finished = Some(TrimHandle::End);
                        }
                    }
                }
                None => {}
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
