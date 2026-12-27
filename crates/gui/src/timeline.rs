use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4::cairo;
use gtk4::gdk;
use gtk4::prelude::*;

const PAD_X: f64 = 10.0;
const TRACK_HEIGHT: f64 = 48.0;
const TRACK_RADIUS: f64 = 6.0;
const HANDLE_WIDTH: f64 = 6.0;
const HANDLE_HIT_PX: f64 = 14.0;
const MIN_RANGE_GAP_SECS: f64 = 0.25;
const SEEK_THROTTLE_INTERVAL: Duration = Duration::from_millis(35);
const MAX_FILMSTRIP_FRAMES: usize = 32;
const MAX_FRAME_DIM: i32 = 512;
pub const MAX_TRIM_UNDO_STEPS: usize = 16;

#[derive(Debug, Default, Clone)]
pub struct TrimUndoStack {
    entries: Vec<(f64, f64)>,
}

impl TrimUndoStack {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Önceki kırpma aralığını yığına ekler; son kayıtla aynıysa yoksayar.
    /// Kapasite `MAX_TRIM_UNDO_STEPS` (16) ile sınırlıdır.
    pub fn push(&mut self, range: (f64, f64)) {
        let (s, e) = range;
        if !s.is_finite() || !e.is_finite() {
            return;
        }
        if let Some(&(ls, le)) = self.entries.last() {
            if (ls - s).abs() < 1e-3 && (le - e).abs() < 1e-3 {
                return;
            }
        }
        if self.entries.len() >= MAX_TRIM_UNDO_STEPS {
            self.entries.remove(0);
        }
        self.entries.push((s, e));
    }

    pub fn pop(&mut self) -> Option<(f64, f64)> {
        self.entries.pop()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

pub fn is_range_trimmed(start: f64, end: f64, duration: f64) -> bool {
    duration.is_finite()
        && duration > 0.0
        && start.is_finite()
        && end.is_finite()
        && (start > 0.05 || end < duration - 0.05)
}

fn sanitize_duration(val: f64) -> f64 {
    if val.is_finite() && val > 0.0 {
        val
    } else {
        0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    Start,
    End,
    Playhead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoverTarget {
    None,
    Start,
    End,
    Track,
}

struct TimelineState {
    duration: f64,
    position: f64,
    start: f64,
    end: f64,
    dragging: Option<DragTarget>,
    hover: HoverTarget,
    undo: TrimUndoStack,
    pending_drag_snapshot: Option<(f64, f64)>,
    waveform: Vec<f32>,
    filmstrip: Vec<cairo::ImageSurface>,
    /// Genişlik (tam piksel `track_w`) bazlı önbelleğe alınmış iz arka planı + filmstrip yüzeyi.
    backdrop_cache: Option<(i32, cairo::ImageSurface)>,
}

impl TimelineState {
    fn time_to_x(&self, secs: f64, width: f64) -> f64 {
        let usable = (width - PAD_X * 2.0).max(1.0);
        let ratio = if self.duration > 0.0 && secs.is_finite() {
            (secs / self.duration).clamp(0.0, 1.0)
        } else {
            0.0
        };
        PAD_X + ratio * usable
    }

    fn x_to_time(&self, x: f64, width: f64) -> f64 {
        if self.duration <= 0.0 || !x.is_finite() {
            return 0.0;
        }
        let usable = (width - PAD_X * 2.0).max(1.0);
        let ratio = ((x - PAD_X) / usable).clamp(0.0, 1.0);
        ratio * self.duration
    }

    fn hit_test_handle(&self, x: f64, width: f64) -> Option<DragTarget> {
        if self.duration <= 0.0 || width <= PAD_X * 2.0 {
            return None;
        }
        let sx = self.time_to_x(self.start, width);
        let ex = self.time_to_x(self.end, width);
        let d_start = (x - sx).abs();
        let d_end = (x - ex).abs();

        // İki tutamaç çakıştığında sağ taraftan tıklama Bitiş tutamacını açabilsin
        if (ex - sx).abs() < 1.0 && x > ex && d_end <= HANDLE_HIT_PX {
            return Some(DragTarget::End);
        }

        if d_start <= HANDLE_HIT_PX && d_start <= d_end {
            Some(DragTarget::Start)
        } else if d_end <= HANDLE_HIT_PX {
            Some(DragTarget::End)
        } else {
            None
        }
    }

    fn ensure_backdrop_surface(&mut self, track_w: f64) -> Option<&cairo::ImageSurface> {
        let w_px = track_w.round().clamp(1.0, 8192.0) as i32;
        let h_px = TRACK_HEIGHT.round() as i32;

        let needs_rebuild = match self.backdrop_cache.as_ref() {
            Some((cached_w, _)) => *cached_w != w_px,
            None => true,
        };

        if needs_rebuild {
            let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, w_px, h_px).ok()?;
            let cr = cairo::Context::new(&surface).ok()?;
            let tw = f64::from(w_px);
            let th = f64::from(h_px);

            // Koyu iz arka planı (#232730)
            rounded_rect(&cr, 0.0, 0.0, tw, th, TRACK_RADIUS);
            cr.set_source_rgb(0.137, 0.153, 0.188);
            let _ = cr.fill();

            // İnce zaman kılavuz çizgileri (çok dar pencerede gizle)
            if tw >= 32.0 {
                let tick_count = ((tw / 48.0).floor() as i32).clamp(4, 24);
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.05);
                cr.set_line_width(1.0);
                for i in 1..tick_count {
                    let tx = tw * (f64::from(i) / f64::from(tick_count));
                    cr.move_to(tx, 7.0);
                    cr.line_to(tx, th - 7.0);
                }
                let _ = cr.stroke();
            }

            // Filmstrip karelerini yalnızca bir kez ölçekleyip önbelleğe işle
            if !self.filmstrip.is_empty() {
                let _ = cr.save();
                rounded_rect(&cr, 0.0, 0.0, tw, th, TRACK_RADIUS);
                cr.clip();

                let count = self.filmstrip.len();
                let tile_w = tw / count as f64;
                for (idx, surf) in self.filmstrip.iter().enumerate() {
                    let sw = f64::from(surf.width()).max(1.0);
                    let sh = f64::from(surf.height()).max(1.0);
                    let dx = idx as f64 * tile_w;
                    let scale = (tile_w / sw).max(th / sh);
                    let _ = cr.save();
                    cr.rectangle(dx, 0.0, tile_w + 0.5, th);
                    cr.clip();
                    let draw_w = sw * scale;
                    let draw_h = sh * scale;
                    let ox = dx + (tile_w - draw_w) / 2.0;
                    let oy = (th - draw_h) / 2.0;
                    cr.translate(ox, oy);
                    cr.scale(scale, scale);
                    let _ = cr.set_source_surface(surf, 0.0, 0.0);
                    let _ = cr.paint();
                    let _ = cr.restore();
                }

                // Dalga formunun okunabilir kalması için hafif koyulaştırma
                cr.set_source_rgba(0.05, 0.06, 0.08, 0.40);
                cr.rectangle(0.0, 0.0, tw, th);
                let _ = cr.fill();
                let _ = cr.restore();
            }

            // İnce iç kenarlık
            rounded_rect(&cr, 0.5, 0.5, (tw - 1.0).max(1.0), (th - 1.0).max(1.0), TRACK_RADIUS);
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.06);
            cr.set_line_width(1.0);
            let _ = cr.stroke();

            self.backdrop_cache = Some((w_px, surface));
        }

        self.backdrop_cache.as_ref().map(|(_, s)| s)
    }
}

fn rounded_rect(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let deg = std::f64::consts::PI / 180.0;
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -90.0 * deg, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, 90.0 * deg);
    cr.arc(x + r, y + h - r, r, 90.0 * deg, 180.0 * deg);
    cr.arc(x + r, y + r, r, 180.0 * deg, 270.0 * deg);
    cr.close_path();
}

#[derive(Clone)]
pub struct TrimTimeline {
    area: gtk4::DrawingArea,
    state: Rc<RefCell<TimelineState>>,
}

impl TrimTimeline {
    pub fn new(
        initial_duration: f64,
        on_seek: Rc<dyn Fn(f64, bool)>,
        on_range_changed: Rc<dyn Fn(f64, f64)>,
    ) -> Self {
        let dur = sanitize_duration(initial_duration);
        let state = Rc::new(RefCell::new(TimelineState {
            duration: dur,
            position: 0.0,
            start: 0.0,
            end: dur,
            dragging: None,
            hover: HoverTarget::None,
            undo: TrimUndoStack::new(),
            pending_drag_snapshot: None,
            waveform: Vec::new(),
            filmstrip: Vec::new(),
            backdrop_cache: None,
        }));

        let area = gtk4::DrawingArea::builder()
            .hexpand(true)
            .height_request(64)
            .build();

        {
            let state = Rc::clone(&state);
            area.set_draw_func(move |_, cr, width, height| {
                if width <= 0 || height <= 0 {
                    return;
                }
                let w = f64::from(width);
                let h = f64::from(height);
                let cy = h / 2.0;

                let track_x = PAD_X;
                let track_w = (w - PAD_X * 2.0).max(1.0);
                let track_y = cy - TRACK_HEIGHT / 2.0;

                let mut st = state.borrow_mut();

                // 1. Önbelleğe alınmış arka plan + filmstrip yüzeyini tek hamlede çiz
                if let Some(backdrop) = st.ensure_backdrop_surface(track_w) {
                    let _ = cr.set_source_surface(backdrop, track_x, track_y);
                    let _ = cr.paint();
                } else {
                    rounded_rect(cr, track_x, track_y, track_w, TRACK_HEIGHT, TRACK_RADIUS);
                    cr.set_source_rgb(0.137, 0.153, 0.188);
                    let _ = cr.fill();
                }

                let x_start = st.time_to_x(st.start, w);
                let x_end = st.time_to_x(st.end, w);
                let sel_w = (x_end - x_start).max(1.0);

                // 2. Kırpılmış iz alanı: toplu waveform + seçim dışı karartma + teal tonu
                let _ = cr.save();
                rounded_rect(cr, track_x, track_y, track_w, TRACK_HEIGHT, TRACK_RADIUS);
                cr.clip();

                if !st.waveform.is_empty() && track_w >= 8.0 {
                    let n = st.waveform.len();
                    let step = track_w / n as f64;
                    let bar_w = (step * 0.62).clamp(1.0, 3.0);
                    let max_amp = TRACK_HEIGHT * 0.40;

                    // Seçim içi çubuklar (tek fill çağrısı)
                    cr.set_source_rgba(0.176, 0.831, 0.749, 0.72);
                    for (idx, &peak) in st.waveform.iter().enumerate() {
                        let bx = track_x + (idx as f64 + 0.5) * step - bar_w / 2.0;
                        if bx >= x_start && bx <= x_end {
                            let bh = (f64::from(peak.clamp(0.0, 1.0)) * max_amp).max(1.2);
                            cr.rectangle(bx, cy - bh, bar_w, bh * 2.0);
                        }
                    }
                    let _ = cr.fill();

                    // Seçim dışı çubuklar (tek fill çağrısı)
                    cr.set_source_rgba(1.0, 1.0, 1.0, 0.22);
                    for (idx, &peak) in st.waveform.iter().enumerate() {
                        let bx = track_x + (idx as f64 + 0.5) * step - bar_w / 2.0;
                        if bx < x_start || bx > x_end {
                            let bh = (f64::from(peak.clamp(0.0, 1.0)) * max_amp).max(1.2);
                            cr.rectangle(bx, cy - bh, bar_w, bh * 2.0);
                        }
                    }
                    let _ = cr.fill();
                }

                // Seçim dışındaki kırpılacak bölgeleri karart
                cr.set_source_rgba(0.05, 0.06, 0.08, 0.52);
                if x_start > track_x {
                    cr.rectangle(track_x, track_y, x_start - track_x, TRACK_HEIGHT);
                    let _ = cr.fill();
                }
                if x_end < track_x + track_w {
                    cr.rectangle(x_end, track_y, track_x + track_w - x_end, TRACK_HEIGHT);
                    let _ = cr.fill();
                }

                // Seçili kırpma penceresi çok hafif teal tonu
                cr.set_source_rgba(0.122, 0.616, 0.545, 0.14);
                cr.rectangle(x_start, track_y, sel_w, TRACK_HEIGHT);
                let _ = cr.fill();
                let _ = cr.restore();

                // Üst ve alt seçili kenar çizgileri (#1f9d8b / #2dd4bf)
                cr.set_source_rgb(0.122, 0.616, 0.545);
                cr.set_line_width(2.0);
                cr.move_to(x_start, track_y + 1.0);
                cr.line_to(x_end, track_y + 1.0);
                cr.move_to(x_start, track_y + TRACK_HEIGHT - 1.0);
                cr.line_to(x_end, track_y + TRACK_HEIGHT - 1.0);
                let _ = cr.stroke();

                // Başlangıç / bitiş tutamaçları
                let handle_h = TRACK_HEIGHT + 4.0;
                let handle_y = cy - handle_h / 2.0;

                for (hx, is_start) in [(x_start, true), (x_end, false)] {
                    let active = matches!(
                        (is_start, st.dragging, st.hover),
                        (true, Some(DragTarget::Start), _)
                            | (false, Some(DragTarget::End), _)
                            | (true, None, HoverTarget::Start)
                            | (false, None, HoverTarget::End)
                    );
                    if active {
                        // Parlak zümrüt (#2dd4bf)
                        cr.set_source_rgb(0.176, 0.831, 0.749);
                    } else {
                        // Teal (#1f9d8b)
                        cr.set_source_rgb(0.122, 0.616, 0.545);
                    }
                    rounded_rect(
                        cr,
                        hx - HANDLE_WIDTH / 2.0,
                        handle_y,
                        HANDLE_WIDTH,
                        handle_h,
                        3.0,
                    );
                    let _ = cr.fill();

                    // Tutamaç ortasında ince koyu tutuş çizgisi
                    cr.set_source_rgba(0.06, 0.08, 0.10, 0.55);
                    cr.set_line_width(1.2);
                    cr.move_to(hx, cy - 5.0);
                    cr.line_to(hx, cy + 5.0);
                    let _ = cr.stroke();
                }

                // Beyaz oynatma imleci (üstte küçük kapak + keskin dikey çizgi)
                let x_pos = st.time_to_x(st.position, w);
                cr.set_source_rgb(0.973, 0.980, 0.988);
                cr.set_line_width(2.0);
                cr.move_to(x_pos, 4.0);
                cr.line_to(x_pos, h - 4.0);
                let _ = cr.stroke();

                rounded_rect(cr, x_pos - 3.5, 2.0, 7.0, 4.5, 2.0);
                let _ = cr.fill();
            });
        }

        // Hover imleci ve tutamaç vurgusu
        let motion = gtk4::EventControllerMotion::new();
        {
            let state = Rc::clone(&state);
            let area_weak = area.downgrade();
            motion.connect_motion(move |_, x, _| {
                let Some(area_clone) = area_weak.upgrade() else {
                    return;
                };
                let w = f64::from(area_clone.width());
                let next_hover = {
                    let st = state.borrow();
                    if st.duration <= 0.0 {
                        HoverTarget::None
                    } else {
                        match st.hit_test_handle(x, w) {
                            Some(DragTarget::Start) => HoverTarget::Start,
                            Some(DragTarget::End) => HoverTarget::End,
                            _ => HoverTarget::Track,
                        }
                    }
                };
                let changed = {
                    let mut st = state.borrow_mut();
                    let changed = st.hover != next_hover;
                    st.hover = next_hover;
                    changed
                };
                if changed {
                    let cursor = match next_hover {
                        HoverTarget::Start | HoverTarget::End => "ew-resize",
                        HoverTarget::Track => "pointer",
                        HoverTarget::None => "default",
                    };
                    area_clone.set_cursor_from_name(Some(cursor));
                    area_clone.queue_draw();
                }
            });
        }
        {
            let state = Rc::clone(&state);
            let area_weak = area.downgrade();
            motion.connect_leave(move |_| {
                let Some(area_clone) = area_weak.upgrade() else {
                    return;
                };
                let mut st = state.borrow_mut();
                if st.hover != HoverTarget::None {
                    st.hover = HoverTarget::None;
                    drop(st);
                    area_clone.set_cursor_from_name(Some("default"));
                    area_clone.queue_draw();
                }
            });
        }
        area.add_controller(motion);

        // Tıklama ve sürükleme (hızlı sürüklemede seek kısma + cancel güvenliği)
        let drag_origin_x = Rc::new(RefCell::new(0.0f64));
        let last_seek_at: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
        let pending_seek: Rc<RefCell<Option<f64>>> = Rc::new(RefCell::new(None));
        let drag = gtk4::GestureDrag::new();
        {
            let state = Rc::clone(&state);
            let area_weak = area.downgrade();
            let drag_origin_x = Rc::clone(&drag_origin_x);
            let last_seek_at = Rc::clone(&last_seek_at);
            let pending_seek = Rc::clone(&pending_seek);
            let on_seek = Rc::clone(&on_seek);
            let on_range_changed = Rc::clone(&on_range_changed);
            drag.connect_drag_begin(move |_, x, _| {
                let Some(area_clone) = area_weak.upgrade() else {
                    return;
                };
                *drag_origin_x.borrow_mut() = x;
                *pending_seek.borrow_mut() = None;
                let w = f64::from(area_clone.width());
                let (target, seek_pos, range_opt) = {
                    let mut st = state.borrow_mut();
                    if st.duration <= 0.0 || w <= PAD_X * 2.0 {
                        st.dragging = None;
                        return;
                    }
                    let target = st.hit_test_handle(x, w).unwrap_or(DragTarget::Playhead);
                    st.dragging = Some(target);

                    if target == DragTarget::Playhead {
                        st.pending_drag_snapshot = None;
                        let t = st.x_to_time(x, w);
                        st.position = t;
                        (target, Some(t), None)
                    } else {
                        st.pending_drag_snapshot = Some((st.start, st.end));
                        (target, None, Some((st.start, st.end)))
                    }
                };
                area_clone.queue_draw();
                if target == DragTarget::Playhead {
                    if let Some(t) = seek_pos {
                        *last_seek_at.borrow_mut() = Some(Instant::now());
                        on_seek(t, true);
                    }
                } else if let Some((s, e)) = range_opt {
                    on_range_changed(s, e);
                }
            });
        }

        {
            let state = Rc::clone(&state);
            let area_weak = area.downgrade();
            let drag_origin_x = Rc::clone(&drag_origin_x);
            let last_seek_at = Rc::clone(&last_seek_at);
            let pending_seek = Rc::clone(&pending_seek);
            let on_seek = Rc::clone(&on_seek);
            let on_range_changed = Rc::clone(&on_range_changed);
            drag.connect_drag_update(move |_, offset_x, _| {
                let Some(area_clone) = area_weak.upgrade() else {
                    return;
                };
                let x = *drag_origin_x.borrow() + offset_x;
                let w = f64::from(area_clone.width());
                let action = {
                    let mut st = state.borrow_mut();
                    if st.duration <= 0.0 || w <= PAD_X * 2.0 {
                        return;
                    }
                    let t = st.x_to_time(x, w);
                    match st.dragging {
                        Some(DragTarget::Start) => {
                            let max_start = (st.end - MIN_RANGE_GAP_SECS).max(0.0);
                            let next = t.clamp(0.0, max_start);
                            if (next - st.start).abs() < 1e-4 {
                                None
                            } else {
                                if let Some(snap) = st.pending_drag_snapshot.take() {
                                    st.undo.push(snap);
                                }
                                st.start = next;
                                Some((None, Some((st.start, st.end))))
                            }
                        }
                        Some(DragTarget::End) => {
                            let min_end = (st.start + MIN_RANGE_GAP_SECS).min(st.duration);
                            let next = t.clamp(min_end, st.duration);
                            if (next - st.end).abs() < 1e-4 {
                                None
                            } else {
                                if let Some(snap) = st.pending_drag_snapshot.take() {
                                    st.undo.push(snap);
                                }
                                st.end = next;
                                Some((None, Some((st.start, st.end))))
                            }
                        }
                        Some(DragTarget::Playhead) => {
                            if (t - st.position).abs() < 1e-4 {
                                None
                            } else {
                                st.position = t;
                                Some((Some(t), None))
                            }
                        }
                        None => None,
                    }
                };
                let Some((seek_opt, range_opt)) = action else {
                    return;
                };
                area_clone.queue_draw();
                if let Some(t) = seek_opt {
                    let now = Instant::now();
                    let due = last_seek_at
                        .borrow()
                        .is_none_or(|prev| now.duration_since(prev) >= SEEK_THROTTLE_INTERVAL);
                    if due {
                        *last_seek_at.borrow_mut() = Some(now);
                        *pending_seek.borrow_mut() = None;
                        on_seek(t, false);
                    } else {
                        *pending_seek.borrow_mut() = Some(t);
                    }
                }
                if let Some((s, e)) = range_opt {
                    on_range_changed(s, e);
                }
            });
        }

        {
            let state = Rc::clone(&state);
            let area_weak = area.downgrade();
            let pending_seek = Rc::clone(&pending_seek);
            let on_seek = Rc::clone(&on_seek);
            drag.connect_drag_end(move |_, _, _| {
                let was_playhead = state.borrow().dragging == Some(DragTarget::Playhead);
                let final_pos = state.borrow().position;
                {
                    let mut st = state.borrow_mut();
                    st.dragging = None;
                    st.pending_drag_snapshot = None;
                }
                let pending = pending_seek.borrow_mut().take();
                if let Some(t) = pending {
                    on_seek(t, true);
                } else if was_playhead {
                    on_seek(final_pos, true);
                }
                if let Some(area_clone) = area_weak.upgrade() {
                    area_clone.queue_draw();
                }
            });
        }

        {
            let state = Rc::clone(&state);
            let area_weak = area.downgrade();
            let pending_seek = Rc::clone(&pending_seek);
            drag.connect_cancel(move |_, _| {
                let mut st = state.borrow_mut();
                st.dragging = None;
                st.pending_drag_snapshot = None;
                drop(st);
                *pending_seek.borrow_mut() = None;
                if let Some(area_clone) = area_weak.upgrade() {
                    area_clone.queue_draw();
                }
            });
        }

        area.add_controller(drag);

        Self { area, state }
    }

    pub fn widget(&self) -> &gtk4::DrawingArea {
        &self.area
    }

    pub fn set_duration(&self, duration: f64) {
        let dur = sanitize_duration(duration);
        let changed = {
            let mut st = self.state.borrow_mut();
            if (dur - st.duration).abs() < 1e-4 {
                false
            } else {
                let was_full = (st.end - st.duration).abs() < 0.05 || st.end <= 0.0;
                st.duration = dur;
                if was_full || st.end > dur {
                    st.end = dur;
                }
                if st.start > st.end {
                    st.start = 0.0;
                }
                if st.position > dur {
                    st.position = dur;
                }
                true
            }
        };
        if changed {
            self.area.queue_draw();
        }
    }

    pub fn set_position(&self, position: f64) {
        let changed = {
            let mut st = self.state.borrow_mut();
            if st.dragging == Some(DragTarget::Playhead) {
                return;
            }
            let pos = if position.is_finite() {
                position.clamp(0.0, st.duration.max(0.0))
            } else {
                0.0
            };
            if (pos - st.position).abs() < 1e-4 {
                false
            } else {
                st.position = pos;
                true
            }
        };
        if changed {
            self.area.queue_draw();
        }
    }

    pub fn set_range_with_undo(&self, start: f64, end: f64) -> bool {
        let changed = {
            let mut st = self.state.borrow_mut();
            let dur = st.duration.max(0.0);
            let raw_s = if start.is_finite() { start } else { 0.0 };
            let raw_e = if end.is_finite() { end } else { dur };
            let s = raw_s.clamp(0.0, dur);
            let e = raw_e.clamp((s + MIN_RANGE_GAP_SECS).min(dur), dur);
            if (s - st.start).abs() < 1e-4 && (e - st.end).abs() < 1e-4 {
                false
            } else {
                let prev = (st.start, st.end);
                st.undo.push(prev);
                st.start = s;
                st.end = e;
                true
            }
        };
        if changed {
            self.area.queue_draw();
        }
        changed
    }

    pub fn undo_range(&self) -> Option<(f64, f64)> {
        let prev = {
            let mut st = self.state.borrow_mut();
            let (raw_s, raw_e) = st.undo.pop()?;
            let dur = st.duration.max(0.0);
            let s = raw_s.clamp(0.0, dur);
            let e = raw_e.clamp((s + MIN_RANGE_GAP_SECS).min(dur), dur);
            st.start = s;
            st.end = e;
            (s, e)
        };
        self.area.queue_draw();
        Some(prev)
    }

    pub fn can_undo(&self) -> bool {
        !self.state.borrow().undo.is_empty()
    }

    pub fn is_trimmed(&self) -> bool {
        let st = self.state.borrow();
        is_range_trimmed(st.start, st.end, st.duration)
    }

    pub fn range(&self) -> (f64, f64) {
        let st = self.state.borrow();
        (st.start, st.end)
    }

    pub fn duration(&self) -> f64 {
        self.state.borrow().duration
    }

    pub fn set_waveform(&self, peaks: Vec<f32>) {
        self.state.borrow_mut().waveform = peaks;
        self.area.queue_draw();
    }

    pub fn set_filmstrip_paths(&self, paths: &[PathBuf]) {
        let limit = paths.len().min(MAX_FILMSTRIP_FRAMES);
        let mut surfaces = Vec::with_capacity(limit);
        for path in paths.iter().take(limit) {
            if let Some(surface) = load_image_surface(path) {
                surfaces.push(surface);
            }
        }
        {
            let mut st = self.state.borrow_mut();
            st.filmstrip = surfaces;
            st.backdrop_cache = None;
        }
        self.area.queue_draw();
    }

    /// Düzenleyici kapanırken filmstrip, dalga formu ve önbellek yüzeylerini bellekten boşaltır.
    pub fn clear_media(&self) {
        let mut st = self.state.borrow_mut();
        st.waveform.clear();
        st.waveform.shrink_to_fit();
        st.filmstrip.clear();
        st.filmstrip.shrink_to_fit();
        st.backdrop_cache = None;
    }
}

fn load_image_surface(path: &std::path::Path) -> Option<cairo::ImageSurface> {
    let texture = gdk::Texture::from_filename(path).ok()?;
    let w = texture.width();
    let h = texture.height();
    if w <= 0 || h <= 0 || w > MAX_FRAME_DIM || h > MAX_FRAME_DIM {
        return None;
    }
    let stride = cairo::Format::ARgb32.stride_for_width(w as u32).ok()?;
    let byte_len = (stride as usize).checked_mul(h as usize)?;
    let mut buf = vec![0u8; byte_len];
    texture.download(&mut buf, stride as usize);
    cairo::ImageSurface::create_for_data(buf, cairo::Format::ARgb32, w, h, stride).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with(duration: f64, start: f64, end: f64) -> TimelineState {
        TimelineState {
            duration: sanitize_duration(duration),
            position: 0.0,
            start,
            end,
            dragging: None,
            hover: HoverTarget::None,
            undo: TrimUndoStack::new(),
            pending_drag_snapshot: None,
            waveform: Vec::new(),
            filmstrip: Vec::new(),
            backdrop_cache: None,
        }
    }

    #[test]
    fn timeline_state_maps_time_and_coordinates_cleanly() {
        let st = state_with(120.0, 10.0, 90.0);

        let width = 620.0; // usable = 600.0
        assert!((st.time_to_x(0.0, width) - PAD_X).abs() < 1e-6);
        assert!((st.time_to_x(120.0, width) - (width - PAD_X)).abs() < 1e-6);
        assert!((st.time_to_x(60.0, width) - 310.0).abs() < 1e-6);

        assert!((st.x_to_time(PAD_X, width) - 0.0).abs() < 1e-6);
        assert!((st.x_to_time(310.0, width) - 60.0).abs() < 1e-6);
        assert!((st.x_to_time(999.0, width) - 120.0).abs() < 1e-6);

        let sx = st.time_to_x(10.0, width);
        let ex = st.time_to_x(90.0, width);
        assert_eq!(st.hit_test_handle(sx + 2.0, width), Some(DragTarget::Start));
        assert_eq!(st.hit_test_handle(ex - 2.0, width), Some(DragTarget::End));
        assert_eq!(st.hit_test_handle(310.0, width), None);
    }

    #[test]
    fn timeline_state_handles_zero_duration_non_finite_and_narrow_width() {
        let zero = state_with(0.0, 0.0, 0.0);
        assert_eq!(zero.time_to_x(5.0, 400.0), PAD_X);
        assert_eq!(zero.x_to_time(200.0, 400.0), 0.0);
        assert_eq!(zero.hit_test_handle(PAD_X, 400.0), None);

        let nan_dur = state_with(f64::NAN, 0.0, 0.0);
        assert_eq!(nan_dur.duration, 0.0);
        let inf_dur = state_with(f64::INFINITY, 0.0, 0.0);
        assert_eq!(inf_dur.duration, 0.0);

        let normal = state_with(60.0, 0.0, 60.0);
        assert_eq!(normal.time_to_x(f64::NAN, 400.0), PAD_X);
        assert_eq!(normal.x_to_time(f64::NAN, 400.0), 0.0);
        // Çok dar pencere (width <= 2*PAD_X) tutamaç yakalamamalı
        assert_eq!(normal.hit_test_handle(10.0, 16.0), None);
    }

    #[test]
    fn overlapping_handles_allow_dragging_end_rightward() {
        let st = state_with(60.0, 0.0, 0.0);
        let sx = st.time_to_x(0.0, 620.0);
        assert_eq!(st.hit_test_handle(sx + 4.0, 620.0), Some(DragTarget::End));
        assert_eq!(st.hit_test_handle(sx - 4.0, 620.0), Some(DragTarget::Start));
    }

    #[test]
    fn trim_undo_stack_deduplicates_and_caps_at_16() {
        let mut stack = TrimUndoStack::new();
        assert!(stack.is_empty());
        assert_eq!(stack.pop(), None);

        stack.push((0.0, 60.0));
        stack.push((0.0, 60.0)); // duplicate ignored
        stack.push((f64::NAN, 60.0)); // invalid ignored
        assert_eq!(stack.len(), 1);

        for i in 1..=20 {
            stack.push((f64::from(i), 60.0));
        }
        assert_eq!(stack.len(), MAX_TRIM_UNDO_STEPS);
        assert_eq!(stack.pop(), Some((20.0, 60.0)));
        // Oldest entries (0..=4) were evicted; last remaining should be 5.0
        let mut last = None;
        while let Some(v) = stack.pop() {
            last = Some(v);
        }
        assert_eq!(last, Some((5.0, 60.0)));
    }

    #[test]
    fn is_range_trimmed_detects_active_trim() {
        assert!(!is_range_trimmed(0.0, 60.0, 60.0));
        assert!(!is_range_trimmed(0.04, 59.96, 60.0));
        assert!(is_range_trimmed(0.5, 60.0, 60.0));
        assert!(is_range_trimmed(0.0, 59.0, 60.0));
        assert!(!is_range_trimmed(0.0, 0.0, 0.0));
    }
}
