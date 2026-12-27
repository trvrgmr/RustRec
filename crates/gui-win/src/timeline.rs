use std::path::PathBuf;
use std::time::Instant;

use eframe::egui::{self, Color32, CornerRadius, CursorIcon, Pos2, Rect, Sense, Stroke, Vec2};
use rustrec_media::{AudioMuteRange, CutRange};

use crate::theme::{ACCENT_PRIMARY, ACCENT_RED, ACCENT_STAR, ACCENT_TEAL};

const PAD_X: f32 = 10.0;
const TRACK_H: f32 = 52.0;
const LANE_H: f32 = 22.0;
const LANE_GAP: f32 = 3.0;
const HANDLE_W: f32 = 7.0;
const HANDLE_HIT_PX: f32 = 12.0;
const MIN_GAP_SECS: f64 = 0.25;
const MIN_CUT_SECS: f64 = 0.1;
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

#[derive(Clone)]
struct UndoEntry {
    start: f64,
    end: f64,
    cut_ranges: Vec<CutRange>,
}

pub struct TrimTimeline {
    pub duration: f64,
    pub position: f64,
    pub start: f64,
    pub end: f64,
    pub cut_ranges: Vec<CutRange>,
    pub pending_cut_start: Option<f64>,
    pub mute_ranges: Vec<AudioMuteRange>,
    pub mic_stream_index: Option<usize>,
    pub pending_mute_start: Option<f64>,
    waveform: Vec<f32>,
    track_waveforms: Vec<(usize, String, Vec<f32>)>,
    filmstrip: Vec<egui::TextureHandle>,
    dragging: Option<DragKind>,
    drag_start_range: Option<UndoEntry>,
    undo_stack: Vec<UndoEntry>,
    last_drag_seek: Option<Instant>,
}

fn normalize_cut_ranges(cut_ranges: Vec<CutRange>, duration: f64) -> Vec<CutRange> {
    let dur = duration.max(0.0);
    if dur <= 0.0 {
        return Vec::new();
    }
    let mut cleaned: Vec<CutRange> = cut_ranges
        .into_iter()
        .filter(|c| c.start_secs.is_finite() && c.end_secs.is_finite())
        .map(|c| {
            let s = c.start_secs.clamp(0.0, dur);
            let e = c.end_secs.clamp(0.0, dur);
            CutRange {
                start_secs: s.min(e),
                end_secs: s.max(e),
            }
        })
        .filter(|c| c.end_secs - c.start_secs >= MIN_CUT_SECS)
        .collect();
    cleaned.sort_by(|a, b| {
        a.start_secs
            .total_cmp(&b.start_secs)
            .then_with(|| a.end_secs.total_cmp(&b.end_secs))
    });
    let mut merged: Vec<CutRange> = Vec::with_capacity(cleaned.len());
    for c in cleaned {
        if let Some(last) = merged.last_mut() {
            if c.start_secs <= last.end_secs + 0.001 {
                if c.end_secs > last.end_secs {
                    last.end_secs = c.end_secs;
                }
                continue;
            }
        }
        merged.push(c);
    }
    merged
}

fn lane_color_for(stream_index: usize, label: &str, lane_pos: usize, mic_idx: Option<usize>) -> Color32 {
    let lower = label.to_lowercase();
    if mic_idx == Some(stream_index) || lower.contains("mikrofon") || lower.contains("mic") {
        ACCENT_STAR
    } else if lower.contains("discord")
        || lower.contains("sohbet")
        || lower.contains("chat")
        || lower.contains("vesktop")
        || lower.contains("teamspeak")
    {
        Color32::from_rgb(0xa7, 0x8b, 0xfa)
    } else if lane_pos == 0 {
        ACCENT_TEAL
    } else {
        ACCENT_PRIMARY
    }
}

fn draw_diagonal_hatch(painter: &egui::Painter, rect: Rect, color: Color32) {
    let step = 8.0_f32;
    let h = rect.height().max(1.0);
    let mut x = rect.left() - h;
    let end_x = rect.right() + h;
    while x < end_x {
        painter.line_segment(
            [Pos2::new(x, rect.bottom()), Pos2::new(x + h, rect.top())],
            Stroke::new(1.0_f32, color),
        );
        x += step;
    }
}

impl TrimTimeline {
    pub fn new(duration: f64) -> Self {
        let d = duration.max(0.0);
        Self {
            duration: d,
            position: 0.0,
            start: 0.0,
            end: d,
            cut_ranges: Vec::new(),
            pending_cut_start: None,
            mute_ranges: Vec::new(),
            mic_stream_index: None,
            pending_mute_start: None,
            waveform: Vec::new(),
            track_waveforms: Vec::new(),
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

    pub fn set_track_waveforms(&mut self, tracks: Vec<(usize, String, Vec<f32>)>) {
        self.track_waveforms = tracks;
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
        self.track_waveforms.clear();
        self.filmstrip.clear();
    }

    fn current_snapshot(&self) -> UndoEntry {
        UndoEntry {
            start: self.start,
            end: self.end,
            cut_ranges: self.cut_ranges.clone(),
        }
    }

    fn push_undo(&mut self, prev: UndoEntry) {
        if let Some(last) = self.undo_stack.last() {
            if (last.start - prev.start).abs() <= 0.001
                && (last.end - prev.end).abs() <= 0.001
                && last.cut_ranges == prev.cut_ranges
            {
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
        self.start > 0.05
            || (self.duration > 0.0 && self.end < self.duration - 0.05)
            || !self.cut_ranges.is_empty()
    }

    pub fn undo_trim(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        let dur = self.duration.max(0.0);
        self.start = prev.start.clamp(0.0, dur);
        self.end = prev.end.clamp(self.start, dur);
        self.cut_ranges = prev.cut_ranges;
        self.pending_cut_start = None;
        true
    }

    pub fn reset_trim(&mut self) -> bool {
        if !self.is_trimmed() && self.pending_cut_start.is_none() {
            return false;
        }
        let prev = self.current_snapshot();
        self.push_undo(prev);
        self.start = 0.0;
        self.end = self.duration.max(0.0);
        self.cut_ranges.clear();
        self.pending_cut_start = None;
        true
    }

    pub fn add_cut_range(&mut self, a: f64, b: f64) -> bool {
        if !a.is_finite() || !b.is_finite() {
            return false;
        }
        let dur = self.duration.max(0.0);
        let lo = a.min(b).clamp(0.0, dur);
        let hi = a.max(b).clamp(0.0, dur);
        if hi - lo < MIN_CUT_SECS {
            return false;
        }
        let mut next = self.cut_ranges.clone();
        next.push(CutRange {
            start_secs: lo,
            end_secs: hi,
        });
        let merged = normalize_cut_ranges(next, dur);
        if merged == self.cut_ranges {
            return false;
        }
        let prev = self.current_snapshot();
        self.push_undo(prev);
        self.cut_ranges = merged;
        true
    }

    pub fn remove_cut_at(&mut self, idx: usize) -> bool {
        if idx >= self.cut_ranges.len() {
            return false;
        }
        let prev = self.current_snapshot();
        self.push_undo(prev);
        self.cut_ranges.remove(idx);
        true
    }

    pub fn clear_cuts(&mut self) -> bool {
        if self.cut_ranges.is_empty() && self.pending_cut_start.is_none() {
            return false;
        }
        if !self.cut_ranges.is_empty() {
            let prev = self.current_snapshot();
            self.push_undo(prev);
            self.cut_ranges.clear();
        }
        self.pending_cut_start = None;
        true
    }

    pub fn set_in_at_playhead(&mut self) -> bool {
        let max_s = (self.end - MIN_GAP_SECS).max(0.0);
        let next = self.position.clamp(0.0, max_s);
        if (next - self.start).abs() <= 0.001 {
            return false;
        }
        let prev = self.current_snapshot();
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
        let prev = self.current_snapshot();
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

        let show_lanes = self.track_waveforms.len() >= 2;
        let lanes_h = if show_lanes {
            let n = self.track_waveforms.len() as f32;
            n * LANE_H + n * LANE_GAP + 2.0
        } else {
            0.0
        };
        let desired = Vec2::new(ui.available_width(), TRACK_H + lanes_h + 12.0);
        let (rect, response) = ui.allocate_exact_size(desired, Sense::click_and_drag());
        let track = Rect::from_min_max(
            Pos2::new(rect.left() + PAD_X, rect.top() + 6.0),
            Pos2::new(rect.right() - PAD_X, rect.top() + 6.0 + TRACK_H),
        );
        let visual_bottom = track.bottom() + lanes_h;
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

        // Single-track combined waveform inside track when fewer than 2 editable tracks
        if !show_lanes && !self.waveform.is_empty() {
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

        // Stacked compact per-channel waveform lanes when 2+ editable tracks exist
        if show_lanes {
            let mut lane_top = track.bottom() + LANE_GAP + 1.0;
            for (lane_pos, (stream_index, label, peaks)) in self.track_waveforms.iter().enumerate() {
                let lane_rect = Rect::from_min_max(
                    Pos2::new(track.left(), lane_top),
                    Pos2::new(track.right(), lane_top + LANE_H),
                );
                painter.rect_filled(
                    lane_rect,
                    CornerRadius::same(4),
                    Color32::from_rgb(0x14, 0x16, 0x1b),
                );
                painter.rect_stroke(
                    lane_rect,
                    CornerRadius::same(4),
                    Stroke::new(0.75_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
                    egui::StrokeKind::Inside,
                );

                let base_color =
                    lane_color_for(*stream_index, label, lane_pos, self.mic_stream_index);

                // Regional mute highlight on matching track lane
                let is_mic_lane = self.mic_stream_index == Some(*stream_index);
                for mr in &self.mute_ranges {
                    if mr.stream_index != *stream_index {
                        continue;
                    }
                    let msx = self.time_to_x(rect, mr.start_secs).max(lane_rect.left());
                    let mex = self.time_to_x(rect, mr.end_secs).min(lane_rect.right());
                    if mex > msx + 0.5 {
                        let mrect = Rect::from_min_max(
                            Pos2::new(msx, lane_rect.top()),
                            Pos2::new(mex, lane_rect.bottom()),
                        );
                        painter.rect_filled(
                            mrect,
                            CornerRadius::ZERO,
                            Color32::from_rgba_unmultiplied(0xe0, 0x4f, 0x4f, 64),
                        );
                        let m_painter = ui.painter_at(mrect);
                        draw_diagonal_hatch(
                            &m_painter,
                            mrect,
                            Color32::from_rgba_unmultiplied(0xe0, 0x4f, 0x4f, 95),
                        );
                        painter.line_segment(
                            [mrect.left_bottom(), mrect.right_bottom()],
                            Stroke::new(1.5_f32, ACCENT_RED),
                        );
                    }
                }
                if is_mic_lane {
                    if let Some(pms) = self.pending_mute_start {
                        let pmx = self.time_to_x(rect, pms);
                        painter.line_segment(
                            [Pos2::new(pmx, lane_rect.top()), Pos2::new(pmx, lane_rect.bottom())],
                            Stroke::new(1.5_f32, ACCENT_RED),
                        );
                    }
                }

                // Waveform bars for this lane
                if !peaks.is_empty() {
                    let count = peaks.len();
                    let bar_step = lane_rect.width() / count as f32;
                    let cy = lane_rect.center().y;
                    let max_half = lane_rect.height() * 0.40;
                    for (i, &peak) in peaks.iter().enumerate() {
                        let x = lane_rect.left() + (i as f32 + 0.5) * bar_step;
                        let half = (peak.clamp(0.0, 1.0) * max_half).max(0.8);
                        let t_bar = self.x_to_time(rect, x);
                        let muted_here = self.mute_ranges.iter().any(|mr| {
                            mr.stream_index == *stream_index
                                && t_bar >= mr.start_secs
                                && t_bar <= mr.end_secs
                        });
                        let col = if muted_here {
                            Color32::from_rgba_unmultiplied(0xe0, 0x4f, 0x4f, 120)
                        } else if x >= sx && x <= ex {
                            Color32::from_rgba_unmultiplied(
                                base_color.r(),
                                base_color.g(),
                                base_color.b(),
                                200,
                            )
                        } else {
                            Color32::from_rgba_unmultiplied(
                                base_color.r(),
                                base_color.g(),
                                base_color.b(),
                                68,
                            )
                        };
                        painter.line_segment(
                            [Pos2::new(x, cy - half), Pos2::new(x, cy + half)],
                            Stroke::new((bar_step * 0.65).clamp(1.0, 2.5), col),
                        );
                    }
                }

                // Dim outside trim range inside lane
                if sx > lane_rect.left() {
                    painter.rect_filled(
                        Rect::from_min_max(lane_rect.left_top(), Pos2::new(sx, lane_rect.bottom())),
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(0, 0, 0, 125),
                    );
                }
                if ex < lane_rect.right() {
                    painter.rect_filled(
                        Rect::from_min_max(Pos2::new(ex, lane_rect.top()), lane_rect.right_bottom()),
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(0, 0, 0, 125),
                    );
                }

                // Tiny crisp label badge
                let galley = painter.layout_no_wrap(
                    label.clone(),
                    egui::FontId::proportional(10.0),
                    base_color,
                );
                let badge_w = (galley.size().x + 8.0).min(110.0);
                let badge_rect = Rect::from_min_size(
                    Pos2::new(lane_rect.left() + 4.0, lane_rect.top() + 3.0),
                    Vec2::new(badge_w, LANE_H - 6.0),
                );
                painter.rect_filled(
                    badge_rect,
                    CornerRadius::same(3),
                    Color32::from_rgba_unmultiplied(0x14, 0x16, 0x1b, 215),
                );
                painter.galley(
                    Pos2::new(
                        badge_rect.left() + 4.0,
                        badge_rect.center().y - galley.size().y * 0.5,
                    ),
                    galley,
                    base_color,
                );

                lane_top += LANE_H + LANE_GAP;
            }
        }

        // Cut-out zones inside [start, end] (subtle translucent red fill + diagonal hatch)
        for cut in &self.cut_ranges {
            let cs = cut.start_secs.max(self.start);
            let ce = cut.end_secs.min(self.end);
            if ce <= cs + 0.001 {
                continue;
            }
            let cx0 = self.time_to_x(rect, cs);
            let cx1 = self.time_to_x(rect, ce);
            if cx1 <= cx0 + 0.5 {
                continue;
            }
            let cut_rect = Rect::from_min_max(
                Pos2::new(cx0, track.top()),
                Pos2::new(cx1, visual_bottom),
            );
            painter.rect_filled(
                cut_rect,
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(0xe0, 0x4f, 0x4f, 68),
            );
            let cut_painter = ui.painter_at(cut_rect);
            draw_diagonal_hatch(
                &cut_painter,
                cut_rect,
                Color32::from_rgba_unmultiplied(0xe0, 0x4f, 0x4f, 118),
            );
            painter.line_segment(
                [cut_rect.left_top(), cut_rect.right_top()],
                Stroke::new(1.5_f32, Color32::from_rgba_unmultiplied(0xe0, 0x4f, 0x4f, 200)),
            );
            painter.line_segment(
                [cut_rect.left_bottom(), cut_rect.right_bottom()],
                Stroke::new(1.5_f32, Color32::from_rgba_unmultiplied(0xe0, 0x4f, 0x4f, 200)),
            );
        }

        // Pending cut start preview
        if let Some(pcs) = self.pending_cut_start {
            let x0 = self.time_to_x(rect, pcs);
            let x1 = self.time_to_x(rect, self.position);
            let lo = x0.min(x1);
            let hi = x0.max(x1);
            if hi > lo + 1.0 {
                let preview = Rect::from_min_max(
                    Pos2::new(lo, track.top()),
                    Pos2::new(hi, visual_bottom),
                );
                painter.rect_filled(
                    preview,
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(0xe0, 0x4f, 0x4f, 36),
                );
            }
            painter.line_segment(
                [Pos2::new(x0, track.top() - 2.0), Pos2::new(x0, visual_bottom + 2.0)],
                Stroke::new(2.0_f32, ACCENT_RED),
            );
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
            [Pos2::new(px, rect.top() + 2.0), Pos2::new(px, visual_bottom + 2.0)],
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
                        self.drag_start_range = Some(self.current_snapshot());
                    }
                    Some(DragKind::End) => {
                        self.dragging = Some(DragKind::End);
                        self.drag_start_range = Some(self.current_snapshot());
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
                        if (prev.start - self.start).abs() > 0.001
                            || (prev.end - self.end).abs() > 0.001
                        {
                            self.push_undo(prev);
                            action.trim_drag_finished = Some(TrimHandle::Start);
                        }
                    }
                }
                Some(DragKind::End) => {
                    if let Some(prev) = self.drag_start_range.take() {
                        if (prev.start - self.start).abs() > 0.001
                            || (prev.end - self.end).abs() > 0.001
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_ranges_merge_undo_remove_and_clear() {
        let mut tl = TrimTimeline::new(30.0);
        assert!(!tl.add_cut_range(2.0, 2.05));
        assert!(tl.add_cut_range(10.0, 5.0));
        assert_eq!(tl.cut_ranges.len(), 1);
        assert_eq!(tl.cut_ranges[0], CutRange { start_secs: 5.0, end_secs: 10.0 });

        assert!(tl.add_cut_range(9.0, 14.0));
        assert_eq!(tl.cut_ranges.len(), 1);
        assert_eq!(tl.cut_ranges[0], CutRange { start_secs: 5.0, end_secs: 14.0 });

        assert!(tl.add_cut_range(20.0, 25.0));
        assert_eq!(tl.cut_ranges.len(), 2);

        assert!(tl.remove_cut_at(0));
        assert_eq!(tl.cut_ranges.len(), 1);
        assert!(tl.undo_trim());
        assert_eq!(tl.cut_ranges.len(), 2);

        assert!(tl.clear_cuts());
        assert!(tl.cut_ranges.is_empty());
        assert!(tl.undo_trim());
        assert_eq!(tl.cut_ranges.len(), 2);

        assert!(tl.reset_trim());
        assert!(tl.cut_ranges.is_empty());
        assert!(!tl.is_trimmed());
    }
}
