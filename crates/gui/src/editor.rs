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
use rustrec_core::{AppConfig, ClipMetadata};
use rustrec_media::{
    cleanup_stale_discord_exports, discord_temp_dir, export_for_discord, extract_filmstrip_frames,
    extract_waveform_peaks, filmstrip_cache_dir, prepare_one_off_discord_output,
    remove_one_off_discord_export, rename_clip, suggest_trimmed_output_path, trim_video,
    update_clip_metadata, waveform_cache_dir, AudioChannelMix, AudioExportMode,
    DiscordExportRequest, TrimMode, TrimRequest, DEFAULT_DISCORD_TEMP_MAX_AGE,
    DEFAULT_FILMSTRIP_FRAMES, DEFAULT_WAVEFORM_BUCKETS,
};

use crate::filter::{clip_display_title, format_size};
use crate::gallery::{open_with_mpv, reveal_in_file_manager};
use crate::mpv_ffi::MpvPlayer;
use crate::timeline::TrimTimeline;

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

fn deliver_timeline_media(token: u64, peaks: Vec<f32>, frames: Vec<PathBuf>) {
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
    if !frames.is_empty() {
        timeline.set_filmstrip_paths(&frames);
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
    let clip_state: Rc<RefCell<ClipMetadata>> = Rc::new(RefCell::new(clip.clone()));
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

    if player_cell.borrow().is_some() {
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

        // Video alanına tıklayınca oynat/duraklat
        {
            let click = gtk4::GestureClick::new();
            let player_cell = Rc::clone(&player_cell);
            let play_btn_ref = play_pause_btn.clone();
            click.connect_released(move |_, n_press, _, _| {
                if n_press == 1 {
                    if let Some(player) = player_cell.borrow().as_ref() {
                        let paused = player.toggle_pause();
                        play_btn_ref.set_icon_name(if paused {
                            "media-playback-start-symbolic"
                        } else {
                            "media-playback-pause-symbolic"
                        });
                    }
                }
            });
            gl_area.add_controller(click);
        }

        stage_box.append(&gl_area);
    } else {
        let fallback = adw::StatusPage::builder()
            .icon_name("video-x-generic-symbolic")
            .title("Gömülü oynatıcı başlatılamadı")
            .description("Sağ paneldeki butonla harici mpv üzerinden oynatabilir, kırpma ve Discord dışa aktarma işlemlerini burada kullanabilirsiniz.")
            .vexpand(true)
            .build();
        stage_box.append(&fallback);
    }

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
        .label(format_range_summary(0.0, clip.duration_secs))
        .valign(gtk4::Align::Center)
        .css_classes(["editor-range-pill"])
        .build();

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

    let range_lbl_update = range_pill_lbl.clone();
    let on_range_changed: Rc<dyn Fn(f64, f64)> = Rc::new(move |s: f64, e: f64| {
        range_lbl_update.set_label(&format_range_summary(s, e));
    });

    let timeline = TrimTimeline::new(clip.duration_secs, on_seek, on_range_changed);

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
                    deliver_timeline_media(media_token, peaks, frames);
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
        let player_cell = Rc::clone(&player_cell);
        play_pause_btn.connect_clicked(move |btn| {
            if let Some(player) = player_cell.borrow().as_ref() {
                let paused = player.toggle_pause();
                btn.set_icon_name(if paused {
                    "media-playback-start-symbolic"
                } else {
                    "media-playback-pause-symbolic"
                });
            }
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

    // Oynatma hızı seçici (0.5× / 1× / 1.5× / 2×)
    const SPEED_VALUES: [f64; 4] = [0.5, 1.0, 1.5, 2.0];
    let speed_model = gtk4::StringList::new(&["0.5×", "1×", "1.5×", "2×"]);
    let speed_dd = gtk4::DropDown::builder()
        .model(&speed_model)
        .selected(1)
        .tooltip_text("Oynatma hızı")
        .valign(gtk4::Align::Center)
        .css_classes(["editor-speed-dd"])
        .build();
    {
        let player_cell = Rc::clone(&player_cell);
        speed_dd.connect_selected_notify(move |dd| {
            let speed = SPEED_VALUES
                .get(dd.selected() as usize)
                .copied()
                .unwrap_or(1.0);
            if let Some(player) = player_cell.borrow().as_ref() {
                player.set_speed(speed);
            }
        });
    }
    controls_row.append(&speed_dd);

    // Hızlı kırpma işaretçileri `[` ve `]` + aralık rozeti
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

    {
        let player_cell = Rc::clone(&player_cell);
        let timeline_in = timeline.clone();
        let range_lbl_in = range_pill_lbl.clone();
        set_in_btn.connect_clicked(move |_| {
            let pos = player_cell
                .borrow()
                .as_ref()
                .map(|p| p.time_pos())
                .unwrap_or(0.0);
            let (_, e) = timeline_in.range();
            timeline_in.set_range(pos, e);
            let (s, e) = timeline_in.range();
            range_lbl_in.set_label(&format_range_summary(s, e));
        });
    }
    {
        let player_cell = Rc::clone(&player_cell);
        let timeline_out = timeline.clone();
        let range_lbl_out = range_pill_lbl.clone();
        set_out_btn.connect_clicked(move |_| {
            let pos = player_cell
                .borrow()
                .as_ref()
                .map(|p| p.time_pos())
                .unwrap_or_else(|| timeline_out.duration());
            let (s, _) = timeline_out.range();
            timeline_out.set_range(s, pos);
            let (s, e) = timeline_out.range();
            range_lbl_out.set_label(&format_range_summary(s, e));
        });
    }

    controls_row.append(&set_in_btn);
    controls_row.append(&set_out_btn);
    controls_row.append(&range_pill_lbl);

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
            let Some(stream) = clip.audio_streams.get(stream_idx) else {
                continue;
            };
            let track_label = stream
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    if editable_indices.len() == 2 && vec_idx == 0 {
                        "Oyun / Masaüstü".to_string()
                    } else if editable_indices.len() == 2 && vec_idx == 1 {
                        "Mikrofon".to_string()
                    } else {
                        format!("Kanal {}", vec_idx + 1)
                    }
                });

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

        timeline_deck.append(&mixer_strip);
    }

    let kbd_hint = gtk4::Label::builder()
        .label("Space: Oynat  ·  ←/→: ±1 sn (Shift: kare)  ·  I/O: Kırp  ·  M: Sessiz  ·  F: Tam Ekran  ·  Esc: Çık")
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

    // --- Üst Eylem Düğmeleri ---
    let actions_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(10)
        .build();

    let discord_btn = gtk4::Button::builder()
        .label("Discord (<10 MB)")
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

    // İkincil düğme: Dışa Aktar (kırpma popover menüsü)
    let export_menu_btn = gtk4::MenuButton::builder()
        .label("Dışa Aktar")
        .hexpand(true)
        .tooltip_text("Seçili aralığı kütüphaneye dışa aktar")
        .css_classes(["editor-export-btn"])
        .build();
    actions_box.append(&export_menu_btn);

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
        let export_menu_btn = export_menu_btn.clone();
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
            export_menu_btn.set_sensitive(false);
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
            let export_menu_btn = export_menu_btn.clone();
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
                            export_menu_btn.set_sensitive(true);
                            rename_btn.set_sensitive(true);

                            match kind {
                                ExportKind::LibraryTrim => {
                                    on_exported(label, path);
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
                                export_menu_btn.set_sensitive(true);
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
                                export_menu_btn.set_sensitive(true);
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
                                export_menu_btn.set_sensitive(true);
                                rename_btn.set_sensitive(true);
                            }
                            return glib::ControlFlow::Break;
                        }
                    }
                }
            });
        })
    };

    // Dışa Aktar menüsü aksiyonları (kütüphaneye kırpma)
    let trim_group = gio::SimpleActionGroup::new();
    for (action_name, mode, audio_mode, label) in [
        (
            "fast",
            TrimMode::FastCopy,
            AudioExportMode::KeepSeparateTracks,
            "Hızlı Kırp (Kayıpsız)",
        ),
        (
            "mix",
            TrimMode::AccurateReencode,
            AudioExportMode::MixToStereo,
            "Hassas Kırp (Tek Ses)",
        ),
        (
            "separate",
            TrimMode::AccurateReencode,
            AudioExportMode::KeepSeparateTracks,
            "Hassas Kırp (Ayrı Sesler)",
        ),
    ] {
        let act = gio::SimpleAction::new(action_name, None);
        let launch_export = Rc::clone(&launch_export);
        let timeline = timeline.clone();
        let clip_state = Rc::clone(&clip_state);
        let mixer_state = Rc::clone(&mixer_state);
        act.connect_activate(move |_, _| {
            let (start_secs, end_secs) = timeline.range();
            let input_path = clip_state.borrow().file_path.clone();
            let output_path = suggest_trimmed_output_path(&input_path);
            let req = TrimRequest {
                input_path,
                output_path,
                start_secs,
                end_secs,
                mode,
                audio_mode,
                audio_stream_count: audio_count,
                audio_mixes: mixer_state.borrow().clone(),
            };
            let status = format!("{label}…");
            let label = label.to_string();
            launch_export(
                status,
                Box::new(move |cancel, tx| {
                    match trim_video(&req, &cancel, |p| {
                        let _ = tx.send(ExportMsg::Progress(p));
                    }) {
                        Ok(path) => {
                            let _ = tx.send(ExportMsg::Done {
                                kind: ExportKind::LibraryTrim,
                                label,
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
        trim_group.add_action(&act);
    }
    export_menu_btn.insert_action_group("trim", Some(&trim_group));

    let export_menu = gio::Menu::new();
    export_menu.append(Some("Hızlı Kırp (Kayıpsız)"), Some("trim.fast"));
    export_menu.append(Some("Hassas Kırp (Tek Ses)"), Some("trim.mix"));
    export_menu.append(Some("Hassas Kırp (Ayrı Sesler)"), Some("trim.separate"));
    export_menu_btn.set_menu_model(Some(&export_menu));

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
                let pos = player.time_pos();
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
        let play_pause_btn = play_pause_btn.clone();
        let mute_btn = mute_btn.clone();
        let set_in_btn = set_in_btn.clone();
        let set_out_btn = set_out_btn.clone();
        let export_menu_btn = export_menu_btn.clone();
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
            if mods.intersects(
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SUPER_MASK,
            ) {
                return glib::Propagation::Proceed;
            }
            if export_menu_btn.is_active() {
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
                    if let Some(player) = player_cell.borrow().as_ref() {
                        let paused = player.toggle_pause();
                        play_pause_btn.set_icon_name(if paused {
                            "media-playback-start-symbolic"
                        } else {
                            "media-playback-pause-symbolic"
                        });
                    }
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

fn format_range_summary(start: f64, end: f64) -> String {
    let dur = (end - start).max(0.0);
    format!(
        "{} – {} · {:.1} sn",
        format_editor_time(start),
        format_editor_time(end),
        dur
    )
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
}
