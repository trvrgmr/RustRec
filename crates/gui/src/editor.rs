use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use rustrec_core::{AppConfig, ClipMetadata};
use rustrec_media::{
    capture_frame_png, cleanup_stale_discord_exports, discord_temp_dir, effective_output_duration,
    export_audio_only, export_for_discord, export_gif, extract_editable_track_waveforms,
    extract_filmstrip_frames, extract_waveform_peaks, filmstrip_cache_dir,
    prepare_one_off_discord_output, remove_one_off_discord_export, rename_clip,
    suggest_export_path, suggest_trimmed_output_path, trim_video, update_clip_metadata,
    waveform_cache_dir, AspectCrop, AudioChannelMix, AudioExportMode, AudioMuteRange,
    AudioOnlyExportRequest, AudioOnlyFormat, CutRange, DiscordExportRequest, ExportContainer,
    ExportFps, ExportQuality, ExportResolution, GifExportRequest, TrimMode, TrimRequest,
    VideoEditOptions, DEFAULT_DISCORD_TEMP_MAX_AGE, DEFAULT_FILMSTRIP_FRAMES,
    DEFAULT_WAVEFORM_BUCKETS,
};

use crate::filter::{clip_display_title, format_size};
use crate::gallery::{open_with_mpv, reveal_in_file_manager};
use crate::mpv_ffi::{should_pause_at_trim_end, MpvPlayer};
use crate::timeline::{cut_skip_target, TrackWaveform, TrimTimeline};

pub const EDITOR_CSS: &str = include_str!("editor.css");

static NEXT_EDITOR_TOKEN: AtomicU64 = AtomicU64::new(1);

type GlUpdateTarget = (glib::WeakRef<gtk4::GLArea>, Weak<RefCell<Option<MpvPlayer>>>);
type MediaReadyTarget = (glib::WeakRef<gtk4::DrawingArea>, TrimTimeline);

thread_local! {
    static EDITOR_CSS_LOADED: Cell<bool> = const { Cell::new(false) };
    static GL_UPDATE_TARGETS: RefCell<HashMap<u64, GlUpdateTarget>> = RefCell::new(HashMap::new());
    static MEDIA_READY_TARGETS: RefCell<HashMap<u64, MediaReadyTarget>> = RefCell::new(HashMap::new());
}

fn ensure_editor_css_loaded() {
    EDITOR_CSS_LOADED.with(|loaded| {
        if loaded.get() {
            return;
        }
        if let Some(display) = gdk::Display::default() {
            let provider = gtk4::CssProvider::new();
            provider.load_from_string(EDITOR_CSS);
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
            );
            loaded.set(true);
        }
    });
}

fn dispatch_gl_update(token: u64) {
    let target = GL_UPDATE_TARGETS.with(|map| map.borrow().get(&token).cloned());
    let Some((area_weak, player_weak)) = target else {
        return;
    };
    let (Some(area), Some(player_cell)) = (area_weak.upgrade(), player_weak.upgrade()) else {
        GL_UPDATE_TARGETS.with(|map| {
            map.borrow_mut().remove(&token);
        });
        return;
    };
    if area.root().is_none() {
        GL_UPDATE_TARGETS.with(|map| {
            map.borrow_mut().remove(&token);
        });
        return;
    }
    let needs_frame = {
        let Ok(borrow) = player_cell.try_borrow() else {
            glib::idle_add_once(move || {
                dispatch_gl_update(token);
            });
            return;
        };
        if let Some(player) = borrow.as_ref() {
            player.ack_render_wake();
            player.update_needs_frame()
        } else {
            false
        }
    };
    if needs_frame {
        area.queue_render();
    }
}

fn deliver_timeline_media(
    token: u64,
    peaks: Vec<f32>,
    track_waveforms: Vec<TrackWaveform>,
    frames: Vec<PathBuf>,
) {
    let entry = MEDIA_READY_TARGETS.with(|map| map.borrow_mut().remove(&token));
    let Some((area_weak, timeline)) = entry else {
        return;
    };
    let Some(area) = area_weak.upgrade() else {
        return;
    };
    if area.root().is_none() {
        return;
    }
    if !peaks.is_empty() {
        timeline.set_waveform(peaks);
    }
    if track_waveforms.len() >= 2 {
        timeline.set_track_waveforms(track_waveforms);
    }
    if !frames.is_empty() {
        timeline.set_filmstrip_paths(&frames);
    }
}

fn audio_track_label(
    clip: &ClipMetadata,
    stream_idx: usize,
    vec_idx: usize,
    total_editable: usize,
) -> String {
    clip.audio_streams
        .get(stream_idx)
        .and_then(|s| s.title.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| match (total_editable, vec_idx) {
            (2, 0) => "Oyun / Masaüstü".to_string(),
            (2, 1) => "Mikrofon".to_string(),
            (3, 0) => "Oyun / Masaüstü".to_string(),
            (3, 1) => "Sohbet / Uygulama".to_string(),
            (3, 2) => "Mikrofon".to_string(),
            _ => format!("Kanal {}", vec_idx + 1),
        })
}

fn detect_mic_stream_index(clip: &ClipMetadata, editable_indices: &[usize]) -> Option<usize> {
    for &idx in editable_indices {
        if let Some(title) = clip.audio_streams.get(idx).and_then(|s| s.title.as_deref()) {
            let lower = title.to_lowercase();
            if lower.contains("mikrofon") || lower.contains("mic") {
                return Some(idx);
            }
        }
    }
    if editable_indices.len() >= 2 {
        editable_indices.last().copied()
    } else {
        None
    }
}

fn is_inside_popover(widget: &gtk4::Widget) -> bool {
    let mut cur = Some(widget.clone());
    while let Some(w) = cur {
        if w.is::<gtk4::Popover>() {
            return true;
        }
        cur = w.parent();
    }
    false
}

enum ExportKind {
    LibraryTrim,
    OneOffDiscord,
    ExternalSave,
}

enum ExportMsg {
    Progress(f64),
    Done {
        kind: ExportKind,
        label: String,
        path: PathBuf,
    },
    Cancelled,
    Failed(String),
}

type ExportJob = Box<dyn FnOnce(Arc<AtomicBool>, mpsc::Sender<ExportMsg>) + Send>;
type ExportLauncher = Rc<dyn Fn(String, ExportJob)>;

const SPEED_VALUES: [f64; 5] = [0.5, 0.75, 1.0, 1.5, 2.0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportPreset {
    StandardMp4,
    Shorts9x16,
    Gif,
    Audio,
    WebM,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct RectF {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

/// Video çerçevesi içinde (letterbox/pillarbox dikkate alarak) aktif kadraj rehber dikdörtgenini hesaplar.
fn crop_guide_rect(
    view_w: f64,
    view_h: f64,
    src_w: u32,
    src_h: u32,
    crop: AspectCrop,
) -> Option<(RectF, RectF)> {
    if crop == AspectCrop::Original
        || !view_w.is_finite()
        || !view_h.is_finite()
        || view_w <= 2.0
        || view_h <= 2.0
    {
        return None;
    }
    let src_aspect = if src_w > 0 && src_h > 0 {
        f64::from(src_w) / f64::from(src_h)
    } else {
        16.0 / 9.0
    };
    let view_aspect = view_w / view_h;
    let (vid_w, vid_h) = if view_aspect > src_aspect {
        (view_h * src_aspect, view_h)
    } else {
        (view_w, view_w / src_aspect)
    };
    let vid_x = (view_w - vid_w) * 0.5;
    let vid_y = (view_h - vid_h) * 0.5;
    let video_rect = RectF {
        x: vid_x,
        y: vid_y,
        w: vid_w,
        h: vid_h,
    };

    let target_aspect = match crop {
        AspectCrop::Original => return None,
        AspectCrop::Portrait9x16 => 9.0 / 16.0,
        AspectCrop::Square1x1 => 1.0,
    };
    let (crop_w, crop_h) = if vid_w / vid_h > target_aspect {
        (vid_h * target_aspect, vid_h)
    } else {
        (vid_w, vid_w / target_aspect)
    };
    let crop_rect = RectF {
        x: vid_x + (vid_w - crop_w) * 0.5,
        y: vid_y + (vid_h - crop_h) * 0.5,
        w: crop_w,
        h: crop_h,
    };
    Some((video_rect, crop_rect))
}

fn speed_index_for_value(speed: f64) -> usize {
    SPEED_VALUES
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| ((*a - speed).abs()).total_cmp(&((*b - speed).abs())))
        .map(|(i, _)| i)
        .unwrap_or(2)
}

fn format_speed_label(speed: f64) -> String {
    if (speed - 0.75).abs() < 0.01 {
        "0.75×".to_string()
    } else if (speed - 1.5).abs() < 0.01 {
        "1.5×".to_string()
    } else if (speed - 0.5).abs() < 0.01 {
        "0.5×".to_string()
    } else if (speed - 2.0).abs() < 0.01 {
        "2×".to_string()
    } else {
        "1×".to_string()
    }
}

#[allow(clippy::too_many_arguments)]
fn format_export_summary(
    start_secs: f64,
    end_secs: f64,
    speed: f64,
    crop: AspectCrop,
    fade_secs: f64,
    normalize_audio: bool,
    include_crop: bool,
    cut_ranges: &[CutRange],
    mute_count: usize,
) -> String {
    let edit_probe = VideoEditOptions {
        speed,
        cut_ranges: cut_ranges.to_vec(),
        ..VideoEditOptions::default()
    };
    let raw_kept = effective_output_duration(
        start_secs,
        end_secs,
        &VideoEditOptions {
            cut_ranges: cut_ranges.to_vec(),
            ..VideoEditOptions::default()
        },
    );
    let safe_speed = if speed.is_finite() {
        speed.clamp(0.5, 2.0)
    } else {
        1.0
    };
    let out_dur = effective_output_duration(start_secs, end_secs, &edit_probe);
    let mut parts = vec![if (safe_speed - 1.0).abs() > 0.01 {
        format!(
            "Aralık: {} – {} ({raw_kept:.1} sn → {out_dur:.1} sn)",
            format_editor_time(start_secs),
            format_editor_time(end_secs)
        )
    } else {
        format!(
            "Aralık: {} – {} ({raw_kept:.1} sn)",
            format_editor_time(start_secs),
            format_editor_time(end_secs)
        )
    }];
    if !cut_ranges.is_empty() {
        parts.push(format!("{} kesit", cut_ranges.len()));
    }
    if mute_count > 0 {
        parts.push(format!("{mute_count} susturma"));
    }
    if (safe_speed - 1.0).abs() > 0.01 {
        parts.push(format_speed_label(safe_speed));
    }
    if include_crop {
        match crop {
            AspectCrop::Original => {}
            AspectCrop::Portrait9x16 => parts.push("9:16".to_string()),
            AspectCrop::Square1x1 => parts.push("1:1".to_string()),
        }
    }
    if fade_secs > 0.05 {
        if (fade_secs - fade_secs.round()).abs() < 0.05 {
            parts.push(format!("Geçiş {:.0} sn", fade_secs.round()));
        } else {
            parts.push(format!("Geçiş {fade_secs:.1} sn"));
        }
    }
    if normalize_audio {
        parts.push("Ses Dengele".to_string());
    }
    parts.join(" · ")
}

fn make_seg_pills<T: Copy + PartialEq + 'static>(
    options: &[(T, &str)],
    initial: T,
    on_change: Rc<dyn Fn(T)>,
) -> (gtk4::Box, Vec<(T, gtk4::ToggleButton)>) {
    let seg_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(2)
        .css_classes(["editor-seg-box"])
        .valign(gtk4::Align::Center)
        .build();
    let mut group_head: Option<gtk4::ToggleButton> = None;
    let mut buttons = Vec::with_capacity(options.len());
    for &(val, label) in options {
        let btn = gtk4::ToggleButton::builder()
            .label(label)
            .css_classes(["editor-seg-btn"])
            .active(val == initial)
            .build();
        if let Some(ref head) = group_head {
            btn.set_group(Some(head));
        } else {
            group_head = Some(btn.clone());
        }
        let cb = Rc::clone(&on_change);
        btn.connect_toggled(move |b| {
            if b.is_active() {
                cb(val);
            }
        });
        seg_box.append(&btn);
        buttons.push((val, btn));
    }
    (seg_box, buttons)
}

pub fn build_editor_view(
    clip: &ClipMetadata,
    config: &AppConfig,
    on_back: Rc<dyn Fn()>,
    on_exported: Rc<dyn Fn(String, PathBuf)>,
    on_clip_updated: Rc<dyn Fn(ClipMetadata)>,
    on_delete: Rc<dyn Fn(ClipMetadata)>,
    on_error: Rc<dyn Fn(String)>,
) -> adw::ToolbarView {
    ensure_editor_css_loaded();

    // Eski tek kullanımlık Discord geçici dosyalarını arka planda temizle
    {
        let stale_root = discord_temp_dir(config);
        thread::spawn(move || {
            cleanup_stale_discord_exports(&stale_root, DEFAULT_DISCORD_TEMP_MAX_AGE);
        });
    }

    let gl_token = NEXT_EDITOR_TOKEN.fetch_add(1, Ordering::Relaxed);
    let media_token = NEXT_EDITOR_TOKEN.fetch_add(1, Ordering::Relaxed);
    let closed_flag = Rc::new(Cell::new(false));
    let bg_cancel = Arc::new(AtomicBool::new(false));

    let player_cell: Rc<RefCell<Option<MpvPlayer>>> = Rc::new(RefCell::new(MpvPlayer::new().ok()));
    let audio_count = clip.audio_streams.len();
    let editable_indices = rustrec_media::editable_audio_indices(&clip.audio_streams);
    let mic_stream_index = detect_mic_stream_index(clip, &editable_indices);
    let clip_state: Rc<RefCell<ClipMetadata>> = Rc::new(RefCell::new(clip.clone()));
    let edit_state: Rc<RefCell<VideoEditOptions>> = Rc::new(RefCell::new(VideoEditOptions::default()));
    let mixer_state: Rc<RefCell<Vec<AudioChannelMix>>> = Rc::new(RefCell::new(
        editable_indices
            .iter()
            .map(|&stream_idx| AudioChannelMix {
                stream_index: stream_idx,
                volume: 1.0,
                muted: false,
            })
            .collect(),
    ));

    let view = adw::ToolbarView::new();
    view.add_css_class("editor-root");

    // Minimal ince üst pencere çubuğu (CSD pencere kontrolleri için)
    let window_bar = adw::HeaderBar::builder()
        .show_title(false)
        .css_classes(["flat", "editor-window-bar"])
        .build();
    view.add_top_bar(&window_bar);

    // Ana 2 sütunlu yerleşim: Sol (~%74) video + zaman çizelgesi | Sağ (296px) eylemler + detaylar
    let root_columns = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .hexpand(true)
        .vexpand(true)
        .css_classes(["editor-layout"])
        .build();

    // =========================================================================
    // SOL SÜTUN: Video Önizleme + Alt Zaman Çizelgesi Güvertesi
    // =========================================================================
    let left_col = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .hexpand(true)
        .vexpand(true)
        .css_classes(["editor-left-col"])
        .build();

    let stage_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .hexpand(true)
        .vexpand(true)
        .css_classes(["editor-stage"])
        .build();

    let play_pause_btn = gtk4::Button::builder()
        .icon_name("media-playback-pause-symbolic")
        .tooltip_text("Oynat / Duraklat")
        .css_classes(["editor-ctrl-btn"])
        .build();

    // Kadraj önizleme kılavuzu (9:16 / 1:1 seçiliyken etkileşimsiz overlay)
    let crop_guide_area = gtk4::DrawingArea::builder()
        .hexpand(true)
        .vexpand(true)
        .visible(false)
        .build();
    crop_guide_area.set_can_target(false);
    crop_guide_area.set_focusable(false);
    {
        let edit_state = Rc::clone(&edit_state);
        let clip_state = Rc::clone(&clip_state);
        crop_guide_area.set_draw_func(move |_, cr, width, height| {
            let crop = edit_state.borrow().aspect_crop;
            let (src_w, src_h) = {
                let c = clip_state.borrow();
                (c.width, c.height)
            };
            let Some((vid, guide)) =
                crop_guide_rect(f64::from(width), f64::from(height), src_w, src_h, crop)
            else {
                return;
            };

            // Kırpılacak dış yan/üst-alt bölgeleri hafifçe karart
            cr.set_source_rgba(0.03, 0.04, 0.06, 0.56);
            if guide.x > vid.x {
                cr.rectangle(vid.x, vid.y, guide.x - vid.x, vid.h);
            }
            if guide.x + guide.w < vid.x + vid.w {
                cr.rectangle(
                    guide.x + guide.w,
                    vid.y,
                    (vid.x + vid.w) - (guide.x + guide.w),
                    vid.h,
                );
            }
            if guide.y > vid.y {
                cr.rectangle(guide.x, vid.y, guide.w, guide.y - vid.y);
            }
            if guide.y + guide.h < vid.y + vid.h {
                cr.rectangle(
                    guide.x,
                    guide.y + guide.h,
                    guide.w,
                    (vid.y + vid.h) - (guide.y + guide.h),
                );
            }
            let _ = cr.fill();

            // İnce #2dd4bf seçim çerçevesi
            cr.set_source_rgba(0.176, 0.831, 0.749, 0.85);
            cr.set_line_width(1.5);
            cr.rectangle(guide.x + 0.75, guide.y + 0.75, (guide.w - 1.5).max(1.0), (guide.h - 1.5).max(1.0));
            let _ = cr.stroke();
        });
    }

    let gl_area_opt: Option<gtk4::GLArea> = if player_cell.borrow().is_some() {
        let gl_area = gtk4::GLArea::builder()
            .hexpand(true)
            .vexpand(true)
            .auto_render(false)
            .css_classes(["editor-viewport"])
            .build();

        {
            let player_cell = Rc::clone(&player_cell);
            let clip_state = Rc::clone(&clip_state);
            let mixer_state = Rc::clone(&mixer_state);
            gl_area.connect_realize(move |area| {
                area.make_current();
                if area.error().is_some() {
                    return;
                }
                GL_UPDATE_TARGETS.with(|map| {
                    map.borrow_mut()
                        .insert(gl_token, (area.downgrade(), Rc::downgrade(&player_cell)));
                });
                if let Some(player) = player_cell.borrow_mut().as_mut() {
                    let wake_res = player.init_gl(move || {
                        glib::idle_add_once(move || {
                            dispatch_gl_update(gl_token);
                        });
                    });
                    match wake_res {
                        Ok(()) => {
                            let path = clip_state.borrow().file_path.clone();
                            let mixes = mixer_state.borrow().clone();
                            player.load_file(&path, &mixes);
                            player.set_volume(80.0);
                        }
                        Err(err) => {
                            GL_UPDATE_TARGETS.with(|map| {
                                map.borrow_mut().remove(&gl_token);
                            });
                            tracing::warn!(error = %err, "libmpv GL başlatılamadı");
                        }
                    }
                }
            });
        }

        {
            let player_cell = Rc::clone(&player_cell);
            gl_area.connect_render(move |area, _| {
                let scale = area.scale_factor();
                let w = area.width() * scale;
                let h = area.height() * scale;
                if let Some(player) = player_cell.borrow().as_ref() {
                    player.render_to_current_fbo(w, h);
                }
                glib::Propagation::Stop
            });
        }

        {
            let player_cell = Rc::clone(&player_cell);
            gl_area.connect_unrealize(move |area| {
                GL_UPDATE_TARGETS.with(|map| {
                    map.borrow_mut().remove(&gl_token);
                });
                area.make_current();
                if let Some(player) = player_cell.borrow_mut().as_mut() {
                    player.shutdown_gl();
                }
            });
        }

        let video_overlay = gtk4::Overlay::builder()
            .hexpand(true)
            .vexpand(true)
            .child(&gl_area)
            .build();
        video_overlay.add_overlay(&crop_guide_area);
        stage_box.append(&video_overlay);
        Some(gl_area)
    } else {
        let fallback = adw::StatusPage::builder()
            .icon_name("video-x-generic-symbolic")
            .title("Gömülü oynatıcı başlatılamadı")
            .description("Sağ paneldeki butonla harici mpv üzerinden oynatabilir, kırpma ve Discord dışa aktarma işlemlerini burada kullanabilirsiniz.")
            .vexpand(true)
            .build();
        stage_box.append(&fallback);
        None
    };

    left_col.append(&stage_box);

    // --- Alt Zaman Çizelgesi Güvertesi (#16191f) ---
    let timeline_deck = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(10)
        .css_classes(["editor-timeline-deck"])
        .build();

    // Zaman göstergesi etiketleri (sağa yaslı: `0:45 / 2:00`)
    let cur_time_lbl = gtk4::Label::builder()
        .label("0:00")
        .css_classes(["editor-time-current", "tabular-nums"])
        .build();
    let slash_lbl = gtk4::Label::builder()
        .label(" / ")
        .css_classes(["editor-time-total"])
        .build();
    let total_time_lbl = gtk4::Label::builder()
        .label(format_editor_time(clip.duration_secs))
        .css_classes(["editor-time-total", "tabular-nums"])
        .build();
    let time_readout_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .valign(gtk4::Align::Center)
        .build();
    time_readout_box.append(&cur_time_lbl);
    time_readout_box.append(&slash_lbl);
    time_readout_box.append(&total_time_lbl);

    let range_pill_lbl = gtk4::Label::builder()
        .label(format_range_summary(0.0, clip.duration_secs, &[]))
        .valign(gtk4::Align::Center)
        .css_classes(["editor-range-pill"])
        .build();

    let cut_btn = gtk4::Button::builder()
        .label("Kesit Başlat")
        .tooltip_text("Orta bölümü çıkarmak için kesit başlat / bitir (B)")
        .valign(gtk4::Align::Center)
        .css_classes(["editor-cut-btn"])
        .build();

    let undo_btn = gtk4::Button::builder()
        .label("Geri Al")
        .tooltip_text("Son kırpma değişikliğini geri al (Ctrl+Z)")
        .valign(gtk4::Align::Center)
        .visible(false)
        .css_classes(["editor-subtle-btn"])
        .build();
    let reset_btn = gtk4::Button::builder()
        .label("Sıfırla")
        .tooltip_text("Kırpma aralığını tam klibe sıfırla")
        .valign(gtk4::Align::Center)
        .visible(false)
        .css_classes(["editor-subtle-btn"])
        .build();

    let timeline_cell: Rc<RefCell<Option<TrimTimeline>>> = Rc::new(RefCell::new(None));
    let sync_range_ui: Rc<dyn Fn(f64, f64)> = {
        let range_lbl_update = range_pill_lbl.clone();
        let undo_btn = undo_btn.clone();
        let reset_btn = reset_btn.clone();
        let timeline_cell = Rc::clone(&timeline_cell);
        let player_cell = Rc::clone(&player_cell);
        let cur_time_lbl = cur_time_lbl.clone();
        let play_pause_btn = play_pause_btn.clone();
        Rc::new(move |s: f64, e: f64| {
            let cuts = timeline_cell
                .borrow()
                .as_ref()
                .map(|tl| tl.cut_ranges())
                .unwrap_or_default();
            range_lbl_update.set_label(&format_range_summary(s, e, &cuts));
            if let Some(tl) = timeline_cell.borrow().as_ref() {
                undo_btn.set_visible(tl.can_undo());
                reset_btn.set_visible(tl.is_trimmed());
            }
            if let Some(player) = player_cell.borrow().as_ref() {
                if should_pause_at_trim_end(player.time_pos(), player.is_paused(), e) {
                    player.set_pause(true);
                    player.seek_absolute(e);
                    if let Some(tl) = timeline_cell.borrow().as_ref() {
                        tl.set_position(e);
                    }
                    cur_time_lbl.set_label(&format_editor_time(e));
                    play_pause_btn.set_icon_name("media-playback-start-symbolic");
                }
            }
        })
    };

    let timeline_seek_player = Rc::clone(&player_cell);
    let cur_time_seek = cur_time_lbl.clone();
    let on_seek: Rc<dyn Fn(f64, bool)> = Rc::new(move |secs: f64, exact: bool| {
        cur_time_seek.set_label(&format_editor_time(secs));
        if let Some(player) = timeline_seek_player.borrow().as_ref() {
            if exact {
                player.seek_absolute(secs);
            } else {
                player.seek_fast(secs);
            }
        }
    });

    let on_range_changed = Rc::clone(&sync_range_ui);
    let timeline = TrimTimeline::new(clip.duration_secs, on_seek, on_range_changed);
    *timeline_cell.borrow_mut() = Some(timeline.clone());

    // Kırpma sınırlarına uyan ortak oynat/duraklat yardımcısı (A-B döngü yok)
    let toggle_play: Rc<dyn Fn()> = {
        let player_cell = Rc::clone(&player_cell);
        let timeline = timeline.clone();
        let play_pause_btn = play_pause_btn.clone();
        let cur_time_lbl = cur_time_lbl.clone();
        Rc::new(move || {
            if let Some(player) = player_cell.borrow().as_ref() {
                let (ts, te) = timeline.range();
                let paused = player.toggle_pause_in_range(ts, te);
                let pos = player.time_pos();
                timeline.set_position(pos);
                cur_time_lbl.set_label(&format_editor_time(pos));
                play_pause_btn.set_icon_name(if paused {
                    "media-playback-start-symbolic"
                } else {
                    "media-playback-pause-symbolic"
                });
            }
        })
    };

    // Video alanına tıklayınca kırpma sınırlarına uyarak oynat/duraklat
    if let Some(gl_area) = gl_area_opt.as_ref() {
        let click = gtk4::GestureClick::new();
        let toggle_play = Rc::clone(&toggle_play);
        click.connect_released(move |_, n_press, _, _| {
            if n_press == 1 {
                toggle_play();
            }
        });
        gl_area.add_controller(click);
    }

    // Arka planda ses dalga formu ve filmstrip karelerini kısa gecikmeyle yükle
    // (libmpv ilk video karesini CPU çekişmesi olmadan anında çizer)
    {
        MEDIA_READY_TARGETS.with(|map| {
            map.borrow_mut()
                .insert(media_token, (timeline.widget().downgrade(), timeline.clone()));
        });
        let path_bg = clip.file_path.clone();
        let id_bg = clip.id.clone();
        let dur_bg = clip.duration_secs;
        let wf_cache = waveform_cache_dir(config);
        let fs_cache = filmstrip_cache_dir(config);
        let editable_bg = editable_indices.clone();
        let track_meta_bg: Vec<(usize, String, bool)> = editable_indices
            .iter()
            .enumerate()
            .map(|(vec_idx, &stream_idx)| {
                let label = audio_track_label(clip, stream_idx, vec_idx, editable_indices.len());
                let is_mic = mic_stream_index == Some(stream_idx);
                (stream_idx, label, is_mic)
            })
            .collect();
        let cancel_bg = Arc::clone(&bg_cancel);
        let closed_bg = Rc::clone(&closed_flag);
        glib::timeout_add_local_once(Duration::from_millis(200), move || {
            if closed_bg.get() || cancel_bg.load(Ordering::Relaxed) {
                return;
            }
            thread::spawn(move || {
                if cancel_bg.load(Ordering::Relaxed) {
                    return;
                }
                let peaks =
                    extract_waveform_peaks(&path_bg, &wf_cache, &id_bg, DEFAULT_WAVEFORM_BUCKETS)
                        .unwrap_or_default();
                if cancel_bg.load(Ordering::Relaxed) {
                    return;
                }
                let track_waveforms = if editable_bg.len() >= 2 {
                    let raw_tracks = extract_editable_track_waveforms(
                        &path_bg,
                        &wf_cache,
                        &id_bg,
                        &editable_bg,
                        DEFAULT_WAVEFORM_BUCKETS,
                    );
                    raw_tracks
                        .into_iter()
                        .map(|(s_idx, t_peaks)| {
                            let (label, is_mic) = track_meta_bg
                                .iter()
                                .find(|(i, _, _)| *i == s_idx)
                                .map(|(_, l, m)| (l.clone(), *m))
                                .unwrap_or_else(|| (format!("Kanal {}", s_idx + 1), false));
                            TrackWaveform {
                                stream_index: s_idx,
                                label,
                                peaks: t_peaks,
                                is_mic,
                            }
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                if cancel_bg.load(Ordering::Relaxed) {
                    return;
                }
                let frames = extract_filmstrip_frames(
                    &path_bg,
                    &fs_cache,
                    &id_bg,
                    dur_bg,
                    DEFAULT_FILMSTRIP_FRAMES,
                )
                .unwrap_or_default();
                if cancel_bg.load(Ordering::Relaxed) {
                    return;
                }
                glib::idle_add_once(move || {
                    deliver_timeline_media(media_token, peaks, track_waveforms, frames);
                });
            });
        });
    }

    // Kontroller satırı: Oynat/Duraklat | Ses | Hız | [ ] + aralık | ... | 0:45 / 2:00 | Tam Ekran
    let controls_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk4::Align::Center)
        .build();

    {
        let toggle_play = Rc::clone(&toggle_play);
        play_pause_btn.connect_clicked(move |_| {
            toggle_play();
        });
    }
    controls_row.append(&play_pause_btn);

    let muted_cell = Rc::new(Cell::new(false));
    let mute_btn = gtk4::Button::builder()
        .icon_name("audio-volume-high-symbolic")
        .tooltip_text("Sesi kapat / aç (M)")
        .css_classes(["editor-ctrl-btn"])
        .build();
    let vol_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 0.0, 100.0, 5.0);
    vol_scale.set_value(80.0);
    vol_scale.set_draw_value(false);
    vol_scale.set_width_request(80);
    vol_scale.set_valign(gtk4::Align::Center);
    vol_scale.set_tooltip_text(Some("Ana ses düzeyi"));
    vol_scale.add_css_class("editor-vol-scale");

    {
        let player_cell = Rc::clone(&player_cell);
        let muted_cell = Rc::clone(&muted_cell);
        let vol_scale_ref = vol_scale.clone();
        mute_btn.connect_clicked(move |btn| {
            let next_muted = !muted_cell.get();
            muted_cell.set(next_muted);
            if let Some(player) = player_cell.borrow().as_ref() {
                player.set_mute(next_muted);
            }
            btn.set_icon_name(volume_icon_name(vol_scale_ref.value(), next_muted));
        });
    }
    {
        let player_cell = Rc::clone(&player_cell);
        let muted_cell = Rc::clone(&muted_cell);
        let mute_btn_ref = mute_btn.clone();
        vol_scale.connect_value_changed(move |scale| {
            let val = scale.value();
            if val > 0.0 && muted_cell.get() {
                muted_cell.set(false);
                if let Some(player) = player_cell.borrow().as_ref() {
                    player.set_mute(false);
                }
            }
            if let Some(player) = player_cell.borrow().as_ref() {
                player.set_volume(val);
            }
            mute_btn_ref.set_icon_name(volume_icon_name(val, muted_cell.get()));
        });
    }
    controls_row.append(&mute_btn);
    controls_row.append(&vol_scale);

    // Oynatma hızı seçici (0.5× / 0.75× / 1× / 1.5× / 2×)
    let speed_model = gtk4::StringList::new(&["0.5×", "0.75×", "1×", "1.5×", "2×"]);
    let speed_dd = gtk4::DropDown::builder()
        .model(&speed_model)
        .selected(2)
        .tooltip_text("Oynatma ve dışa aktarma hızı")
        .valign(gtk4::Align::Center)
        .css_classes(["editor-speed-dd"])
        .build();
    let speed_syncing = Rc::new(Cell::new(false));
    let speed_pill_buttons: Rc<RefCell<Vec<(usize, gtk4::ToggleButton)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let apply_speed: Rc<dyn Fn(f64)> = {
        let player_cell = Rc::clone(&player_cell);
        let edit_state = Rc::clone(&edit_state);
        let speed_dd = speed_dd.clone();
        let speed_pill_buttons = Rc::clone(&speed_pill_buttons);
        let speed_syncing = Rc::clone(&speed_syncing);
        Rc::new(move |speed: f64| {
            if speed_syncing.get() {
                return;
            }
            speed_syncing.set(true);
            let clamped = if speed.is_finite() {
                speed.clamp(0.5, 2.0)
            } else {
                1.0
            };
            let idx = speed_index_for_value(clamped);
            edit_state.borrow_mut().speed = SPEED_VALUES[idx];
            if let Some(player) = player_cell.borrow().as_ref() {
                player.set_speed(SPEED_VALUES[idx]);
            }
            if speed_dd.selected() as usize != idx {
                speed_dd.set_selected(idx as u32);
            }
            for (btn_idx, btn) in speed_pill_buttons.borrow().iter() {
                let want = *btn_idx == idx;
                if btn.is_active() != want {
                    btn.set_active(want);
                }
            }
            speed_syncing.set(false);
        })
    };
    {
        let apply_speed = Rc::clone(&apply_speed);
        speed_dd.connect_selected_notify(move |dd| {
            let speed = SPEED_VALUES
                .get(dd.selected() as usize)
                .copied()
                .unwrap_or(1.0);
            apply_speed(speed);
        });
    }
    controls_row.append(&speed_dd);

    // Hızlı kırpma işaretçileri `[` ve `]` + aralık rozeti + ince Geri Al / Sıfırla
    let set_in_btn = gtk4::Button::builder()
        .label("[")
        .tooltip_text("Başlangıcı bu ana ayarla (I)")
        .css_classes(["editor-marker-btn"])
        .build();
    let set_out_btn = gtk4::Button::builder()
        .label("]")
        .tooltip_text("Bitişi bu ana ayarla (O)")
        .css_classes(["editor-marker-btn"])
        .build();

    let do_undo_trim: Rc<dyn Fn()> = {
        let timeline_undo = timeline.clone();
        let sync_range_ui = Rc::clone(&sync_range_ui);
        Rc::new(move || {
            if let Some((s, e)) = timeline_undo.undo_range() {
                sync_range_ui(s, e);
            }
        })
    };

    {
        let player_cell = Rc::clone(&player_cell);
        let timeline_in = timeline.clone();
        let sync_range_ui = Rc::clone(&sync_range_ui);
        set_in_btn.connect_clicked(move |_| {
            let pos = player_cell
                .borrow()
                .as_ref()
                .map(|p| p.time_pos())
                .unwrap_or(0.0);
            let (_, e) = timeline_in.range();
            timeline_in.set_range_with_undo(pos, e);
            let (s, e) = timeline_in.range();
            sync_range_ui(s, e);
        });
    }
    {
        let player_cell = Rc::clone(&player_cell);
        let timeline_out = timeline.clone();
        let sync_range_ui = Rc::clone(&sync_range_ui);
        set_out_btn.connect_clicked(move |_| {
            let pos = player_cell
                .borrow()
                .as_ref()
                .map(|p| p.time_pos())
                .unwrap_or_else(|| timeline_out.duration());
            let (s, _) = timeline_out.range();
            timeline_out.set_range_with_undo(s, pos);
            let (s, e) = timeline_out.range();
            sync_range_ui(s, e);
        });
    }
    {
        let do_undo_trim = Rc::clone(&do_undo_trim);
        undo_btn.connect_clicked(move |_| {
            do_undo_trim();
        });
    }
    {
        let timeline_reset = timeline.clone();
        let sync_range_ui = Rc::clone(&sync_range_ui);
        reset_btn.connect_clicked(move |_| {
            let dur = timeline_reset.duration();
            timeline_reset.set_range_with_undo(0.0, dur);
            let (s, e) = timeline_reset.range();
            sync_range_ui(s, e);
        });
    }

    controls_row.append(&set_in_btn);
    controls_row.append(&set_out_btn);
    controls_row.append(&cut_btn);
    controls_row.append(&range_pill_lbl);
    controls_row.append(&undo_btn);
    controls_row.append(&reset_btn);

    let spacer = gtk4::Box::builder().hexpand(true).build();
    controls_row.append(&spacer);
    controls_row.append(&time_readout_box);

    let fullscreen_btn = gtk4::Button::builder()
        .icon_name("view-fullscreen-symbolic")
        .tooltip_text("Tam ekran (F)")
        .css_classes(["editor-ctrl-btn"])
        .build();
    controls_row.append(&fullscreen_btn);

    timeline_deck.append(&controls_row);
    timeline_deck.append(timeline.widget());

    // Kesit & bölgesel mikrofon susturma rozet çubuğu (yalnızca aktif aralık varken görünür)
    let chip_bar = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .visible(false)
        .css_classes(["editor-chip-bar"])
        .build();
    let chip_flow = gtk4::FlowBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .column_spacing(6)
        .row_spacing(4)
        .hexpand(true)
        .valign(gtk4::Align::Center)
        .build();
    let chip_clear_btn = gtk4::Button::builder()
        .label("Temizle")
        .tooltip_text("Tüm kesitleri ve bölgesel susturmaları temizle")
        .valign(gtk4::Align::Center)
        .css_classes(["editor-subtle-btn"])
        .build();
    chip_bar.append(&chip_flow);
    chip_bar.append(&chip_clear_btn);
    timeline_deck.append(&chip_bar);

    let mic_mute_range_btn: Option<gtk4::Button> = mic_stream_index.map(|_| {
        gtk4::Button::builder()
            .label("Mikrofon Sustur")
            .tooltip_text("Seçili aralıkta mikrofon sesini sustur (Başlat / Bitir)")
            .valign(gtk4::Align::Center)
            .css_classes(["editor-cut-btn"])
            .build()
    });

    type RefreshChipsSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
    let refresh_chips_cell: RefreshChipsSlot = Rc::new(RefCell::new(None));
    let refresh_chips: Rc<dyn Fn()> = {
        let timeline = timeline.clone();
        let chip_bar = chip_bar.clone();
        let chip_flow = chip_flow.clone();
        let cut_btn = cut_btn.clone();
        let mic_mute_range_btn = mic_mute_range_btn.clone();
        let range_pill_lbl = range_pill_lbl.clone();
        let refresh_chips_cell = Rc::clone(&refresh_chips_cell);
        Rc::new(move || {
            let cuts = timeline.cut_ranges();
            let pending_cut = timeline.pending_cut_start();
            let mutes = timeline.mute_ranges();
            let pending_mute = timeline.pending_mute_start();
            let (s, e) = timeline.range();

            range_pill_lbl.set_label(&format_range_summary(s, e, &cuts));

            if pending_cut.is_some() {
                cut_btn.set_label("Kesit Bitir");
                cut_btn.add_css_class("active");
            } else {
                cut_btn.set_label("Kesit Başlat");
                cut_btn.remove_css_class("active");
            }
            if let Some(ref btn) = mic_mute_range_btn {
                if pending_mute.is_some() {
                    btn.set_label("Susturmayı Bitir");
                    btn.add_css_class("active");
                } else {
                    btn.set_label("Mikrofon Sustur");
                    btn.remove_css_class("active");
                }
            }

            while let Some(child) = chip_flow.first_child() {
                chip_flow.remove(&child);
            }

            if let Some(ps) = pending_cut {
                let chip = gtk4::Label::builder()
                    .label(format!("Kesit başlangıcı: {} (B ile bitir)", format_editor_time(ps)))
                    .css_classes(["editor-cut-chip"])
                    .build();
                chip_flow.insert(&chip, -1);
            }

            for (idx, cut) in cuts.iter().enumerate() {
                let chip = gtk4::Box::builder()
                    .orientation(gtk4::Orientation::Horizontal)
                    .spacing(4)
                    .css_classes(["editor-cut-chip"])
                    .build();
                chip.append(&gtk4::Label::new(Some(&format!(
                    "Kesit {}–{}",
                    format_editor_time(cut.start_secs),
                    format_editor_time(cut.end_secs)
                ))));
                let rm = gtk4::Button::builder()
                    .icon_name("window-close-symbolic")
                    .tooltip_text("Kesiti kaldır")
                    .css_classes(["editor-chip-remove"])
                    .build();
                let tl_rm = timeline.clone();
                let rc_cell = Rc::clone(&refresh_chips_cell);
                rm.connect_clicked(move |_| {
                    if tl_rm.remove_cut(idx) {
                        if let Some(cb) = rc_cell.borrow().as_ref() {
                            cb();
                        }
                    }
                });
                chip.append(&rm);
                chip_flow.insert(&chip, -1);
            }

            if let Some((_, ps)) = pending_mute {
                let chip = gtk4::Label::builder()
                    .label(format!("Mikrofon susturma: {} (bitir)", format_editor_time(ps)))
                    .css_classes(["editor-mute-chip"])
                    .build();
                chip_flow.insert(&chip, -1);
            }

            for (idx, mute) in mutes.iter().enumerate() {
                let chip = gtk4::Box::builder()
                    .orientation(gtk4::Orientation::Horizontal)
                    .spacing(4)
                    .css_classes(["editor-mute-chip"])
                    .build();
                chip.append(&gtk4::Label::new(Some(&format!(
                    "Mikrofon Sessiz {}–{}",
                    format_editor_time(mute.start_secs),
                    format_editor_time(mute.end_secs)
                ))));
                let rm = gtk4::Button::builder()
                    .icon_name("window-close-symbolic")
                    .tooltip_text("Susturmayı kaldır")
                    .css_classes(["editor-chip-remove"])
                    .build();
                let tl_rm = timeline.clone();
                let rc_cell = Rc::clone(&refresh_chips_cell);
                rm.connect_clicked(move |_| {
                    if tl_rm.remove_mute(idx) {
                        if let Some(cb) = rc_cell.borrow().as_ref() {
                            cb();
                        }
                    }
                });
                chip.append(&rm);
                chip_flow.insert(&chip, -1);
            }

            let has_any = !cuts.is_empty()
                || pending_cut.is_some()
                || !mutes.is_empty()
                || pending_mute.is_some();
            chip_bar.set_visible(has_any);
        })
    };
    *refresh_chips_cell.borrow_mut() = Some(Rc::clone(&refresh_chips));

    {
        let player_cell = Rc::clone(&player_cell);
        let timeline = timeline.clone();
        let refresh_chips = Rc::clone(&refresh_chips);
        let on_error = Rc::clone(&on_error);
        cut_btn.connect_clicked(move |_| {
            let pos = player_cell
                .borrow()
                .as_ref()
                .map(|p| p.time_pos())
                .unwrap_or(0.0);
            if timeline.pending_cut_start().is_some() {
                if timeline.finish_cut(pos).is_none() {
                    on_error("Kesit aralığı çok kısa (en az 0.1 sn)".to_string());
                }
            } else {
                timeline.start_cut(pos);
            }
            refresh_chips();
        });
    }
    if let (Some(btn), Some(mic_idx)) = (mic_mute_range_btn.clone(), mic_stream_index) {
        let player_cell = Rc::clone(&player_cell);
        let timeline = timeline.clone();
        let refresh_chips = Rc::clone(&refresh_chips);
        let on_error = Rc::clone(&on_error);
        btn.connect_clicked(move |_| {
            let pos = player_cell
                .borrow()
                .as_ref()
                .map(|p| p.time_pos())
                .unwrap_or(0.0);
            if timeline.pending_mute_start().is_some() {
                if timeline.finish_mute(pos).is_none() {
                    on_error("Susturma aralığı çok kısa (en az 0.1 sn)".to_string());
                }
            } else {
                timeline.start_mute(mic_idx, pos);
            }
            refresh_chips();
        });
    }
    {
        let timeline = timeline.clone();
        let refresh_chips = Rc::clone(&refresh_chips);
        chip_clear_btn.connect_clicked(move |_| {
            timeline.clear_cuts();
            timeline.clear_mutes();
            refresh_chips();
        });
    }

    // Kanal bazlı yerel PipeWire ses mikseri (önizleme + dışa aktarmada aktif)
    if audio_count >= 1 {
        let mixer_strip = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(12)
            .valign(gtk4::Align::Center)
            .css_classes(["editor-mixer-box"])
            .build();

        let strip_icon = gtk4::Image::builder()
            .icon_name("audio-speakers-symbolic")
            .pixel_size(14)
            .opacity(0.75)
            .build();
        mixer_strip.append(&strip_icon);

        for (vec_idx, &stream_idx) in editable_indices.iter().enumerate() {
            if clip.audio_streams.get(stream_idx).is_none() {
                continue;
            }
            let track_label = audio_track_label(clip, stream_idx, vec_idx, editable_indices.len());

            let ch_box = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(6)
                .hexpand(true)
                .build();

            let ch_mute = gtk4::ToggleButton::builder()
                .icon_name("audio-volume-high-symbolic")
                .tooltip_text(format!("\"{track_label}\" kanalını sessize al"))
                .css_classes(["editor-ctrl-btn"])
                .build();
            let ch_name = gtk4::Label::builder()
                .label(&track_label)
                .ellipsize(gtk4::pango::EllipsizeMode::End)
                .max_width_chars(16)
                .css_classes(["editor-mixer-label"])
                .build();
            let ch_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 0.0, 200.0, 5.0);
            ch_scale.set_value(100.0);
            ch_scale.set_draw_value(false);
            ch_scale.set_hexpand(true);
            ch_scale.set_width_request(76);
            ch_scale.set_tooltip_text(Some("Kanal ses düzeyi (%0 – %200)"));
            ch_scale.add_css_class("editor-vol-scale");
            let ch_pct = gtk4::Label::builder()
                .label("100%")
                .width_chars(4)
                .xalign(1.0)
                .css_classes(["editor-mixer-pct"])
                .build();

            {
                let mixer_state = Rc::clone(&mixer_state);
                let player_cell = Rc::clone(&player_cell);
                let ch_scale_ref = ch_scale.clone();
                ch_mute.connect_toggled(move |btn| {
                    let muted = btn.is_active();
                    if let Some(m) = mixer_state.borrow_mut().get_mut(vec_idx) {
                        m.muted = muted;
                    }
                    btn.set_icon_name(volume_icon_name(ch_scale_ref.value(), muted));
                    if let Some(player) = player_cell.borrow().as_ref() {
                        player.set_audio_mixer(&mixer_state.borrow());
                    }
                });
            }
            {
                let mixer_state = Rc::clone(&mixer_state);
                let player_cell = Rc::clone(&player_cell);
                let ch_pct_ref = ch_pct.clone();
                let ch_mute_ref = ch_mute.clone();
                ch_scale.connect_value_changed(move |scale| {
                    let pct = scale.value();
                    ch_pct_ref.set_label(&format!("{pct:.0}%"));
                    if let Some(m) = mixer_state.borrow_mut().get_mut(vec_idx) {
                        m.volume = pct / 100.0;
                    }
                    ch_mute_ref.set_icon_name(volume_icon_name(pct, ch_mute_ref.is_active()));
                    if let Some(player) = player_cell.borrow().as_ref() {
                        player.set_audio_mixer(&mixer_state.borrow());
                    }
                });
            }

            ch_box.append(&ch_mute);
            ch_box.append(&ch_name);
            ch_box.append(&ch_scale);
            ch_box.append(&ch_pct);
            mixer_strip.append(&ch_box);
        }

        if let Some(ref btn) = mic_mute_range_btn {
            mixer_strip.append(btn);
        }

        timeline_deck.append(&mixer_strip);
    }

    let kbd_hint = gtk4::Label::builder()
        .label("Space: Oynat  ·  ←/→: ±1 sn (Shift: kare)  ·  I/O: Kırp  ·  B: Kesit  ·  Ctrl+Z: Geri Al  ·  M: Sessiz  ·  F: Tam Ekran  ·  Esc: Çık")
        .halign(gtk4::Align::Start)
        .css_classes(["editor-kbd-hint"])
        .build();
    timeline_deck.append(&kbd_hint);

    left_col.append(&timeline_deck);
    root_columns.append(&left_col);

    // =========================================================================
    // SAĞ PANEL (296px sabit genişlik): Kapat × | Discord & Dışa Aktar | Detaylar | Sil
    // =========================================================================
    let right_sidebar = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .width_request(296)
        .hexpand(false)
        .vexpand(true)
        .css_classes(["editor-sidebar"])
        .build();

    // Sağ üst yuvarlak kapatma × düğmesi
    let close_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .css_classes(["editor-close-row"])
        .build();
    close_row.append(&gtk4::Box::builder().hexpand(true).build());
    let close_btn = gtk4::Button::builder()
        .icon_name("window-close-symbolic")
        .tooltip_text("Galeriye dön (Esc)")
        .css_classes(["editor-close-btn"])
        .build();
    close_row.append(&close_btn);
    right_sidebar.append(&close_row);

    // Kaydırılabilir orta gövde
    let sidebar_body = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(16)
        .css_classes(["editor-sidebar-body"])
        .build();

    // --- Üst Eylem Düğmeleri (DIŞA AKTAR) ---
    let actions_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(10)
        .build();
    actions_box.append(&make_section_title("DIŞA AKTAR"));

    let discord_btn = gtk4::Button::builder()
        .label("Discord (< 10 MB)")
        .hexpand(true)
        .tooltip_text("Discord için 10 MB altı tek kullanımlık MP4 hazırla (sürükle & bırak)")
        .css_classes(["editor-discord-btn"])
        .build();
    actions_box.append(&discord_btn);

    // Tek kullanımlık Discord hazır kartı (Sürükle & Bırak)
    let discord_ready_path: Rc<RefCell<Option<PathBuf>>> = Rc::new(RefCell::new(None));
    let discord_card = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(8)
        .visible(false)
        .css_classes(["editor-discord-card"])
        .build();

    let drag_pill = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(10)
        .css_classes(["editor-drag-pill"])
        .tooltip_text("Bu kartı doğrudan Discord sohbet penceresine sürükleyip bırakın")
        .build();
    drag_pill.set_cursor_from_name(Some("grab"));

    let drag_icon = gtk4::Image::builder()
        .icon_name("document-send-symbolic")
        .pixel_size(18)
        .valign(gtk4::Align::Center)
        .build();
    let drag_text_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(2)
        .hexpand(true)
        .build();
    let drag_title_lbl = gtk4::Label::builder()
        .label("Sürükle & Bırak")
        .halign(gtk4::Align::Start)
        .css_classes(["editor-drag-title"])
        .build();
    let drag_hint_lbl = gtk4::Label::builder()
        .label("Discord penceresine sürükleyin")
        .halign(gtk4::Align::Start)
        .css_classes(["editor-drag-hint"])
        .build();
    drag_text_box.append(&drag_title_lbl);
    drag_text_box.append(&drag_hint_lbl);
    drag_pill.append(&drag_icon);
    drag_pill.append(&drag_text_box);

    // GTK4 DragSource: GdkFileList + GFile + text/uri-list (file://...)
    let drag_source = gtk4::DragSource::new();
    drag_source.set_actions(gdk::DragAction::COPY);
    {
        let ready_path_ref = Rc::clone(&discord_ready_path);
        drag_source.connect_prepare(move |_, _, _| {
            let path = ready_path_ref.borrow().clone()?;
            if !path.exists() {
                return None;
            }
            let file = gio::File::for_path(&path);
            let file_list = gdk::FileList::from_array(std::slice::from_ref(&file));
            let p_list = gdk::ContentProvider::for_value(&file_list.to_value());
            let p_file = gdk::ContentProvider::for_value(&file.to_value());
            let uri_bytes = glib::Bytes::from_owned(format!("{}\r\n", file.uri()).into_bytes());
            let p_uri = gdk::ContentProvider::for_bytes("text/uri-list", &uri_bytes);
            Some(gdk::ContentProvider::new_union(&[p_list, p_file, p_uri]))
        });
    }
    {
        let drag_pill_weak = drag_pill.downgrade();
        drag_source.connect_drag_begin(move |source, _| {
            if let Some(pill) = drag_pill_weak.upgrade() {
                let paintable = gtk4::WidgetPaintable::new(Some(&pill));
                source.set_icon(Some(&paintable), 16, 16);
            }
        });
    }
    drag_pill.add_controller(drag_source);
    discord_card.append(&drag_pill);

    let discord_copy_btn = gtk4::Button::builder()
        .label("Panoya Kopyala")
        .hexpand(true)
        .tooltip_text("Hazırlanan Discord dosyasını panoya kopyala")
        .css_classes(["editor-mini-btn"])
        .build();
    let discord_card_actions = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .homogeneous(true)
        .build();
    let discord_reveal_btn = gtk4::Button::builder()
        .label("Klasörde Aç")
        .tooltip_text("Geçici Discord dosyasını dosya yöneticisinde göster")
        .css_classes(["editor-mini-btn"])
        .build();
    let discord_clear_btn = gtk4::Button::builder()
        .label("Temizle")
        .tooltip_text("Geçici Discord dosyasını sil ve kapat")
        .css_classes(["editor-mini-btn"])
        .build();
    {
        let ready_path_ref = Rc::clone(&discord_ready_path);
        let on_error = Rc::clone(&on_error);
        let closed_flag = Rc::clone(&closed_flag);
        discord_copy_btn.connect_clicked(move |btn| {
            let Some(path) = ready_path_ref.borrow().clone() else {
                return;
            };
            match copy_file_to_clipboard(&path) {
                Ok(()) => flash_copied_button(btn, &closed_flag),
                Err(err) => on_error(format!("Panoya kopyalanamadı: {err}")),
            }
        });
    }
    {
        let ready_path_ref = Rc::clone(&discord_ready_path);
        discord_reveal_btn.connect_clicked(move |_| {
            if let Some(path) = ready_path_ref.borrow().as_ref() {
                reveal_in_file_manager(path);
            }
        });
    }
    {
        let ready_path_ref = Rc::clone(&discord_ready_path);
        let card_ref = discord_card.clone();
        discord_clear_btn.connect_clicked(move |_| {
            if let Some(path) = ready_path_ref.borrow_mut().take() {
                remove_one_off_discord_export(&path);
            }
            card_ref.set_visible(false);
        });
    }
    discord_card.append(&discord_copy_btn);
    discord_card_actions.append(&discord_reveal_btn);
    discord_card_actions.append(&discord_clear_btn);
    discord_card.append(&discord_card_actions);
    actions_box.append(&discord_card);

    // Temiz 2'li satır: Hızlı Kırp (kayıpsız anlık) + Dışa Aktar… (modal)
    let export_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .homogeneous(true)
        .build();
    let fast_trim_btn = gtk4::Button::builder()
        .label("Hızlı Kırp")
        .tooltip_text("Kayıpsız anlık kopya (hız, kadraj, geçiş ve ses dengeleme uygulanmaz)")
        .css_classes(["editor-action-btn"])
        .build();
    let export_dialog_btn = gtk4::Button::builder()
        .label("Dışa Aktar…")
        .tooltip_text("Gelişmiş dışa aktarma seçenekleri (MP4, Shorts, GIF, Ses, WebM)")
        .css_classes(["editor-action-primary-btn"])
        .build();
    export_row.append(&fast_trim_btn);
    export_row.append(&export_dialog_btn);
    actions_box.append(&export_row);

    // Satır içi ilerleme çubuğu ve İptal düğmesi (yalnızca dışa aktarırken görünür)
    let export_progress_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(6)
        .visible(false)
        .css_classes(["editor-progress-box"])
        .build();
    let progress_header = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .build();
    let progress_title_lbl = gtk4::Label::builder()
        .label("Dışa aktarılıyor…")
        .halign(gtk4::Align::Start)
        .hexpand(true)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .css_classes(["editor-progress-title"])
        .build();
    let progress_pct_lbl = gtk4::Label::builder()
        .label("0%")
        .css_classes(["editor-progress-title", "tabular-nums"])
        .build();
    progress_header.append(&progress_title_lbl);
    progress_header.append(&progress_pct_lbl);

    let progress_bar = gtk4::ProgressBar::builder()
        .hexpand(true)
        .css_classes(["editor-progress-bar"])
        .build();

    let cancel_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .build();
    cancel_row.append(&gtk4::Box::builder().hexpand(true).build());
    let cancel_export_btn = gtk4::Button::builder()
        .label("İptal")
        .css_classes(["editor-cancel-btn"])
        .build();
    cancel_row.append(&cancel_export_btn);

    export_progress_box.append(&progress_header);
    export_progress_box.append(&progress_bar);
    export_progress_box.append(&cancel_row);
    actions_box.append(&export_progress_box);

    sidebar_body.append(&actions_box);
    sidebar_body.append(&make_divider());

    // --- Katlanabilir Düzenleme Bölümü (Varsayılan olarak kapalı) ---
    let edit_card = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(10)
        .margin_top(6)
        .css_classes(["editor-edit-card"])
        .build();

    // Hız pill grubu (0.5x, 0.75x, 1x, 1.5x, 2x)
    {
        let row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(4)
            .build();
        row.append(
            &gtk4::Label::builder()
                .label("Hız")
                .halign(gtk4::Align::Start)
                .css_classes(["editor-edit-label"])
                .build(),
        );
        let apply_speed_cb = Rc::clone(&apply_speed);
        let (speed_seg, btns) = make_seg_pills(
            &[
                (0usize, "0.5×"),
                (1, "0.75×"),
                (2, "1×"),
                (3, "1.5×"),
                (4, "2×"),
            ],
            2usize,
            Rc::new(move |idx| {
                apply_speed_cb(SPEED_VALUES[idx]);
            }),
        );
        *speed_pill_buttons.borrow_mut() = btns;
        row.append(&speed_seg);
        edit_card.append(&row);
    }

    // Kadraj pill grubu (Orijinal, 9:16, 1:1)
    {
        let row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .build();
        row.append(
            &gtk4::Label::builder()
                .label("Kadraj")
                .halign(gtk4::Align::Start)
                .hexpand(true)
                .css_classes(["editor-edit-label"])
                .build(),
        );
        let edit_state_c = Rc::clone(&edit_state);
        let guide_area_c = crop_guide_area.clone();
        let (crop_seg, _) = make_seg_pills(
            &[
                (AspectCrop::Original, "Orijinal"),
                (AspectCrop::Portrait9x16, "9:16"),
                (AspectCrop::Square1x1, "1:1"),
            ],
            AspectCrop::Original,
            Rc::new(move |crop| {
                edit_state_c.borrow_mut().aspect_crop = crop;
                guide_area_c.set_visible(crop != AspectCrop::Original);
                guide_area_c.queue_draw();
            }),
        );
        row.append(&crop_seg);
        edit_card.append(&row);
    }

    // Geçiş (Fade) pill grubu (Yok, 0.5 sn, 1 sn)
    {
        let row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .build();
        row.append(
            &gtk4::Label::builder()
                .label("Geçiş")
                .halign(gtk4::Align::Start)
                .hexpand(true)
                .css_classes(["editor-edit-label"])
                .build(),
        );
        let edit_state_f = Rc::clone(&edit_state);
        let (fade_seg, _) = make_seg_pills(
            &[(0u8, "Yok"), (1, "0.5 sn"), (2, "1 sn")],
            0u8,
            Rc::new(move |mode| {
                let secs = match mode {
                    1 => 0.5,
                    2 => 1.0,
                    _ => 0.0,
                };
                let mut e = edit_state_f.borrow_mut();
                e.fade_in_secs = secs;
                e.fade_out_secs = secs;
            }),
        );
        row.append(&fade_seg);
        edit_card.append(&row);
    }

    // Ses Dengele anahtarı
    {
        let row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .build();
        row.append(
            &gtk4::Label::builder()
                .label("Ses Dengele")
                .halign(gtk4::Align::Start)
                .hexpand(true)
                .css_classes(["editor-edit-label"])
                .build(),
        );
        let norm_switch = gtk4::Switch::builder()
            .valign(gtk4::Align::Center)
            .tooltip_text("Ses düzeyini dengeler (-16 LUFS)")
            .build();
        let edit_state_n = Rc::clone(&edit_state);
        norm_switch.connect_state_set(move |_, active| {
            edit_state_n.borrow_mut().normalize_audio = active;
            glib::Propagation::Proceed
        });
        row.append(&norm_switch);
        edit_card.append(&row);
    }

    // Kareyi Kaydet (PNG) düğmesi
    let snapshot_btn = gtk4::Button::builder()
        .label("Kareyi Kaydet (PNG)")
        .hexpand(true)
        .tooltip_text("Mevcut oynatma anını PNG görseli olarak kaydet")
        .css_classes(["editor-mini-btn"])
        .build();
    edit_card.append(&snapshot_btn);

    let edit_expander = gtk4::Expander::builder()
        .label("Düzenleme")
        .expanded(false)
        .child(&edit_card)
        .css_classes(["editor-expander"])
        .build();
    sidebar_body.append(&edit_expander);
    sidebar_body.append(&make_divider());

    // --- KLİP DETAYLARI Bölümü (Yeniden adlandırma, Favori, Açıklama, Etiket) ---
    let clip_details_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(10)
        .build();

    let details_header = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .build();
    let details_title = make_section_title("KLİP DETAYLARI");
    details_title.set_hexpand(true);
    let fav_btn = gtk4::ToggleButton::builder()
        .icon_name(if clip.favorite {
            "starred-symbolic"
        } else {
            "non-starred-symbolic"
        })
        .active(clip.favorite)
        .tooltip_text("Favorilere ekle / çıkar")
        .css_classes(if clip.favorite {
            vec!["editor-fav-btn", "starred"]
        } else {
            vec!["editor-fav-btn"]
        })
        .build();
    details_header.append(&details_title);
    details_header.append(&fav_btn);
    clip_details_box.append(&details_header);

    let title_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(4)
        .build();
    title_box.append(
        &gtk4::Label::builder()
            .label("Başlık")
            .halign(gtk4::Align::Start)
            .css_classes(["editor-field-label"])
            .build(),
    );
    let title_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .build();
    let title_entry = gtk4::Entry::builder()
        .text(clip_display_title(clip))
        .hexpand(true)
        .css_classes(["editor-detail-entry"])
        .build();
    let rename_btn = gtk4::Button::builder()
        .label("Kaydet")
        .tooltip_text("Klip dosya adını güncelle")
        .css_classes(["editor-mini-btn"])
        .build();
    title_row.append(&title_entry);
    title_row.append(&rename_btn);
    title_box.append(&title_row);

    let desc_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(4)
        .build();
    desc_box.append(
        &gtk4::Label::builder()
            .label("Açıklama")
            .halign(gtk4::Align::Start)
            .css_classes(["editor-field-label"])
            .build(),
    );
    let desc_entry = gtk4::Entry::builder()
        .text(&clip.description)
        .placeholder_text("Kısa not ekle…")
        .css_classes(["editor-detail-entry"])
        .build();
    desc_box.append(&desc_entry);

    let tags_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(4)
        .build();
    tags_box.append(
        &gtk4::Label::builder()
            .label("Etiketler")
            .halign(gtk4::Align::Start)
            .css_classes(["editor-field-label"])
            .build(),
    );
    let tags_entry = gtk4::Entry::builder()
        .text(clip.tags.join(", "))
        .placeholder_text("ace, clutch, komik")
        .css_classes(["editor-detail-entry"])
        .build();
    tags_box.append(&tags_entry);

    let meta_save_btn = gtk4::Button::builder()
        .label("Detayları Kaydet")
        .halign(gtk4::Align::End)
        .css_classes(["editor-mini-btn"])
        .build();

    let game_name = if clip.game.name.trim().is_empty() {
        clip.game.folder_name.as_str()
    } else {
        clip.game.name.as_str()
    };
    let (game_field, _) = make_stacked_field("Oyun / Program", game_name);
    let (duration_field, detail_duration_lbl) =
        make_stacked_field("Süre", &format_duration_human(clip.duration_secs));
    let (audio_field, _) = make_stacked_field("Ses Kanalları", &format_audio_channels(clip));

    clip_details_box.append(&title_box);
    clip_details_box.append(&desc_box);
    clip_details_box.append(&tags_box);
    clip_details_box.append(&meta_save_btn);
    clip_details_box.append(&game_field);
    clip_details_box.append(&duration_field);
    clip_details_box.append(&audio_field);

    sidebar_body.append(&clip_details_box);
    sidebar_body.append(&make_divider());

    // --- DOSYA DETAYLARI Bölümü ---
    let file_details_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(8)
        .build();
    file_details_box.append(&make_section_title("DOSYA DETAYLARI"));

    let created_text = format_turkish_datetime(clip.created_at);
    let quality_text = format_video_quality(clip.height, clip.fps);
    let size_text = format_size(clip.file_size_bytes);
    let display_path = abbreviate_home_path(&clip.file_path);

    file_details_box.append(&make_key_value_row("Oluşturulma", &created_text));
    file_details_box.append(&make_key_value_row("Video Kalitesi", &quality_text));
    file_details_box.append(&make_key_value_row("Boyut", &size_text));

    // Konum + Klasörde Aç & Harici mpv düğmeleri
    let loc_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(6)
        .margin_top(2)
        .build();
    let loc_title = gtk4::Label::builder()
        .label("Konum")
        .halign(gtk4::Align::Start)
        .css_classes(["editor-field-label"])
        .build();
    let loc_val = gtk4::Label::builder()
        .label(&display_path)
        .tooltip_text(clip.file_path.to_string_lossy().as_ref())
        .halign(gtk4::Align::Start)
        .ellipsize(gtk4::pango::EllipsizeMode::Middle)
        .selectable(true)
        .css_classes(["editor-path-value"])
        .build();

    let copy_clip_btn = gtk4::Button::builder()
        .label("Panoya Kopyala")
        .hexpand(true)
        .tooltip_text("Klip dosyasını Discord veya dosya yöneticisine yapıştırmak için panoya kopyala")
        .css_classes(["editor-mini-btn"])
        .build();
    let file_btns_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .homogeneous(true)
        .margin_top(2)
        .build();
    let open_folder_btn = gtk4::Button::builder()
        .label("Klasörde Aç")
        .tooltip_text("Klip klasörünü dosya yöneticisinde aç")
        .css_classes(["editor-mini-btn"])
        .build();
    let ext_mpv_btn = gtk4::Button::builder()
        .label("Harici mpv")
        .tooltip_text("Klibi harici mpv oynatıcıda aç")
        .css_classes(["editor-mini-btn"])
        .build();
    {
        let clip_state = Rc::clone(&clip_state);
        let on_error = Rc::clone(&on_error);
        let closed_flag = Rc::clone(&closed_flag);
        copy_clip_btn.connect_clicked(move |btn| {
            let path = clip_state.borrow().file_path.clone();
            match copy_file_to_clipboard(&path) {
                Ok(()) => flash_copied_button(btn, &closed_flag),
                Err(err) => on_error(format!("Panoya kopyalanamadı: {err}")),
            }
        });
    }
    {
        let clip_state = Rc::clone(&clip_state);
        open_folder_btn.connect_clicked(move |_| {
            reveal_in_file_manager(&clip_state.borrow().file_path);
        });
    }
    {
        let clip_state = Rc::clone(&clip_state);
        let player_cell = Rc::clone(&player_cell);
        ext_mpv_btn.connect_clicked(move |_| {
            if let Some(player) = player_cell.borrow().as_ref() {
                player.set_pause(true);
            }
            open_with_mpv(&clip_state.borrow().file_path);
        });
    }
    file_btns_row.append(&open_folder_btn);
    file_btns_row.append(&ext_mpv_btn);

    loc_box.append(&loc_title);
    loc_box.append(&loc_val);
    loc_box.append(&copy_clip_btn);
    loc_box.append(&file_btns_row);
    file_details_box.append(&loc_box);

    sidebar_body.append(&file_details_box);

    let sidebar_scroll = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .child(&sidebar_body)
        .build();
    right_sidebar.append(&sidebar_scroll);

    // Alt sabit kırmızı çerçeveli Sil düğmesi
    let delete_footer = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .css_classes(["editor-delete-footer"])
        .build();
    let delete_btn = gtk4::Button::builder()
        .label("Sil")
        .hexpand(true)
        .tooltip_text("Klibi kalıcı olarak sil")
        .css_classes(["editor-delete-btn"])
        .build();

    let active_cancel: Rc<RefCell<Option<Arc<AtomicBool>>>> = Rc::new(RefCell::new(None));
    let exporting = Rc::new(Cell::new(false));

    // Düzenlenebilir detay sinyalleri (Favori, Yeniden Adlandırma, Açıklama/Etiket)
    {
        let clip_state = Rc::clone(&clip_state);
        let cfg_fav = config.clone();
        let on_clip_updated = Rc::clone(&on_clip_updated);
        let on_error = Rc::clone(&on_error);
        fav_btn.connect_toggled(move |btn| {
            let active = btn.is_active();
            btn.set_icon_name(if active {
                "starred-symbolic"
            } else {
                "non-starred-symbolic"
            });
            if active {
                btn.add_css_class("starred");
            } else {
                btn.remove_css_class("starred");
            }
            let updated = {
                let mut c = clip_state.borrow_mut();
                c.favorite = active;
                c.clone()
            };
            if let Err(err) = update_clip_metadata(&updated, &cfg_fav) {
                on_error(format!("Favori güncellenemedi: {err}"));
            } else {
                on_clip_updated(updated);
            }
        });
    }

    {
        let save_meta_action: Rc<dyn Fn()> = {
            let clip_state = Rc::clone(&clip_state);
            let cfg_meta = config.clone();
            let desc_entry = desc_entry.clone();
            let tags_entry = tags_entry.clone();
            let on_clip_updated = Rc::clone(&on_clip_updated);
            let on_error = Rc::clone(&on_error);
            Rc::new(move || {
                let tags: Vec<String> = tags_entry
                    .text()
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
                let updated = {
                    let mut c = clip_state.borrow_mut();
                    c.description = desc_entry.text().trim().to_string();
                    c.tags = tags;
                    c.clone()
                };
                if let Err(err) = update_clip_metadata(&updated, &cfg_meta) {
                    on_error(format!("Detaylar kaydedilemedi: {err}"));
                } else {
                    on_clip_updated(updated);
                }
            })
        };
        let a1 = Rc::clone(&save_meta_action);
        meta_save_btn.connect_clicked(move |_| a1());
        let a2 = Rc::clone(&save_meta_action);
        desc_entry.connect_activate(move |_| a2());
        let a3 = Rc::clone(&save_meta_action);
        tags_entry.connect_activate(move |_| a3());
    }

    {
        let do_rename: Rc<dyn Fn()> = {
            let clip_state = Rc::clone(&clip_state);
            let exporting = Rc::clone(&exporting);
            let cfg_ren = config.clone();
            let title_entry = title_entry.clone();
            let loc_val = loc_val.clone();
            let on_clip_updated = Rc::clone(&on_clip_updated);
            let on_error = Rc::clone(&on_error);
            Rc::new(move || {
                if exporting.get() {
                    on_error("Dışa aktarma sürerken klip yeniden adlandırılamaz".to_string());
                    return;
                }
                let new_name = title_entry.text().trim().to_string();
                let current = clip_state.borrow().clone();
                if new_name == clip_display_title(&current) {
                    return;
                }
                match rename_clip(&current, &new_name, &cfg_ren) {
                    Ok(renamed) => {
                        title_entry.set_text(&clip_display_title(&renamed));
                        loc_val.set_label(&abbreviate_home_path(&renamed.file_path));
                        loc_val.set_tooltip_text(Some(&renamed.file_path.to_string_lossy()));
                        *clip_state.borrow_mut() = renamed.clone();
                        on_clip_updated(renamed);
                    }
                    Err(err) => {
                        on_error(format!("Yeniden adlandırılamadı: {err}"));
                    }
                }
            })
        };
        let r1 = Rc::clone(&do_rename);
        rename_btn.connect_clicked(move |_| r1());
        let r2 = Rc::clone(&do_rename);
        title_entry.connect_activate(move |_| r2());
    }

    {
        let player_cell = Rc::clone(&player_cell);
        let clip_state = Rc::clone(&clip_state);
        let on_delete = Rc::clone(&on_delete);
        delete_btn.connect_clicked(move |_| {
            if let Some(player) = player_cell.borrow().as_ref() {
                player.set_pause(true);
            }
            on_delete(clip_state.borrow().clone());
        });
    }
    delete_footer.append(&delete_btn);
    right_sidebar.append(&delete_footer);

    root_columns.append(&right_sidebar);
    view.set_content(Some(&root_columns));

    // =========================================================================
    // DIŞA AKTARMA YÖNETİMİ (Kırpma + Tek Kullanımlık Discord)
    // =========================================================================
    {
        let active_cancel = Rc::clone(&active_cancel);
        cancel_export_btn.connect_clicked(move |_| {
            if let Some(flag) = active_cancel.borrow().as_ref() {
                flag.store(true, Ordering::Relaxed);
            }
        });
    }

    let launch_export: ExportLauncher = {
        let exporting = Rc::clone(&exporting);
        let closed_flag = Rc::clone(&closed_flag);
        let active_cancel = Rc::clone(&active_cancel);
        let export_progress_box = export_progress_box.clone();
        let progress_title_lbl = progress_title_lbl.clone();
        let progress_bar = progress_bar.clone();
        let progress_pct_lbl = progress_pct_lbl.clone();
        let discord_btn = discord_btn.clone();
        let fast_trim_btn = fast_trim_btn.clone();
        let export_dialog_btn = export_dialog_btn.clone();
        let snapshot_btn = snapshot_btn.clone();
        let rename_btn = rename_btn.clone();
        let discord_card = discord_card.clone();
        let drag_title_lbl = drag_title_lbl.clone();
        let discord_ready_path = Rc::clone(&discord_ready_path);
        let on_exported = Rc::clone(&on_exported);
        let on_error = Rc::clone(&on_error);

        Rc::new(move |status_text, job| {
            if exporting.get() || closed_flag.get() {
                return;
            }
            exporting.set(true);
            let cancel_flag = Arc::new(AtomicBool::new(false));
            *active_cancel.borrow_mut() = Some(Arc::clone(&cancel_flag));

            progress_title_lbl.set_label(&status_text);
            export_progress_box.set_visible(true);
            progress_bar.set_fraction(0.0);
            progress_pct_lbl.set_label("0%");
            discord_btn.set_sensitive(false);
            fast_trim_btn.set_sensitive(false);
            export_dialog_btn.set_sensitive(false);
            snapshot_btn.set_sensitive(false);
            rename_btn.set_sensitive(false);

            let (tx, rx) = mpsc::channel::<ExportMsg>();
            thread::spawn(move || job(cancel_flag, tx));

            let exporting = Rc::clone(&exporting);
            let closed_flag = Rc::clone(&closed_flag);
            let active_cancel = Rc::clone(&active_cancel);
            let export_progress_box = export_progress_box.clone();
            let progress_bar = progress_bar.clone();
            let progress_pct_lbl = progress_pct_lbl.clone();
            let discord_btn = discord_btn.clone();
            let fast_trim_btn = fast_trim_btn.clone();
            let export_dialog_btn = export_dialog_btn.clone();
            let snapshot_btn = snapshot_btn.clone();
            let rename_btn = rename_btn.clone();
            let discord_card = discord_card.clone();
            let drag_title_lbl = drag_title_lbl.clone();
            let discord_ready_path = Rc::clone(&discord_ready_path);
            let on_exported = Rc::clone(&on_exported);
            let on_error = Rc::clone(&on_error);

            glib::timeout_add_local(Duration::from_millis(80), move || {
                loop {
                    match rx.try_recv() {
                        Ok(ExportMsg::Progress(p)) => {
                            if !closed_flag.get() {
                                let clamped = p.clamp(0.0, 1.0);
                                progress_bar.set_fraction(clamped);
                                progress_pct_lbl.set_label(&format!("{:.0}%", clamped * 100.0));
                            }
                        }
                        Ok(ExportMsg::Done { kind, label, path }) => {
                            exporting.set(false);
                            *active_cancel.borrow_mut() = None;
                            if closed_flag.get() {
                                if matches!(kind, ExportKind::OneOffDiscord) {
                                    remove_one_off_discord_export(&path);
                                }
                                return glib::ControlFlow::Break;
                            }
                            export_progress_box.set_visible(false);
                            discord_btn.set_sensitive(true);
                            fast_trim_btn.set_sensitive(true);
                            export_dialog_btn.set_sensitive(true);
                            snapshot_btn.set_sensitive(true);
                            rename_btn.set_sensitive(true);

                            match kind {
                                ExportKind::LibraryTrim => {
                                    on_exported(label, path);
                                }
                                ExportKind::ExternalSave => {
                                    let file_name = path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("dosya");
                                    on_error(format!("{label} kaydedildi: {file_name}"));
                                }
                                ExportKind::OneOffDiscord => {
                                    // Önceki oturum geçici dosyasını temizle, yenisini sürükle-bırak kartına bağla
                                    if let Some(prev) =
                                        discord_ready_path.borrow_mut().replace(path.clone())
                                    {
                                        if prev != path {
                                            remove_one_off_discord_export(&prev);
                                        }
                                    }
                                    let size_label = fs::metadata(&path)
                                        .map(|m| format_size(m.len()))
                                        .unwrap_or_else(|_| "<10 MB".to_string());
                                    drag_title_lbl
                                        .set_label(&format!("Sürükle & Bırak · {size_label}"));
                                    discord_card.set_visible(true);
                                }
                            }
                            return glib::ControlFlow::Break;
                        }
                        Ok(ExportMsg::Cancelled) => {
                            exporting.set(false);
                            *active_cancel.borrow_mut() = None;
                            if !closed_flag.get() {
                                export_progress_box.set_visible(false);
                                discord_btn.set_sensitive(true);
                                fast_trim_btn.set_sensitive(true);
                                export_dialog_btn.set_sensitive(true);
                                snapshot_btn.set_sensitive(true);
                                rename_btn.set_sensitive(true);
                                on_error("Dışa aktarma iptal edildi".to_string());
                            }
                            return glib::ControlFlow::Break;
                        }
                        Ok(ExportMsg::Failed(err)) => {
                            exporting.set(false);
                            *active_cancel.borrow_mut() = None;
                            if !closed_flag.get() {
                                export_progress_box.set_visible(false);
                                discord_btn.set_sensitive(true);
                                fast_trim_btn.set_sensitive(true);
                                export_dialog_btn.set_sensitive(true);
                                snapshot_btn.set_sensitive(true);
                                rename_btn.set_sensitive(true);
                                on_error(err);
                            }
                            return glib::ControlFlow::Break;
                        }
                        Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            exporting.set(false);
                            *active_cancel.borrow_mut() = None;
                            if !closed_flag.get() {
                                export_progress_box.set_visible(false);
                                discord_btn.set_sensitive(true);
                                fast_trim_btn.set_sensitive(true);
                                export_dialog_btn.set_sensitive(true);
                                snapshot_btn.set_sensitive(true);
                                rename_btn.set_sensitive(true);
                            }
                            return glib::ControlFlow::Break;
                        }
                    }
                }
            });
        })
    };

    // Kareyi Kaydet (PNG) aksiyonu
    {
        let view_weak = view.downgrade();
        let player_cell = Rc::clone(&player_cell);
        let clip_state = Rc::clone(&clip_state);
        let edit_state = Rc::clone(&edit_state);
        let on_error = Rc::clone(&on_error);
        let closed_flag = Rc::clone(&closed_flag);
        snapshot_btn.connect_clicked(move |_| {
            let input_path = clip_state.borrow().file_path.clone();
            let pos = player_cell
                .borrow()
                .as_ref()
                .map(|p| p.time_pos())
                .unwrap_or(0.0);
            let crop = edit_state.borrow().aspect_crop;
            let suggested = suggest_export_path(&input_path, "kare", "png");
            let file_filter = gtk4::FileFilter::new();
            file_filter.set_name(Some("PNG Görseli (*.png)"));
            file_filter.add_suffix("png");
            let filters = gio::ListStore::new::<gtk4::FileFilter>();
            filters.append(&file_filter);

            let dlg = gtk4::FileDialog::builder()
                .title("Kareyi Kaydet (PNG)")
                .filters(&filters)
                .default_filter(&file_filter)
                .initial_name(
                    suggested
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("kare.png"),
                )
                .build();
            if let Some(dir) = suggested.parent() {
                dlg.set_initial_folder(Some(&gio::File::for_path(dir)));
            }
            let win = view_weak
                .upgrade()
                .and_then(|v| v.root())
                .and_then(|r| r.downcast::<gtk4::Window>().ok());
            let on_error = Rc::clone(&on_error);
            let closed_flag = Rc::clone(&closed_flag);
            dlg.save(win.as_ref(), gio::Cancellable::NONE, move |res| {
                let Ok(file) = res else {
                    return;
                };
                let Some(mut out_path) = file.path() else {
                    return;
                };
                if out_path.extension().is_none() {
                    out_path.set_extension("png");
                }
                let (tx, rx) = mpsc::channel::<Result<PathBuf, String>>();
                thread::spawn(move || {
                    let result = capture_frame_png(&input_path, pos, crop, &out_path)
                        .map_err(|e| e.to_string());
                    let _ = tx.send(result);
                });
                let on_error = Rc::clone(&on_error);
                let closed_flag = Rc::clone(&closed_flag);
                glib::timeout_add_local(Duration::from_millis(60), move || match rx.try_recv() {
                    Ok(Ok(saved)) => {
                        if !closed_flag.get() {
                            let name = saved
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("kare.png");
                            on_error(format!("Kare kaydedildi: {name}"));
                        }
                        glib::ControlFlow::Break
                    }
                    Ok(Err(err)) => {
                        if !closed_flag.get() {
                            on_error(format!("Kare kaydedilemedi: {err}"));
                        }
                        glib::ControlFlow::Break
                    }
                    Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
                });
            });
        });
    }

    // Hızlı Kırp (kayıpsız anlık kopya — görsel/ses düzenleme filtrelerini kasten uygulamaz)
    {
        let launch_export = Rc::clone(&launch_export);
        let timeline = timeline.clone();
        let clip_state = Rc::clone(&clip_state);
        let mixer_state = Rc::clone(&mixer_state);
        fast_trim_btn.connect_clicked(move |_| {
            let (start_secs, end_secs) = timeline.range();
            let cut_ranges = timeline.cut_ranges();
            let mute_ranges = timeline.mute_ranges();
            let has_edits = !cut_ranges.is_empty() || !mute_ranges.is_empty();
            let input_path = clip_state.borrow().file_path.clone();
            let output_path = suggest_trimmed_output_path(&input_path);
            let req = TrimRequest {
                input_path,
                output_path,
                start_secs,
                end_secs,
                mode: if has_edits {
                    TrimMode::AccurateReencode
                } else {
                    TrimMode::FastCopy
                },
                audio_mode: AudioExportMode::KeepSeparateTracks,
                audio_stream_count: audio_count,
                audio_mixes: mixer_state.borrow().clone(),
                edit: VideoEditOptions {
                    cut_ranges,
                    mute_ranges,
                    ..VideoEditOptions::default()
                },
            };
            launch_export(
                "Hızlı Kırp…".to_string(),
                Box::new(move |cancel, tx| {
                    match trim_video(&req, &cancel, |p| {
                        let _ = tx.send(ExportMsg::Progress(p));
                    }) {
                        Ok(path) => {
                            let _ = tx.send(ExportMsg::Done {
                                kind: ExportKind::LibraryTrim,
                                label: "Hızlı Kırp".to_string(),
                                path,
                            });
                        }
                        Err(rustrec_media::MediaError::Cancelled) => {
                            let _ = tx.send(ExportMsg::Cancelled);
                        }
                        Err(err) => {
                            let _ = tx.send(ExportMsg::Failed(err.to_string()));
                        }
                    }
                }),
            );
        });
    }

    // Dışa Aktar… modal diyalogu (nötr Libadwaita teması)
    {
        let view_weak = view.downgrade();
        let launch_export = Rc::clone(&launch_export);
        let timeline = timeline.clone();
        let clip_state = Rc::clone(&clip_state);
        let mixer_state = Rc::clone(&mixer_state);
        let edit_state = Rc::clone(&edit_state);
        export_dialog_btn.connect_clicked(move |_| {
            let Some(host_view) = view_weak.upgrade() else {
                return;
            };
            let host_win = host_view
                .root()
                .and_then(|r| r.downcast::<gtk4::Window>().ok());
            let (start_secs, end_secs) = timeline.range();
            let cut_ranges: Vec<CutRange> = timeline.cut_ranges();
            let mute_ranges: Vec<AudioMuteRange> = timeline.mute_ranges();
            let base_edit = edit_state.borrow().clone();
            let input_path = clip_state.borrow().file_path.clone();
            let mixes = mixer_state.borrow().clone();

            let preset_state = Rc::new(Cell::new(match base_edit.aspect_crop {
                AspectCrop::Portrait9x16 => ExportPreset::Shorts9x16,
                _ => match base_edit.container {
                    ExportContainer::WebM => ExportPreset::WebM,
                    _ => ExportPreset::StandardMp4,
                },
            }));
            let container_state = Rc::new(Cell::new(base_edit.container));
            let res_state = Rc::new(Cell::new(base_edit.resolution));
            let fps_state = Rc::new(Cell::new(base_edit.fps));
            let quality_state = Rc::new(Cell::new(base_edit.quality));
            let audio_mode_state = Rc::new(Cell::new(AudioExportMode::MixToStereo));
            let crop_state = Rc::new(Cell::new(base_edit.aspect_crop));
            let gif_height_state = Rc::new(Cell::new(480u32));
            let gif_fps_state = Rc::new(Cell::new(15u32));
            let audio_fmt_state = Rc::new(Cell::new(AudioOnlyFormat::Mp3));
            let normalize_state = Rc::new(Cell::new(base_edit.normalize_audio));
            let speed_val = base_edit.speed;
            let fade_in_val = base_edit.fade_in_secs;
            let fade_out_val = base_edit.fade_out_secs;

            let dlg = adw::Dialog::builder()
                .title("Dışa Aktar")
                .content_width(520)
                .build();

            let root = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Vertical)
                .css_classes(["editor-export-dialog"])
                .build();

            let header = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .css_classes(["editor-export-header"])
                .build();
            header.append(
                &gtk4::Label::builder()
                    .label("Dışa Aktar")
                    .halign(gtk4::Align::Start)
                    .hexpand(true)
                    .css_classes(["editor-export-title"])
                    .build(),
            );
            root.append(&header);

            let body = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Vertical)
                .spacing(14)
                .css_classes(["editor-export-body"])
                .build();

            // Hazır Profil bölümü
            let preset_box = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Vertical)
                .spacing(6)
                .build();
            preset_box.append(&make_section_title("HAZIR PROFİL"));

            // Bağlama duyarlı seçenek kartı
            let options_card = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Vertical)
                .css_classes(["editor-export-card"])
                .build();

            let make_opt_row = |label: &str, control: &gtk4::Widget, first: bool| {
                let classes = if first {
                    vec!["editor-export-row"]
                } else {
                    vec!["editor-export-row", "editor-export-row-sep"]
                };
                let row = gtk4::Box::builder()
                    .orientation(gtk4::Orientation::Horizontal)
                    .spacing(12)
                    .css_classes(classes)
                    .build();
                row.append(
                    &gtk4::Label::builder()
                        .label(label)
                        .halign(gtk4::Align::Start)
                        .hexpand(true)
                        .valign(gtk4::Align::Center)
                        .css_classes(["editor-export-row-label"])
                        .build(),
                );
                control.set_valign(gtk4::Align::Center);
                row.append(control);
                row
            };

            // Video satırları
            let container_btns_cell: Rc<RefCell<Vec<(ExportContainer, gtk4::ToggleButton)>>> =
                Rc::new(RefCell::new(Vec::new()));
            let container_row = {
                let cs = Rc::clone(&container_state);
                let (seg, btns) = make_seg_pills(
                    &[
                        (ExportContainer::Mp4, "MP4"),
                        (ExportContainer::Mkv, "MKV"),
                        (ExportContainer::WebM, "WebM"),
                    ],
                    container_state.get(),
                    Rc::new(move |v| cs.set(v)),
                );
                *container_btns_cell.borrow_mut() = btns;
                make_opt_row("Biçim", seg.upcast_ref(), true)
            };
            let res_row = {
                let rs = Rc::clone(&res_state);
                let (seg, _) = make_seg_pills(
                    &[
                        (ExportResolution::Original, "Orijinal"),
                        (ExportResolution::P1080, "1080p"),
                        (ExportResolution::P720, "720p"),
                    ],
                    res_state.get(),
                    Rc::new(move |v| rs.set(v)),
                );
                make_opt_row("Çözünürlük", seg.upcast_ref(), false)
            };
            let fps_row = {
                let fs = Rc::clone(&fps_state);
                let (seg, _) = make_seg_pills(
                    &[
                        (ExportFps::Original, "Orijinal"),
                        (ExportFps::Fps60, "60"),
                        (ExportFps::Fps30, "30"),
                    ],
                    fps_state.get(),
                    Rc::new(move |v| fs.set(v)),
                );
                make_opt_row("FPS", seg.upcast_ref(), false)
            };
            let quality_row = {
                let qs = Rc::clone(&quality_state);
                let (seg, _) = make_seg_pills(
                    &[
                        (ExportQuality::High, "Yüksek"),
                        (ExportQuality::Balanced, "Dengeli"),
                        (ExportQuality::Compact, "Küçük"),
                    ],
                    quality_state.get(),
                    Rc::new(move |v| qs.set(v)),
                );
                make_opt_row("Kalite", seg.upcast_ref(), false)
            };
            let audio_mode_row = {
                let ams = Rc::clone(&audio_mode_state);
                let (seg, _) = make_seg_pills(
                    &[
                        (AudioExportMode::MixToStereo, "Birleştir"),
                        (AudioExportMode::KeepSeparateTracks, "Ayrı İzler"),
                    ],
                    audio_mode_state.get(),
                    Rc::new(move |v| ams.set(v)),
                );
                make_opt_row("Ses", seg.upcast_ref(), false)
            };

            // GIF satırları
            let gif_res_row = {
                let ghs = Rc::clone(&gif_height_state);
                let (seg, _) = make_seg_pills(
                    &[(480u32, "480p"), (720u32, "720p")],
                    gif_height_state.get(),
                    Rc::new(move |v| ghs.set(v)),
                );
                make_opt_row("Çözünürlük", seg.upcast_ref(), true)
            };
            let gif_fps_row = {
                let gfs = Rc::clone(&gif_fps_state);
                let (seg, _) = make_seg_pills(
                    &[(15u32, "15"), (20u32, "20")],
                    gif_fps_state.get(),
                    Rc::new(move |v| gfs.set(v)),
                );
                make_opt_row("FPS", seg.upcast_ref(), false)
            };

            // Ses satırları
            let audio_fmt_row = {
                let afs = Rc::clone(&audio_fmt_state);
                let (seg, _) = make_seg_pills(
                    &[(AudioOnlyFormat::Mp3, "MP3"), (AudioOnlyFormat::Wav, "WAV")],
                    audio_fmt_state.get(),
                    Rc::new(move |v| afs.set(v)),
                );
                make_opt_row("Biçim", seg.upcast_ref(), true)
            };
            let audio_norm_row = {
                let sw = gtk4::Switch::builder()
                    .active(normalize_state.get())
                    .valign(gtk4::Align::Center)
                    .build();
                let ns = Rc::clone(&normalize_state);
                sw.connect_state_set(move |_, active| {
                    ns.set(active);
                    glib::Propagation::Proceed
                });
                make_opt_row("Ses Dengele", sw.upcast_ref(), false)
            };

            for r in [
                &container_row,
                &res_row,
                &fps_row,
                &quality_row,
                &audio_mode_row,
                &gif_res_row,
                &gif_fps_row,
                &audio_fmt_row,
                &audio_norm_row,
            ] {
                options_card.append(r);
            }

            let summary_lbl = gtk4::Label::builder()
                .halign(gtk4::Align::Start)
                .wrap(true)
                .xalign(0.0)
                .css_classes(["editor-export-summary"])
                .build();

            let refresh_dialog_ui: Rc<dyn Fn()> = {
                let preset_state = Rc::clone(&preset_state);
                let crop_state = Rc::clone(&crop_state);
                let normalize_state = Rc::clone(&normalize_state);
                let container_row = container_row.clone();
                let res_row = res_row.clone();
                let fps_row = fps_row.clone();
                let quality_row = quality_row.clone();
                let audio_mode_row = audio_mode_row.clone();
                let gif_res_row = gif_res_row.clone();
                let gif_fps_row = gif_fps_row.clone();
                let audio_fmt_row = audio_fmt_row.clone();
                let audio_norm_row = audio_norm_row.clone();
                let summary_lbl = summary_lbl.clone();
                let cuts_for_summary = cut_ranges.clone();
                let mute_count_for_summary = mute_ranges.len();
                Rc::new(move || {
                    let p = preset_state.get();
                    let is_video = matches!(
                        p,
                        ExportPreset::StandardMp4
                            | ExportPreset::Shorts9x16
                            | ExportPreset::WebM
                    );
                    let is_gif = p == ExportPreset::Gif;
                    let is_audio = p == ExportPreset::Audio;

                    container_row.set_visible(is_video);
                    res_row.set_visible(is_video);
                    fps_row.set_visible(is_video);
                    quality_row.set_visible(is_video);
                    audio_mode_row.set_visible(is_video);
                    gif_res_row.set_visible(is_gif);
                    gif_fps_row.set_visible(is_gif);
                    audio_fmt_row.set_visible(is_audio);
                    audio_norm_row.set_visible(is_audio);

                    summary_lbl.set_label(&format_export_summary(
                        start_secs,
                        end_secs,
                        speed_val,
                        crop_state.get(),
                        fade_in_val.max(fade_out_val),
                        normalize_state.get(),
                        !is_audio,
                        &cuts_for_summary,
                        if is_gif { 0 } else { mute_count_for_summary },
                    ));
                })
            };

            let (preset_seg, _) = {
                let preset_state = Rc::clone(&preset_state);
                let container_state = Rc::clone(&container_state);
                let container_btns_cell = Rc::clone(&container_btns_cell);
                let crop_state = Rc::clone(&crop_state);
                let orig_crop = base_edit.aspect_crop;
                let refresh_dialog_ui = Rc::clone(&refresh_dialog_ui);
                make_seg_pills(
                    &[
                        (ExportPreset::StandardMp4, "Standart MP4"),
                        (ExportPreset::Shorts9x16, "Shorts (9:16)"),
                        (ExportPreset::Gif, "GIF"),
                        (ExportPreset::Audio, "Ses (MP3)"),
                        (ExportPreset::WebM, "WebM"),
                    ],
                    preset_state.get(),
                    Rc::new(move |p| {
                        preset_state.set(p);
                        match p {
                            ExportPreset::StandardMp4 => {
                                container_state.set(ExportContainer::Mp4);
                                crop_state.set(if orig_crop == AspectCrop::Portrait9x16 {
                                    AspectCrop::Original
                                } else {
                                    orig_crop
                                });
                            }
                            ExportPreset::Shorts9x16 => {
                                container_state.set(ExportContainer::Mp4);
                                crop_state.set(AspectCrop::Portrait9x16);
                            }
                            ExportPreset::WebM => {
                                container_state.set(ExportContainer::WebM);
                                crop_state.set(orig_crop);
                            }
                            ExportPreset::Gif => {
                                crop_state.set(orig_crop);
                            }
                            ExportPreset::Audio => {}
                        }
                        let want_container = container_state.get();
                        for (c, btn) in container_btns_cell.borrow().iter() {
                            if btn.is_active() != (*c == want_container) {
                                btn.set_active(*c == want_container);
                            }
                        }
                        refresh_dialog_ui();
                    }),
                )
            };
            let preset_scroll = gtk4::ScrolledWindow::builder()
                .hscrollbar_policy(gtk4::PolicyType::Automatic)
                .vscrollbar_policy(gtk4::PolicyType::Never)
                .child(&preset_seg)
                .build();
            preset_box.append(&preset_scroll);

            refresh_dialog_ui();

            body.append(&preset_box);
            body.append(&options_card);
            body.append(&summary_lbl);
            root.append(&body);

            // Alt butonlar: Vazgeç | ... | Farklı Kaydet… | Kütüphaneye Aktar
            let footer = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(8)
                .css_classes(["editor-export-footer"])
                .build();
            let cancel_btn = gtk4::Button::builder()
                .label("Vazgeç")
                .css_classes(["editor-action-btn"])
                .build();
            let save_as_btn = gtk4::Button::builder()
                .label("Farklı Kaydet…")
                .css_classes(["editor-action-btn"])
                .build();
            let export_lib_btn = gtk4::Button::builder()
                .label("Kütüphaneye Aktar")
                .css_classes(["suggested-action", "editor-action-primary-btn"])
                .build();
            footer.append(&cancel_btn);
            footer.append(&gtk4::Box::builder().hexpand(true).build());
            footer.append(&save_as_btn);
            footer.append(&export_lib_btn);
            root.append(&footer);

            dlg.set_child(Some(&root));

            {
                let dlg = dlg.clone();
                cancel_btn.connect_clicked(move |_| {
                    dlg.close();
                });
            }

            // Seçili ayarlara göre varsayılan dosya yolu ve dışa aktarma işi oluşturucu
            let default_output_and_ext: Rc<dyn Fn() -> (PathBuf, &'static str, String)> = {
                let input_path = input_path.clone();
                let preset_state = Rc::clone(&preset_state);
                let container_state = Rc::clone(&container_state);
                let crop_state = Rc::clone(&crop_state);
                let audio_fmt_state = Rc::clone(&audio_fmt_state);
                Rc::new(move || match preset_state.get() {
                    ExportPreset::Gif => (
                        suggest_export_path(&input_path, "gif", "gif"),
                        "gif",
                        "GIF".to_string(),
                    ),
                    ExportPreset::Audio => {
                        let fmt = audio_fmt_state.get();
                        let ext = fmt.extension();
                        (
                            suggest_export_path(&input_path, "ses", ext),
                            ext,
                            format!("Ses ({})", ext.to_ascii_uppercase()),
                        )
                    }
                    ExportPreset::Shorts9x16 => {
                        let c = container_state.get();
                        let ext = c.extension();
                        (
                            suggest_export_path(&input_path, "shorts", ext),
                            ext,
                            "Shorts (9:16)".to_string(),
                        )
                    }
                    ExportPreset::WebM => {
                        let c = container_state.get();
                        let ext = c.extension();
                        (
                            suggest_export_path(&input_path, "kirpildi", ext),
                            ext,
                            "WebM".to_string(),
                        )
                    }
                    ExportPreset::StandardMp4 => {
                        let c = container_state.get();
                        let ext = c.extension();
                        let suffix = if crop_state.get() == AspectCrop::Square1x1 {
                            "kare-1x1"
                        } else {
                            "kirpildi"
                        };
                        (
                            suggest_export_path(&input_path, suffix, ext),
                            ext,
                            format!("Dışa Aktar ({})", ext.to_ascii_uppercase()),
                        )
                    }
                })
            };

            let start_job: Rc<dyn Fn(PathBuf, ExportKind, String)> = {
                let launch_export = Rc::clone(&launch_export);
                let input_path = input_path.clone();
                let mixes = mixes.clone();
                let preset_state = Rc::clone(&preset_state);
                let container_state = Rc::clone(&container_state);
                let res_state = Rc::clone(&res_state);
                let fps_state = Rc::clone(&fps_state);
                let quality_state = Rc::clone(&quality_state);
                let audio_mode_state = Rc::clone(&audio_mode_state);
                let crop_state = Rc::clone(&crop_state);
                let gif_height_state = Rc::clone(&gif_height_state);
                let gif_fps_state = Rc::clone(&gif_fps_state);
                let audio_fmt_state = Rc::clone(&audio_fmt_state);
                let normalize_state = Rc::clone(&normalize_state);
                let cuts_for_job = cut_ranges.clone();
                let mutes_for_job = mute_ranges.clone();
                Rc::new(move |output_path: PathBuf, kind: ExportKind, label: String| {
                    let status = format!("{label}…");
                    match preset_state.get() {
                        ExportPreset::Gif => {
                            let req = GifExportRequest {
                                input_path: input_path.clone(),
                                output_path,
                                start_secs,
                                end_secs,
                                max_height: gif_height_state.get(),
                                fps: gif_fps_state.get(),
                                speed: speed_val,
                                aspect_crop: crop_state.get(),
                                cut_ranges: cuts_for_job.clone(),
                            };
                            launch_export(
                                status,
                                Box::new(move |cancel, tx| {
                                    match export_gif(&req, &cancel, |p| {
                                        let _ = tx.send(ExportMsg::Progress(p));
                                    }) {
                                        Ok(path) => {
                                            let _ = tx.send(ExportMsg::Done { kind, label, path });
                                        }
                                        Err(rustrec_media::MediaError::Cancelled) => {
                                            let _ = tx.send(ExportMsg::Cancelled);
                                        }
                                        Err(err) => {
                                            let _ = tx.send(ExportMsg::Failed(err.to_string()));
                                        }
                                    }
                                }),
                            );
                        }
                        ExportPreset::Audio => {
                            let req = AudioOnlyExportRequest {
                                input_path: input_path.clone(),
                                output_path,
                                start_secs,
                                end_secs,
                                format: audio_fmt_state.get(),
                                audio_stream_count: audio_count,
                                audio_mixes: mixes.clone(),
                                speed: speed_val,
                                fade_in_secs: fade_in_val,
                                fade_out_secs: fade_out_val,
                                normalize_audio: normalize_state.get(),
                                cut_ranges: cuts_for_job.clone(),
                                mute_ranges: mutes_for_job.clone(),
                            };
                            launch_export(
                                status,
                                Box::new(move |cancel, tx| {
                                    match export_audio_only(&req, &cancel, |p| {
                                        let _ = tx.send(ExportMsg::Progress(p));
                                    }) {
                                        Ok(path) => {
                                            let _ = tx.send(ExportMsg::Done { kind, label, path });
                                        }
                                        Err(rustrec_media::MediaError::Cancelled) => {
                                            let _ = tx.send(ExportMsg::Cancelled);
                                        }
                                        Err(err) => {
                                            let _ = tx.send(ExportMsg::Failed(err.to_string()));
                                        }
                                    }
                                }),
                            );
                        }
                        ExportPreset::StandardMp4
                        | ExportPreset::Shorts9x16
                        | ExportPreset::WebM => {
                            let edit = VideoEditOptions {
                                speed: speed_val,
                                fade_in_secs: fade_in_val,
                                fade_out_secs: fade_out_val,
                                aspect_crop: crop_state.get(),
                                normalize_audio: normalize_state.get(),
                                container: container_state.get(),
                                resolution: res_state.get(),
                                fps: fps_state.get(),
                                quality: quality_state.get(),
                                cut_ranges: cuts_for_job.clone(),
                                mute_ranges: mutes_for_job.clone(),
                            };
                            let req = TrimRequest {
                                input_path: input_path.clone(),
                                output_path,
                                start_secs,
                                end_secs,
                                mode: TrimMode::AccurateReencode,
                                audio_mode: audio_mode_state.get(),
                                audio_stream_count: audio_count,
                                audio_mixes: mixes.clone(),
                                edit,
                            };
                            launch_export(
                                status,
                                Box::new(move |cancel, tx| {
                                    match trim_video(&req, &cancel, |p| {
                                        let _ = tx.send(ExportMsg::Progress(p));
                                    }) {
                                        Ok(path) => {
                                            let _ = tx.send(ExportMsg::Done { kind, label, path });
                                        }
                                        Err(rustrec_media::MediaError::Cancelled) => {
                                            let _ = tx.send(ExportMsg::Cancelled);
                                        }
                                        Err(err) => {
                                            let _ = tx.send(ExportMsg::Failed(err.to_string()));
                                        }
                                    }
                                }),
                            );
                        }
                    }
                })
            };

            {
                let dlg = dlg.clone();
                let default_output_and_ext = Rc::clone(&default_output_and_ext);
                let start_job = Rc::clone(&start_job);
                export_lib_btn.connect_clicked(move |_| {
                    let (path, _ext, label) = default_output_and_ext();
                    dlg.close();
                    start_job(path, ExportKind::LibraryTrim, label);
                });
            }
            {
                let dlg = dlg.clone();
                let host_win_c = host_win.clone();
                let default_output_and_ext = Rc::clone(&default_output_and_ext);
                let start_job = Rc::clone(&start_job);
                save_as_btn.connect_clicked(move |_| {
                    let (suggested, ext, label) = default_output_and_ext();
                    let file_filter = gtk4::FileFilter::new();
                    file_filter.set_name(Some(&format!("*.{ext}")));
                    file_filter.add_suffix(ext);
                    let filters = gio::ListStore::new::<gtk4::FileFilter>();
                    filters.append(&file_filter);
                    let file_dlg = gtk4::FileDialog::builder()
                        .title("Farklı Kaydet")
                        .filters(&filters)
                        .default_filter(&file_filter)
                        .initial_name(
                            suggested
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("cikti"),
                        )
                        .build();
                    if let Some(dir) = suggested.parent() {
                        file_dlg.set_initial_folder(Some(&gio::File::for_path(dir)));
                    }
                    let dlg_c = dlg.clone();
                    let start_job = Rc::clone(&start_job);
                    file_dlg.save(host_win_c.as_ref(), gio::Cancellable::NONE, move |res| {
                        let Ok(file) = res else {
                            return;
                        };
                        let Some(mut chosen) = file.path() else {
                            return;
                        };
                        if chosen.extension().is_none() {
                            chosen.set_extension(ext);
                        }
                        dlg_c.close();
                        start_job(chosen, ExportKind::ExternalSave, label);
                    });
                });
            }

            dlg.present(host_win.as_ref());
        });
    }

    // Tek kullanımlık Discord (<10 MB) aksiyonu — geçici önbelleğe yazar, kütüphaneye eklemez
    {
        let launch_export = Rc::clone(&launch_export);
        let timeline = timeline.clone();
        let clip_state = Rc::clone(&clip_state);
        let mixer_state = Rc::clone(&mixer_state);
        let cfg_for_discord = config.clone();
        let target_mb = config.export.discord_target_mb;
        let audio_kbps = config.export.discord_audio_kbps;
        let discord_card = discord_card.clone();
        let discord_ready_path = Rc::clone(&discord_ready_path);

        discord_btn.connect_clicked(move |_| {
            if let Some(prev) = discord_ready_path.borrow_mut().take() {
                remove_one_off_discord_export(&prev);
            }
            discord_card.set_visible(false);

            let (s, e) = timeline.range();
            let cuts_for_job = timeline.cut_ranges();
            let mutes_for_job = timeline.mute_ranges();
            let input_for_job = clip_state.borrow().file_path.clone();
            let mixes_for_job = mixer_state.borrow().clone();
            let cfg_for_job = cfg_for_discord.clone();
            launch_export(
                "Discord (<10 MB) hazırlanıyor…".to_string(),
                Box::new(move |cancel, tx| {
                    let output_path = prepare_one_off_discord_output(&cfg_for_job, &input_for_job);
                    let req = DiscordExportRequest {
                        input_path: input_for_job,
                        output_path,
                        start_secs: Some(s),
                        end_secs: Some(e),
                        target_mb,
                        audio_kbps,
                        audio_mixes: mixes_for_job,
                        cut_ranges: cuts_for_job,
                        mute_ranges: mutes_for_job,
                    };
                    match export_for_discord(&req, &cancel, |p| {
                        let _ = tx.send(ExportMsg::Progress(p));
                    }) {
                        Ok(path) => {
                            let _ = tx.send(ExportMsg::Done {
                                kind: ExportKind::OneOffDiscord,
                                label: "Discord (<10 MB)".to_string(),
                                path,
                            });
                        }
                        Err(rustrec_media::MediaError::Cancelled) => {
                            let _ = tx.send(ExportMsg::Cancelled);
                        }
                        Err(err) => {
                            let _ = tx.send(ExportMsg::Failed(err.to_string()));
                        }
                    }
                }),
            );
        });
    }

    // 100ms oynatma konumu ve süre güncellemesi (yalnızca değer değiştiğinde UI günceller)
    {
        let view_weak = view.downgrade();
        let closed_flag = Rc::clone(&closed_flag);
        let player_cell = Rc::clone(&player_cell);
        let timeline = timeline.clone();
        let cur_time_lbl = cur_time_lbl.clone();
        let total_time_lbl = total_time_lbl.clone();
        let detail_duration_lbl = detail_duration_lbl.clone();
        let play_pause_btn = play_pause_btn.clone();
        let last_dur = Cell::new(clip.duration_secs);
        let last_time_text = RefCell::new(String::from("0:00"));
        let last_paused: Cell<Option<bool>> = Cell::new(None);

        glib::timeout_add_local(Duration::from_millis(100), move || {
            if closed_flag.get() {
                return glib::ControlFlow::Break;
            }
            let Some(v) = view_weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if v.root().is_none() {
                return glib::ControlFlow::Break;
            }
            if let Some(player) = player_cell.borrow().as_ref() {
                player.drain_events();
                let dur = player.duration();
                if dur > 0.0 && (dur - last_dur.get()).abs() > 0.2 {
                    last_dur.set(dur);
                    timeline.set_duration(dur);
                    total_time_lbl.set_label(&format_editor_time(dur));
                    detail_duration_lbl.set_label(&format_duration_human(dur));
                }
                let raw_pos = player.time_pos();
                let raw_paused = player.is_paused();
                let (_trim_s, trim_e) = timeline.range();
                let cuts = timeline.cut_ranges();
                let pos = if let Some((target, pause_now)) =
                    cut_skip_target(raw_pos, raw_paused, trim_e, &cuts)
                {
                    if pause_now {
                        player.set_pause(true);
                    }
                    player.seek_absolute(target);
                    target
                } else if should_pause_at_trim_end(raw_pos, raw_paused, trim_e) {
                    player.set_pause(true);
                    player.seek_absolute(trim_e);
                    trim_e
                } else {
                    raw_pos
                };
                timeline.set_position(pos);
                let formatted = format_editor_time(pos);
                if *last_time_text.borrow() != formatted {
                    cur_time_lbl.set_label(&formatted);
                    *last_time_text.borrow_mut() = formatted;
                }
                let paused = player.is_paused();
                if last_paused.get() != Some(paused) {
                    last_paused.set(Some(paused));
                    play_pause_btn.set_icon_name(if paused {
                        "media-playback-start-symbolic"
                    } else {
                        "media-playback-pause-symbolic"
                    });
                }
            }
            glib::ControlFlow::Continue
        });
    }

    // Tam ekran önizleme yardımcısı (WeakRef ile `view` referans döngüsünü önler)
    let is_fullscreen = Rc::new(Cell::new(false));
    let toggle_fullscreen: Rc<dyn Fn()> = {
        let is_fullscreen = Rc::clone(&is_fullscreen);
        let view_weak = view.downgrade();
        let window_bar_weak = window_bar.downgrade();
        let right_sidebar_weak = right_sidebar.downgrade();
        let fullscreen_btn_weak = fullscreen_btn.downgrade();
        Rc::new(move || {
            let next = !is_fullscreen.get();
            is_fullscreen.set(next);
            if let Some(bar) = window_bar_weak.upgrade() {
                bar.set_visible(!next);
            }
            if let Some(sidebar) = right_sidebar_weak.upgrade() {
                sidebar.set_visible(!next);
            }
            if let Some(btn) = fullscreen_btn_weak.upgrade() {
                btn.set_icon_name(if next {
                    "view-restore-symbolic"
                } else {
                    "view-fullscreen-symbolic"
                });
            }
            if let Some(win) = view_weak
                .upgrade()
                .and_then(|v| v.root())
                .and_then(|r| r.downcast::<gtk4::Window>().ok())
            {
                if next {
                    win.fullscreen();
                } else {
                    win.unfullscreen();
                }
            }
        })
    };
    {
        let tf = Rc::clone(&toggle_fullscreen);
        fullscreen_btn.connect_clicked(move |_| tf());
    }

    // Üst düzey pencereye takılan Capture klavye denetleyicisi takibi (WeakRef, sızıntısız)
    let attached_win: Rc<RefCell<Option<glib::WeakRef<gtk4::Window>>>> =
        Rc::new(RefCell::new(None));
    let key_ctrl = gtk4::EventControllerKey::new();
    key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);

    // Kapatma / tam temizlik yardımcısı (idempotent; ×, Esc, Sil onayı veya pencere kapanışı için ortak)
    let teardown_editor: Rc<dyn Fn()> = {
        let closed_flag = Rc::clone(&closed_flag);
        let bg_cancel = Arc::clone(&bg_cancel);
        let active_cancel = Rc::clone(&active_cancel);
        let player_cell = Rc::clone(&player_cell);
        let is_fullscreen = Rc::clone(&is_fullscreen);
        let discord_ready_path = Rc::clone(&discord_ready_path);
        let timeline = timeline.clone();
        let attached_win = Rc::clone(&attached_win);
        let key_ctrl = key_ctrl.clone();
        let view_weak = view.downgrade();
        Rc::new(move || {
            if closed_flag.replace(true) {
                return;
            }
            bg_cancel.store(true, Ordering::Relaxed);
            if let Some(flag) = active_cancel.borrow().as_ref() {
                flag.store(true, Ordering::Relaxed);
            }
            if let Some(win_weak) = attached_win.borrow_mut().take() {
                if let Some(win) = win_weak.upgrade() {
                    win.remove_controller(&key_ctrl);
                    if is_fullscreen.get() {
                        win.unfullscreen();
                    }
                }
            } else if is_fullscreen.get() {
                if let Some(win) = view_weak
                    .upgrade()
                    .and_then(|v| v.root())
                    .and_then(|r| r.downcast::<gtk4::Window>().ok())
                {
                    win.unfullscreen();
                }
            }
            is_fullscreen.set(false);

            GL_UPDATE_TARGETS.with(|map| {
                map.borrow_mut().remove(&gl_token);
            });
            MEDIA_READY_TARGETS.with(|map| {
                map.borrow_mut().remove(&media_token);
            });

            if let Some(tmp_discord) = discord_ready_path.borrow_mut().take() {
                remove_one_off_discord_export(&tmp_discord);
            }

            timeline.clear_media();

            if let Some(player) = player_cell.borrow_mut().take() {
                player.set_pause(true);
                drop(player);
            }
        })
    };

    // Kullanıcı kapatma tetikleyicisi (`×` / `Esc`)
    let trigger_close: Rc<dyn Fn()> = {
        let active_cancel = Rc::clone(&active_cancel);
        let bg_cancel = Arc::clone(&bg_cancel);
        let player_cell = Rc::clone(&player_cell);
        let is_fullscreen = Rc::clone(&is_fullscreen);
        let view_weak = view.downgrade();
        let on_back = Rc::clone(&on_back);
        Rc::new(move || {
            bg_cancel.store(true, Ordering::Relaxed);
            if is_fullscreen.get() {
                if let Some(win) = view_weak
                    .upgrade()
                    .and_then(|v| v.root())
                    .and_then(|r| r.downcast::<gtk4::Window>().ok())
                {
                    win.unfullscreen();
                }
                is_fullscreen.set(false);
            }
            if let Some(flag) = active_cancel.borrow().as_ref() {
                flag.store(true, Ordering::Relaxed);
            }
            if let Some(player) = player_cell.borrow().as_ref() {
                player.set_pause(true);
            }
            on_back();
        })
    };

    {
        let trigger_close = Rc::clone(&trigger_close);
        close_btn.connect_clicked(move |_| trigger_close());
    }

    // Düzenleyici klavye kısayolları (üst düzey pencerede Capture fazında; Entry/Popover odaklıyken devre dışı)
    {
        view.set_focusable(true);
        let view_weak = view.downgrade();
        let player_cell = Rc::clone(&player_cell);
        let toggle_play = Rc::clone(&toggle_play);
        let do_undo_trim = Rc::clone(&do_undo_trim);
        let mute_btn = mute_btn.clone();
        let set_in_btn = set_in_btn.clone();
        let set_out_btn = set_out_btn.clone();
        let cut_btn = cut_btn.clone();
        let is_fullscreen = Rc::clone(&is_fullscreen);
        let toggle_fullscreen = Rc::clone(&toggle_fullscreen);
        let trigger_close = Rc::clone(&trigger_close);
        key_ctrl.connect_key_pressed(move |_, key, _, mods| {
            let Some(view_for_focus) = view_weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if !view_for_focus.is_mapped() {
                return glib::Propagation::Proceed;
            }
            let win = view_for_focus
                .root()
                .and_then(|r| r.downcast::<gtk4::Window>().ok());
            let focus = win
                .as_ref()
                .and_then(gtk4::prelude::GtkWindowExt::focus);
            if let Some(ref f) = focus {
                if is_inside_popover(f) {
                    return glib::Propagation::Proceed;
                }
                if f != &view_for_focus && !f.is_ancestor(&view_for_focus) {
                    return glib::Propagation::Proceed;
                }
            }
            let entry_focused = focus.as_ref().is_some_and(|w| {
                w.is::<gtk4::Editable>() || w.is::<gtk4::Entry>() || w.is::<gtk4::Text>()
            });
            // Ctrl+Z: Entry odaklı değilken son kırpma değişikliğini geri al
            if mods.contains(gdk::ModifierType::CONTROL_MASK)
                && !mods.intersects(
                    gdk::ModifierType::ALT_MASK
                        | gdk::ModifierType::SUPER_MASK
                        | gdk::ModifierType::SHIFT_MASK,
                )
                && !entry_focused
                && matches!(key, gdk::Key::z | gdk::Key::Z)
            {
                do_undo_trim();
                return glib::Propagation::Stop;
            }
            if mods.intersects(
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SUPER_MASK,
            ) {
                return glib::Propagation::Proceed;
            }
            if entry_focused {
                if key == gdk::Key::Escape {
                    view_for_focus.grab_focus();
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }

            let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
            match key {
                gdk::Key::Escape => {
                    if is_fullscreen.get() {
                        toggle_fullscreen();
                    } else {
                        trigger_close();
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::space => {
                    toggle_play();
                    glib::Propagation::Stop
                }
                gdk::Key::Left => {
                    if let Some(player) = player_cell.borrow().as_ref() {
                        if shift {
                            player.step_frame(false);
                        } else {
                            player.seek_relative(-1.0);
                        }
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::Right => {
                    if let Some(player) = player_cell.borrow().as_ref() {
                        if shift {
                            player.step_frame(true);
                        } else {
                            player.seek_relative(1.0);
                        }
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::i | gdk::Key::I | gdk::Key::idotless | gdk::Key::Iabovedot => {
                    set_in_btn.emit_clicked();
                    glib::Propagation::Stop
                }
                gdk::Key::o | gdk::Key::O => {
                    set_out_btn.emit_clicked();
                    glib::Propagation::Stop
                }
                gdk::Key::b | gdk::Key::B => {
                    cut_btn.emit_clicked();
                    glib::Propagation::Stop
                }
                gdk::Key::m | gdk::Key::M => {
                    mute_btn.emit_clicked();
                    glib::Propagation::Stop
                }
                gdk::Key::f | gdk::Key::F => {
                    toggle_fullscreen();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        {
            let attached_win = Rc::clone(&attached_win);
            let key_ctrl = key_ctrl.clone();
            view.connect_map(move |v| {
                if attached_win.borrow().is_none() {
                    if let Some(win) = v.root().and_then(|r| r.downcast::<gtk4::Window>().ok()) {
                        win.add_controller(key_ctrl.clone());
                        *attached_win.borrow_mut() = Some(win.downgrade());
                    }
                }
                v.grab_focus();
            });
        }
        {
            let attached_win = Rc::clone(&attached_win);
            let key_ctrl = key_ctrl.clone();
            view.connect_unmap(move |_| {
                if let Some(win_weak) = attached_win.borrow_mut().take() {
                    if let Some(win) = win_weak.upgrade() {
                        win.remove_controller(&key_ctrl);
                    }
                }
            });
        }
    }

    // `root_stack.remove(&editor_view)` sırasında GL unrealize edildikten hemen sonra `root` None olur;
    // tüm kaynakları (MpvPlayer, Capture key_ctrl, Discord geçici dosyası, filmstrip, threadler) temizle.
    {
        let teardown = Rc::clone(&teardown_editor);
        view.connect_notify_local(Some("root"), move |v, _| {
            if v.root().is_none() {
                teardown();
            }
        });
    }
    {
        let teardown = Rc::clone(&teardown_editor);
        view.connect_destroy(move |_| {
            teardown();
        });
    }

    view
}

fn make_divider() -> gtk4::Box {
    gtk4::Box::builder()
        .hexpand(true)
        .css_classes(["editor-divider"])
        .build()
}

fn make_section_title(text: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .halign(gtk4::Align::Start)
        .css_classes(["editor-section-title"])
        .build()
}

fn make_stacked_field(label: &str, value: &str) -> (gtk4::Box, gtk4::Label) {
    let container = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(2)
        .build();
    let k = gtk4::Label::builder()
        .label(label)
        .halign(gtk4::Align::Start)
        .css_classes(["editor-field-label"])
        .build();
    let v = gtk4::Label::builder()
        .label(value)
        .tooltip_text(value)
        .halign(gtk4::Align::Start)
        .wrap(true)
        .wrap_mode(gtk4::pango::WrapMode::WordChar)
        .xalign(0.0)
        .css_classes(["editor-field-value"])
        .build();
    container.append(&k);
    container.append(&v);
    (container, v)
}

fn make_key_value_row(label: &str, value: &str) -> gtk4::Box {
    let row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .build();
    let k = gtk4::Label::builder()
        .label(label)
        .halign(gtk4::Align::Start)
        .width_chars(13)
        .xalign(0.0)
        .css_classes(["editor-field-label"])
        .build();
    let v = gtk4::Label::builder()
        .label(value)
        .halign(gtk4::Align::Start)
        .hexpand(true)
        .xalign(0.0)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .tooltip_text(value)
        .css_classes(["editor-field-value", "tabular-nums"])
        .build();
    row.append(&k);
    row.append(&v);
    row
}

fn volume_icon_name(volume: f64, muted: bool) -> &'static str {
    if muted || volume <= 0.1 {
        "audio-volume-muted-symbolic"
    } else if volume < 35.0 {
        "audio-volume-low-symbolic"
    } else if volume < 70.0 {
        "audio-volume-medium-symbolic"
    } else {
        "audio-volume-high-symbolic"
    }
}

/// Editör zaman okuyucusu biçimi: `0:45`, `2:00`, `1:05:12`
pub fn format_editor_time(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0:00".to_string();
    }
    let total = secs.round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn format_range_summary(start: f64, end: f64, cut_ranges: &[CutRange]) -> String {
    let raw_dur = (end - start).max(0.0);
    if cut_ranges.is_empty() {
        format!(
            "{} – {} · {:.1} sn",
            format_editor_time(start),
            format_editor_time(end),
            raw_dur
        )
    } else {
        let kept = effective_output_duration(
            start,
            end,
            &VideoEditOptions {
                cut_ranges: cut_ranges.to_vec(),
                ..VideoEditOptions::default()
            },
        );
        format!(
            "{} – {} · Çıktı {:.1} sn ({} kesit)",
            format_editor_time(start),
            format_editor_time(end),
            kept,
            cut_ranges.len()
        )
    }
}

fn format_duration_human(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0 sn".to_string();
    }
    let total = secs.round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours} sa {minutes} dk {seconds} sn")
    } else if minutes > 0 {
        format!("{minutes} dk {seconds:02} sn")
    } else {
        format!("{seconds} sn")
    }
}

fn format_video_quality(height: u32, fps: f64) -> String {
    let fps_rounded = if fps.is_finite() && fps > 0.0 {
        Some(fps.round() as u32)
    } else {
        None
    };
    match (height > 0, fps_rounded) {
        (true, Some(f)) => format!("{height}p, {f} fps"),
        (true, None) => format!("{height}p"),
        (false, Some(f)) => format!("{f} fps"),
        (false, None) => "Bilinmiyor".to_string(),
    }
}

fn format_audio_channels(clip: &ClipMetadata) -> String {
    let count = clip.audio_streams.len();
    if count == 0 {
        return "Ses yok".to_string();
    }
    let names: Vec<String> = clip
        .audio_streams
        .iter()
        .enumerate()
        .map(|(i, s)| {
            s.title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("Kanal {}", i + 1))
        })
        .collect();
    if count == 1 {
        format!("1 kanal ({})", names[0])
    } else {
        format!("{count} kanal ({})", names.join(", "))
    }
}

/// Yerel saat diliminde okunaklı Türkçe tarih + saat: `21 Ara 2026, 22:14`
pub fn format_turkish_datetime(dt: DateTime<Utc>) -> String {
    let local = dt.with_timezone(&Local);
    format_turkish_date_parts(
        local.day(),
        local.month(),
        local.year(),
        local.hour(),
        local.minute(),
    )
}

fn format_turkish_date_parts(day: u32, month: u32, year: i32, hour: u32, minute: u32) -> String {
    let month_tr = match month {
        1 => "Oca",
        2 => "Şub",
        3 => "Mar",
        4 => "Nis",
        5 => "May",
        6 => "Haz",
        7 => "Tem",
        8 => "Ağu",
        9 => "Eyl",
        10 => "Eki",
        11 => "Kas",
        12 => "Ara",
        _ => "?",
    };
    format!("{day} {month_tr} {year}, {hour:02}:{minute:02}")
}

fn build_file_uri_list(path: &Path) -> String {
    let file = gio::File::for_path(path);
    format!("{}\r\n", file.uri())
}

fn try_copy_via_stdin_tool(bin: &str, args: &[&str], payload: &[u8]) -> bool {
    let Ok(mut child) = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(payload).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
    }
    child.wait().is_ok_and(|s| s.success())
}

/// Dosyayı `text/uri-list` olarak sistem panosuna kopyalar (`wl-copy`, `xclip` ve GTK4 pano yedeği).
pub fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err(format!("dosya bulunamadı: {}", path.display()));
    }
    let uri_list = build_file_uri_list(path);
    let uri_bytes = uri_list.as_bytes();

    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && try_copy_via_stdin_tool("wl-copy", &["--type", "text/uri-list"], uri_bytes)
    {
        return Ok(());
    }

    if std::env::var_os("DISPLAY").is_some()
        && try_copy_via_stdin_tool(
            "xclip",
            &["-selection", "clipboard", "-t", "text/uri-list"],
            uri_bytes,
        )
    {
        return Ok(());
    }

    if let Some(display) = gdk::Display::default() {
        let clipboard = display.clipboard();
        let file = gio::File::for_path(path);
        let file_list = gdk::FileList::from_array(std::slice::from_ref(&file));
        let p_list = gdk::ContentProvider::for_value(&file_list.to_value());
        let p_file = gdk::ContentProvider::for_value(&file.to_value());
        let p_uri = gdk::ContentProvider::for_bytes(
            "text/uri-list",
            &glib::Bytes::from_owned(uri_list.into_bytes()),
        );
        let union = gdk::ContentProvider::new_union(&[p_list, p_file, p_uri]);
        clipboard
            .set_content(Some(&union))
            .map_err(|e| format!("GTK panosuna yazılamadı: {e}"))?;
        return Ok(());
    }

    Err("uygun pano aracı bulunamadı (wl-copy / xclip / GTK)".to_string())
}

fn flash_copied_button(btn: &gtk4::Button, closed_flag: &Rc<Cell<bool>>) {
    btn.set_label("Kopyalandı ✓");
    let btn_weak = btn.downgrade();
    let closed_ref = Rc::clone(closed_flag);
    glib::timeout_add_local_once(Duration::from_millis(1600), move || {
        if closed_ref.get() {
            return;
        }
        if let Some(b) = btn_weak.upgrade() {
            b.set_label("Panoya Kopyala");
        }
    });
}

fn abbreviate_home_path(path: &Path) -> String {
    if let Ok(home) = std::env::var("HOME") {
        if let Ok(rel) = path.strip_prefix(&home) {
            return format!("~/{}", rel.display());
        }
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_time_and_turkish_date_formatters_work() {
        assert_eq!(format_editor_time(0.0), "0:00");
        assert_eq!(format_editor_time(45.0), "0:45");
        assert_eq!(format_editor_time(120.0), "2:00");
        assert_eq!(format_editor_time(3665.0), "1:01:05");

        assert_eq!(format_duration_human(42.0), "42 sn");
        assert_eq!(format_duration_human(125.0), "2 dk 05 sn");
        assert_eq!(format_video_quality(1080, 59.94), "1080p, 60 fps");
        assert_eq!(format_video_quality(1440, 60.0), "1440p, 60 fps");
        assert_eq!(
            format_turkish_date_parts(21, 12, 2026, 22, 14),
            "21 Ara 2026, 22:14"
        );
        assert_eq!(
            format_turkish_date_parts(5, 2, 2026, 9, 5),
            "5 Şub 2026, 09:05"
        );
    }

    #[test]
    fn clipboard_uri_list_and_missing_file_error() {
        let uri_list = build_file_uri_list(Path::new("/tmp/My Clips/CS2 clutch.mp4"));
        assert_eq!(uri_list, "file:///tmp/My%20Clips/CS2%20clutch.mp4\r\n");

        let err = copy_file_to_clipboard(Path::new("/tmp/definitely-missing-rustrec-clip.mp4"))
            .unwrap_err();
        assert!(err.contains("bulunamadı"));
    }

    #[test]
    fn crop_guide_rect_computes_accurate_framing() {
        // Orijinal kadraj rehber çizmez
        assert_eq!(crop_guide_rect(1280.0, 720.0, 1920, 1080, AspectCrop::Original), None);
        assert_eq!(crop_guide_rect(0.0, 720.0, 1920, 1080, AspectCrop::Portrait9x16), None);

        // 16:9 viewport içinde 16:9 video -> 9:16 dikey pencere ortalanır
        let (vid, guide) = crop_guide_rect(1600.0, 900.0, 1920, 1080, AspectCrop::Portrait9x16)
            .expect("9:16 guide");
        assert!((vid.w - 1600.0).abs() < 1e-3);
        assert!((guide.h - 900.0).abs() < 1e-3);
        assert!((guide.w - 506.25).abs() < 1e-2);
        assert!((guide.x - (1600.0 - 506.25) / 2.0).abs() < 1e-2);

        // 16:9 video içinde 1:1 kare pencere
        let (_, sq) =
            crop_guide_rect(1600.0, 900.0, 1920, 1080, AspectCrop::Square1x1).expect("1:1 guide");
        assert!((sq.w - 900.0).abs() < 1e-3);
        assert!((sq.h - 900.0).abs() < 1e-3);
        assert!((sq.x - 350.0).abs() < 1e-3);
    }

    #[test]
    fn export_summary_and_speed_index_helpers_work() {
        assert_eq!(speed_index_for_value(0.5), 0);
        assert_eq!(speed_index_for_value(0.75), 1);
        assert_eq!(speed_index_for_value(1.0), 2);
        assert_eq!(speed_index_for_value(1.5), 3);
        assert_eq!(speed_index_for_value(2.0), 4);

        let plain =
            format_export_summary(12.0, 28.0, 1.0, AspectCrop::Original, 0.0, false, true, &[], 0);
        assert_eq!(plain, "Aralık: 0:12 – 0:28 (16.0 sn)");

        let with_cuts = format_export_summary(
            0.0,
            20.0,
            1.0,
            AspectCrop::Original,
            0.0,
            false,
            true,
            &[CutRange {
                start_secs: 5.0,
                end_secs: 10.0,
            }],
            1,
        );
        assert!(with_cuts.contains("15.0 sn"));
        assert!(with_cuts.contains("1 kesit"));
        assert!(with_cuts.contains("1 susturma"));

        let rich = format_export_summary(
            12.0,
            28.0,
            2.0,
            AspectCrop::Portrait9x16,
            0.5,
            true,
            true,
            &[],
            0,
        );
        assert!(rich.contains("16.0 sn → 8.0 sn"));
        assert!(rich.contains("2×"));
        assert!(rich.contains("9:16"));
        assert!(rich.contains("Geçiş 0.5 sn"));
        assert!(rich.contains("Ses Dengele"));

        let audio_only =
            format_export_summary(0.0, 10.0, 1.0, AspectCrop::Portrait9x16, 1.0, true, false, &[], 0);
        assert!(!audio_only.contains("9:16"));
        assert!(audio_only.contains("Geçiş 1 sn"));
        assert!(audio_only.contains("Ses Dengele"));
    }

    #[test]
    fn detect_mic_stream_index_prefers_mic_title_then_last_editable() {
        let make_clip = |titles: &[&str]| ClipMetadata {
            id: "c1".to_string(),
            file_path: PathBuf::from("/tmp/test.mp4"),
            thumbnail_path: None,
            game: rustrec_core::GameInfo {
                name: "Test".to_string(),
                folder_name: "Test".to_string(),
                steam_app_id: None,
                window_class: None,
                window_title: None,
                pid: None,
            },
            created_at: Utc::now(),
            duration_secs: 30.0,
            width: 1920,
            height: 1080,
            fps: 60.0,
            file_size_bytes: 1024,
            video_codec: "h264".to_string(),
            audio_streams: titles
                .iter()
                .enumerate()
                .map(|(i, t)| rustrec_core::AudioStreamInfo {
                    index: i as u32,
                    codec: "opus".to_string(),
                    channels: 2,
                    sample_rate: 48_000,
                    title: Some((*t).to_string()),
                })
                .collect(),
            favorite: false,
            description: String::new(),
            tags: Vec::new(),
        };

        let c_named = make_clip(&["Mikrofon", "Oyun / Masaüstü"]);
        assert_eq!(detect_mic_stream_index(&c_named, &[0, 1]), Some(0));

        let c_fallback = make_clip(&["Track 1", "Track 2"]);
        assert_eq!(detect_mic_stream_index(&c_fallback, &[0, 1]), Some(1));

        let c_single = make_clip(&["Oyun / Masaüstü"]);
        assert_eq!(detect_mic_stream_index(&c_single, &[0]), None);
    }
}
