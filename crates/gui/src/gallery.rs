use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime};

use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use rustrec_core::{AppConfig, ClipMetadata};
use rustrec_media::{extract_filmstrip_frames, filmstrip_cache_dir, DEFAULT_HOVER_FRAMES};

use crate::filter::{
    clip_display_title, clip_game_display_name, format_clip_datetime, format_duration, format_size,
};

const MAX_CACHED_HOVER_CLIPS: usize = 48;
/// Aynı anda en fazla tek bir hover filmstrip `ffmpeg` sürecine izin ver (PC kasılmasını önler).
static HOVER_FFMPEG_BUSY: AtomicBool = AtomicBool::new(false);

struct HoverGateGuard;
impl Drop for HoverGateGuard {
    fn drop(&mut self) {
        HOVER_FFMPEG_BUSY.store(false, Ordering::Release);
    }
}

#[derive(Clone)]
pub struct TileCallbacks {
    pub on_edit: Rc<dyn Fn(ClipMetadata)>,
    pub on_play_external: Rc<dyn Fn(ClipMetadata)>,
    pub on_reveal: Rc<dyn Fn(ClipMetadata)>,
    pub on_delete: Rc<dyn Fn(ClipMetadata)>,
    pub on_toggle_favorite: Rc<dyn Fn(ClipMetadata, bool)>,
    pub on_toggle_select: Rc<dyn Fn(String, bool)>,
}

pub struct TileState {
    pub selected: bool,
    pub selection_mode: bool,
    pub focused: bool,
}

/// Galeri genelinde paylaşılan küçük resim & hover filmstrip `gdk::Texture` önbelleği ve
/// eşzamanlı `ffmpeg` filmstrip çıkarımını tekilleştiren (dedup) takip kümesi.
pub struct GalleryCache {
    placeholder_texture: gdk::Texture,
    thumbnails: HashMap<PathBuf, (Option<SystemTime>, gdk::Texture)>,
    hover_frames: HashMap<String, Vec<gdk::Texture>>,
    hover_order: VecDeque<String>,
    in_flight_filmstrips: HashSet<String>,
}

impl GalleryCache {
    pub fn new() -> Self {
        let bytes = glib::Bytes::from_owned(vec![0u8; 16 * 9 * 4]);
        let mem = gdk::MemoryTexture::new(16, 9, gdk::MemoryFormat::R8g8b8a8, &bytes, 16 * 4);
        Self {
            placeholder_texture: mem.upcast(),
            thumbnails: HashMap::new(),
            hover_frames: HashMap::new(),
            hover_order: VecDeque::new(),
            in_flight_filmstrips: HashSet::new(),
        }
    }

    pub fn placeholder_texture(&self) -> gdk::Texture {
        self.placeholder_texture.clone()
    }

    pub fn get_or_load_thumbnail(&mut self, path: &Path) -> Option<gdk::Texture> {
        let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
        if let Some((cached_mtime, tex)) = self.thumbnails.get(path) {
            if *cached_mtime == mtime {
                return Some(tex.clone());
            }
        }
        let tex = gdk::Texture::from_filename(path).ok()?;
        self.thumbnails
            .insert(path.to_path_buf(), (mtime, tex.clone()));
        Some(tex)
    }

    pub fn get_hover_frames(&mut self, clip_id: &str) -> Option<Vec<gdk::Texture>> {
        let frames = self.hover_frames.get(clip_id)?.clone();
        if let Some(pos) = self.hover_order.iter().position(|id| id == clip_id) {
            self.hover_order.remove(pos);
            self.hover_order.push_back(clip_id.to_string());
        }
        Some(frames)
    }

    pub fn insert_hover_frames(&mut self, clip_id: String, frames: Vec<gdk::Texture>) {
        if let Some(pos) = self.hover_order.iter().position(|id| id == &clip_id) {
            self.hover_order.remove(pos);
        }
        self.hover_frames.insert(clip_id.clone(), frames);
        self.hover_order.push_back(clip_id);

        while self.hover_order.len() > MAX_CACHED_HOVER_CLIPS {
            if let Some(evicted) = self.hover_order.pop_front() {
                self.hover_frames.remove(&evicted);
            }
        }
    }

    pub fn try_start_filmstrip(&mut self, clip_id: &str) -> bool {
        self.in_flight_filmstrips.insert(clip_id.to_string())
    }

    pub fn finish_filmstrip(&mut self, clip_id: &str) {
        self.in_flight_filmstrips.remove(clip_id);
    }

    pub fn evict_clip(&mut self, clip_id: &str, thumb_path: Option<&Path>) {
        self.hover_frames.remove(clip_id);
        self.hover_order.retain(|id| id != clip_id);
        if let Some(p) = thumb_path {
            self.thumbnails.remove(p);
        }
    }

    pub fn retain_clips(&mut self, clips: &[ClipMetadata]) {
        let valid_ids: HashSet<&str> = clips.iter().map(|c| c.id.as_str()).collect();
        let valid_thumbs: HashSet<&Path> = clips
            .iter()
            .filter_map(|c| c.thumbnail_path.as_deref())
            .collect();

        self.thumbnails
            .retain(|path, _| valid_thumbs.contains(path.as_path()));
        self.hover_frames
            .retain(|id, _| valid_ids.contains(id.as_str()));
        self.hover_order.retain(|id| valid_ids.contains(id.as_str()));
    }
}

fn set_overlay_shown(widget: &impl IsA<gtk4::Widget>, shown: bool) {
    if shown {
        widget.remove_css_class("overlay-hidden");
    } else {
        widget.add_css_class("overlay-hidden");
    }
    widget.set_can_target(shown);
}

/// Mevcut galeri kartlarını yeniden oluşturmadan (FlowBox yıkımı olmadan) yerinde güncellemek için tutamak.
pub struct TileHandle {
    pub clip_id: String,
    pub root: gtk4::Box,
    select_btn: gtk4::ToggleButton,
    select_icon: gtk4::Image,
    fav_btn: gtk4::ToggleButton,
    selection_mode: Rc<Cell<bool>>,
    hover_active: Rc<Cell<bool>>,
    updating_ui: Rc<Cell<bool>>,
}

impl TileHandle {
    pub fn set_focused(&self, focused: bool) {
        if focused {
            self.root.add_css_class("focused-card");
        } else {
            self.root.remove_css_class("focused-card");
        }
    }

    pub fn set_selected(&self, selected: bool) {
        if selected {
            self.root.add_css_class("selected");
            self.select_btn.add_css_class("selected");
            self.select_icon.set_opacity(1.0);
        } else {
            self.root.remove_css_class("selected");
            self.select_btn.remove_css_class("selected");
            self.select_icon.set_opacity(0.0);
        }
        self.updating_ui.set(true);
        if self.select_btn.is_active() != selected {
            self.select_btn.set_active(selected);
        }
        self.updating_ui.set(false);
        set_overlay_shown(
            &self.select_btn,
            selected || self.selection_mode.get() || self.hover_active.get(),
        );
    }

    pub fn set_selection_mode(&self, active: bool) {
        self.selection_mode.set(active);
        set_overlay_shown(
            &self.select_btn,
            active || self.select_btn.is_active() || self.hover_active.get(),
        );
    }

    pub fn set_favorite(&self, favorite: bool) {
        self.updating_ui.set(true);
        if self.fav_btn.is_active() != favorite {
            self.fav_btn.set_active(favorite);
        }
        self.updating_ui.set(false);
        self.fav_btn.set_icon_name(if favorite {
            "starred-symbolic"
        } else {
            "non-starred-symbolic"
        });
        if favorite {
            self.fav_btn.add_css_class("starred");
            set_overlay_shown(&self.fav_btn, true);
        } else {
            self.fav_btn.remove_css_class("starred");
            set_overlay_shown(&self.fav_btn, self.hover_active.get());
        }
    }
}

pub fn build_clip_tile(
    clip: &ClipMetadata,
    config: &AppConfig,
    tile_state: TileState,
    cb: &TileCallbacks,
    cache: &Rc<RefCell<GalleryCache>>,
) -> TileHandle {
    let mut classes = vec!["clip-tile"];
    if tile_state.selected {
        classes.push("selected");
    }
    if tile_state.focused {
        classes.push("focused-card");
    }
    let tile = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(8)
        .hexpand(true)
        .css_classes(classes)
        .build();

    let aspect = gtk4::AspectFrame::builder()
        .xalign(0.5)
        .yalign(0.5)
        .ratio(16.0 / 9.0)
        .obey_child(false)
        .hexpand(true)
        .build();

    let thumb_frame = gtk4::Overlay::builder()
        .hexpand(true)
        .vexpand(true)
        .overflow(gtk4::Overflow::Hidden)
        .css_classes(["clip-thumb-frame"])
        .build();
    thumb_frame.set_cursor_from_name(Some("pointer"));

    let cached_thumb = clip
        .thumbnail_path
        .as_deref()
        .and_then(|p| cache.borrow_mut().get_or_load_thumbnail(p));
    let has_real_thumb = cached_thumb.is_some();
    let orig_paintable = cached_thumb.unwrap_or_else(|| cache.borrow().placeholder_texture());

    let picture = gtk4::Picture::for_paintable(&orig_paintable);
    picture.set_content_fit(gtk4::ContentFit::Cover);
    picture.set_can_shrink(true);
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    thumb_frame.set_child(Some(&picture));

    if !has_real_thumb {
        let placeholder_icon = gtk4::Image::builder()
            .icon_name("video-x-generic-symbolic")
            .pixel_size(32)
            .halign(gtk4::Align::Center)
            .valign(gtk4::Align::Center)
            .opacity(0.35)
            .can_target(false)
            .build();
        thumb_frame.add_overlay(&placeholder_icon);
    }

    // Hover scrubbing ilerleme çubuğu (yalnızca fare üzerindeyken görünür)
    let scrub_bar = gtk4::ProgressBar::builder()
        .valign(gtk4::Align::End)
        .hexpand(true)
        .can_target(false)
        .visible(false)
        .css_classes(["hover-scrub-bar"])
        .build();
    thumb_frame.add_overlay(&scrub_bar);

    let duration_label = gtk4::Label::builder()
        .label(format_duration(clip.duration_secs))
        .halign(gtk4::Align::End)
        .valign(gtk4::Align::End)
        .can_target(false)
        .css_classes(["duration-pill"])
        .build();
    thumb_frame.add_overlay(&duration_label);

    let selection_mode = Rc::new(Cell::new(tile_state.selection_mode));
    let hover_active = Rc::new(Cell::new(false));
    let updating_ui = Rc::new(Cell::new(false));

    // Sol üst çoklu seçim butonu (opacity ile gizlenir — GtkOverlay yeniden düzenleme titremesini önler)
    let select_icon = gtk4::Image::builder()
        .icon_name("object-select-symbolic")
        .pixel_size(14)
        .opacity(if tile_state.selected { 1.0 } else { 0.0 })
        .build();
    let select_btn = gtk4::ToggleButton::builder()
        .active(tile_state.selected)
        .child(&select_icon)
        .halign(gtk4::Align::Start)
        .valign(gtk4::Align::Start)
        .tooltip_text("Toplu seçim")
        .css_classes(if tile_state.selected {
            vec!["tile-select-btn", "selected"]
        } else {
            vec!["tile-select-btn"]
        })
        .build();
    select_btn.set_cursor_from_name(Some("pointer"));
    set_overlay_shown(
        &select_btn,
        tile_state.selection_mode || tile_state.selected,
    );
    {
        let on_toggle_select = Rc::clone(&cb.on_toggle_select);
        let clip_id = clip.id.clone();
        let updating_ui = Rc::clone(&updating_ui);
        let select_icon_ref = select_icon.clone();
        let tile_ref = tile.clone();
        let hover_active = Rc::clone(&hover_active);
        let selection_mode = Rc::clone(&selection_mode);
        select_btn.connect_toggled(move |btn| {
            if updating_ui.get() {
                return;
            }
            let active = btn.is_active();
            if active {
                btn.add_css_class("selected");
                tile_ref.add_css_class("selected");
                select_icon_ref.set_opacity(1.0);
                set_overlay_shown(btn, true);
            } else {
                btn.remove_css_class("selected");
                tile_ref.remove_css_class("selected");
                select_icon_ref.set_opacity(0.0);
                set_overlay_shown(btn, selection_mode.get() || hover_active.get());
            }
            on_toggle_select(clip_id.clone(), active);
        });
    }
    thumb_frame.add_overlay(&select_btn);

    // Sağ üst favori yıldız butonu
    let fav_btn = gtk4::ToggleButton::builder()
        .icon_name(if clip.favorite {
            "starred-symbolic"
        } else {
            "non-starred-symbolic"
        })
        .active(clip.favorite)
        .halign(gtk4::Align::End)
        .valign(gtk4::Align::Start)
        .tooltip_text("Favorilere ekle / çıkar")
        .css_classes(if clip.favorite {
            vec!["tile-fav-btn", "starred"]
        } else {
            vec!["tile-fav-btn"]
        })
        .build();
    fav_btn.set_cursor_from_name(Some("pointer"));
    set_overlay_shown(&fav_btn, clip.favorite);
    {
        let on_toggle_favorite = Rc::clone(&cb.on_toggle_favorite);
        let clip_clone = clip.clone();
        let updating_ui = Rc::clone(&updating_ui);
        let hover_active = Rc::clone(&hover_active);
        fav_btn.connect_toggled(move |btn| {
            if updating_ui.get() {
                return;
            }
            let active = btn.is_active();
            btn.set_icon_name(if active {
                "starred-symbolic"
            } else {
                "non-starred-symbolic"
            });
            if active {
                btn.add_css_class("starred");
                set_overlay_shown(btn, true);
            } else {
                btn.remove_css_class("starred");
                set_overlay_shown(btn, hover_active.get());
            }
            on_toggle_favorite(clip_clone.clone(), active);
        });
    }
    thumb_frame.add_overlay(&fav_btn);

    // Hover video scrubbing (filmstrip kareleri paylaşımlı önbellekte tutulur,
    // eşzamanlı ffmpeg çıkarımları clip_id bazında tekilleştirilir)
    let last_frame_idx: Rc<Cell<Option<usize>>> = Rc::new(Cell::new(None));
    let filmstrip_root = filmstrip_cache_dir(config);
    let clip_path_for_hover = clip.file_path.clone();
    let clip_id_for_hover = clip.id.clone();
    let clip_dur_for_hover = clip.duration_secs;

    let motion = gtk4::EventControllerMotion::new();
    {
        let fav_btn_ref = fav_btn.clone();
        let select_btn_ref = select_btn.clone();
        let scrub_bar_ref = scrub_bar.clone();
        let hover_active = Rc::clone(&hover_active);
        let last_frame_idx = Rc::clone(&last_frame_idx);
        let cache_ref = Rc::clone(cache);
        let filmstrip_root = filmstrip_root.clone();
        let clip_path_for_hover = clip_path_for_hover.clone();
        let clip_id_for_hover = clip_id_for_hover.clone();
        let picture_ref = picture.clone();

        motion.connect_enter(move |_, _, _| {
            hover_active.set(true);
            set_overlay_shown(&fav_btn_ref, true);
            set_overlay_shown(&select_btn_ref, true);
            scrub_bar_ref.set_visible(true);

            let has_cached = cache_ref
                .borrow_mut()
                .get_hover_frames(&clip_id_for_hover)
                .is_some();
            if has_cached {
                return;
            }

            // Kısa debounce: fare hızla kartlar üzerinden geçerken veya tıklayıp düzenleyici
            // açarken gereksiz `ffmpeg` süreci başlatma.
            let hover_check = Rc::clone(&hover_active);
            let cache_start = Rc::clone(&cache_ref);
            let clip_id_start = clip_id_for_hover.clone();
            let p = clip_path_for_hover.clone();
            let cache_dir = filmstrip_root.clone();
            let dur = clip_dur_for_hover;
            let pic_weak = picture_ref.downgrade();
            let scrub_weak = scrub_bar_ref.downgrade();
            let last_idx_done = Rc::clone(&last_frame_idx);

            glib::timeout_add_local_once(Duration::from_millis(220), move || {
                if !hover_check.get() {
                    return;
                }
                if cache_start
                    .borrow_mut()
                    .get_hover_frames(&clip_id_start)
                    .is_some()
                {
                    return;
                }
                if HOVER_FFMPEG_BUSY
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    return;
                }
                if !cache_start.borrow_mut().try_start_filmstrip(&clip_id_start) {
                    HOVER_FFMPEG_BUSY.store(false, Ordering::Release);
                    return;
                }

                let (tx, rx) = mpsc::channel::<Vec<PathBuf>>();
                let id_bg = clip_id_start.clone();
                thread::spawn(move || {
                    let _guard = HoverGateGuard;
                    let frames =
                        extract_filmstrip_frames(&p, &cache_dir, &id_bg, dur, DEFAULT_HOVER_FRAMES)
                            .unwrap_or_default();
                    let _ = tx.send(frames);
                });

                let cache_done = Rc::clone(&cache_start);
                let clip_id_done = clip_id_start;
                let hover_active_done = Rc::clone(&hover_check);

                glib::timeout_add_local(Duration::from_millis(80), move || match rx.try_recv() {
                    Ok(paths) => {
                        let loaded: Vec<gdk::Texture> = paths
                            .iter()
                            .filter_map(|fp| gdk::Texture::from_filename(fp).ok())
                            .collect();
                        let mut c = cache_done.borrow_mut();
                        c.finish_filmstrip(&clip_id_done);
                        if !loaded.is_empty() {
                            if hover_active_done.get() {
                                if let (Some(pic), Some(bar)) =
                                    (pic_weak.upgrade(), scrub_weak.upgrade())
                                {
                                    let ratio = bar.fraction().clamp(0.0, 0.999);
                                    let idx = ((ratio * loaded.len() as f64) as usize)
                                        .min(loaded.len() - 1);
                                    pic.set_paintable(Some(&loaded[idx]));
                                    last_idx_done.set(Some(idx));
                                }
                            }
                            c.insert_hover_frames(clip_id_done.clone(), loaded);
                        }
                        glib::ControlFlow::Break
                    }
                    Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        cache_done.borrow_mut().finish_filmstrip(&clip_id_done);
                        glib::ControlFlow::Break
                    }
                });
            });
        });
    }
    {
        let thumb_weak = thumb_frame.downgrade();
        let cache_ref = Rc::clone(cache);
        let clip_id_motion = clip_id_for_hover.clone();
        let picture_ref = picture.clone();
        let scrub_bar_ref = scrub_bar.clone();
        let last_frame_idx = Rc::clone(&last_frame_idx);
        motion.connect_motion(move |_, x, _| {
            let Some(frame) = thumb_weak.upgrade() else {
                return;
            };
            let width = f64::from(frame.width()).max(1.0);
            let ratio = (x / width).clamp(0.0, 0.999);
            scrub_bar_ref.set_fraction(ratio);

            let c = cache_ref.borrow();
            if let Some(frames) = c.hover_frames.get(&clip_id_motion) {
                if !frames.is_empty() {
                    let idx = ((ratio * frames.len() as f64) as usize).min(frames.len() - 1);
                    if last_frame_idx.get() != Some(idx) {
                        picture_ref.set_paintable(Some(&frames[idx]));
                        last_frame_idx.set(Some(idx));
                    }
                }
            }
        });
    }
    {
        let fav_btn_ref = fav_btn.clone();
        let select_btn_ref = select_btn.clone();
        let scrub_bar_ref = scrub_bar.clone();
        let hover_active = Rc::clone(&hover_active);
        let last_frame_idx = Rc::clone(&last_frame_idx);
        let picture_ref = picture.clone();
        let orig_paintable = orig_paintable.clone();
        let selection_mode = Rc::clone(&selection_mode);
        motion.connect_leave(move |_| {
            hover_active.set(false);
            last_frame_idx.set(None);
            scrub_bar_ref.set_visible(false);
            if !fav_btn_ref.is_active() {
                set_overlay_shown(&fav_btn_ref, false);
            }
            if !selection_mode.get() && !select_btn_ref.is_active() {
                set_overlay_shown(&select_btn_ref, false);
            }
            picture_ref.set_paintable(Some(&orig_paintable));
        });
    }
    thumb_frame.add_controller(motion);

    // Tıklama: doğrudan `picture` üzerinde `connect_released` — kardeş overlay butonlarına
    // (favori/seçim) yapılan tıklamalar asla klibi açmaz veya çift tetiklenmez.
    {
        let click = gtk4::GestureClick::builder().button(1).build();
        let clip_for_click = clip.clone();
        let on_edit_click = Rc::clone(&cb.on_edit);
        let select_btn_ref = select_btn.clone();
        let selection_mode = Rc::clone(&selection_mode);
        let pic_weak = picture.downgrade();
        click.connect_released(move |gesture, n_press, x, y| {
            let Some(pic) = pic_weak.upgrade() else {
                return;
            };
            if n_press != 1
                || x < 0.0
                || y < 0.0
                || x > f64::from(pic.width())
                || y > f64::from(pic.height())
            {
                return;
            }
            let ctrl = gesture
                .current_event_state()
                .contains(gdk::ModifierType::CONTROL_MASK);
            if ctrl || selection_mode.get() {
                select_btn_ref.set_active(!select_btn_ref.is_active());
            } else {
                on_edit_click(clip_for_click.clone());
            }
        });
        picture.add_controller(click);
    }

    aspect.set_child(Some(&thumb_frame));
    tile.append(&aspect);

    // Alt metin bloğu
    let footer = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(4)
        .hexpand(true)
        .build();

    let meta_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(2)
        .hexpand(true)
        .build();
    meta_box.set_cursor_from_name(Some("pointer"));
    {
        let click = gtk4::GestureClick::builder().button(1).build();
        let clip_for_click = clip.clone();
        let on_edit_click = Rc::clone(&cb.on_edit);
        let select_btn_ref = select_btn.clone();
        let selection_mode = Rc::clone(&selection_mode);
        let meta_weak = meta_box.downgrade();
        click.connect_released(move |gesture, n_press, x, y| {
            let Some(mb) = meta_weak.upgrade() else {
                return;
            };
            if n_press != 1
                || x < 0.0
                || y < 0.0
                || x > f64::from(mb.width())
                || y > f64::from(mb.height())
            {
                return;
            }
            let ctrl = gesture
                .current_event_state()
                .contains(gdk::ModifierType::CONTROL_MASK);
            if ctrl || selection_mode.get() {
                select_btn_ref.set_active(!select_btn_ref.is_active());
            } else {
                on_edit_click(clip_for_click.clone());
            }
        });
        meta_box.add_controller(click);
    }

    let title_text = clip_display_title(clip);
    let title_label = gtk4::Label::builder()
        .label(&title_text)
        .tooltip_text(&title_text)
        .halign(gtk4::Align::Start)
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .css_classes(["clip-card-title"])
        .build();

    let game_and_size = format!(
        "{} · {}",
        clip_game_display_name(clip),
        format_size(clip.file_size_bytes)
    );
    let subtitle_label = gtk4::Label::builder()
        .label(&game_and_size)
        .halign(gtk4::Align::Start)
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .css_classes(["dim-label", "caption", "tabular-nums"])
        .build();

    let datetime_text = format_clip_datetime(clip.created_at);
    let time_label = gtk4::Label::builder()
        .label(&datetime_text)
        .halign(gtk4::Align::Start)
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .css_classes(["dim-label", "caption", "tabular-nums", "clip-card-time"])
        .build();

    meta_box.append(&title_label);
    meta_box.append(&subtitle_label);
    meta_box.append(&time_label);
    footer.append(&meta_box);

    let action_group = gio::SimpleActionGroup::new();

    let edit_action = gio::SimpleAction::new("edit", None);
    let clip_edit = clip.clone();
    let on_edit = Rc::clone(&cb.on_edit);
    edit_action.connect_activate(move |_, _| on_edit(clip_edit.clone()));
    action_group.add_action(&edit_action);

    let play_action = gio::SimpleAction::new("play", None);
    let clip_play = clip.clone();
    let on_play_ext = Rc::clone(&cb.on_play_external);
    play_action.connect_activate(move |_, _| on_play_ext(clip_play.clone()));
    action_group.add_action(&play_action);

    let reveal_action = gio::SimpleAction::new("reveal", None);
    let clip_reveal = clip.clone();
    let on_reveal = Rc::clone(&cb.on_reveal);
    reveal_action.connect_activate(move |_, _| on_reveal(clip_reveal.clone()));
    action_group.add_action(&reveal_action);

    let delete_action = gio::SimpleAction::new("delete", None);
    let clip_delete = clip.clone();
    let on_delete = Rc::clone(&cb.on_delete);
    delete_action.connect_activate(move |_, _| on_delete(clip_delete.clone()));
    action_group.add_action(&delete_action);

    tile.insert_action_group("clip", Some(&action_group));

    let menu = gio::Menu::new();
    menu.append(Some("Düzenle / Oynat"), Some("clip.edit"));
    menu.append(Some("Harici mpv ile Aç"), Some("clip.play"));
    menu.append(Some("Klasörde Göster"), Some("clip.reveal"));
    menu.append(Some("Sil"), Some("clip.delete"));

    let menu_btn = gtk4::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .menu_model(&menu)
        .valign(gtk4::Align::Start)
        .css_classes(["flat"])
        .tooltip_text("Klip seçenekleri")
        .build();

    footer.append(&menu_btn);
    tile.append(&footer);

    TileHandle {
        clip_id: clip.id.clone(),
        root: tile,
        select_btn,
        select_icon,
        fav_btn,
        selection_mode,
        hover_active,
        updating_ui,
    }
}

pub fn open_with_mpv(path: &Path) {
    let mpv_res = Command::new("mpv")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    if mpv_res.is_err() {
        let _ = Command::new("xdg-open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

pub fn reveal_in_file_manager(path: &Path) {
    let target = path.parent().unwrap_or(path);
    let _ = Command::new("xdg-open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gallery_cache_deduplicates_in_flight_filmstrips() {
        let mut cache = GalleryCache::new();
        assert!(cache.try_start_filmstrip("clip-1"));
        assert!(!cache.try_start_filmstrip("clip-1"));
        assert!(cache.try_start_filmstrip("clip-2"));

        cache.finish_filmstrip("clip-1");
        assert!(cache.try_start_filmstrip("clip-1"));
    }

    #[test]
    fn gallery_cache_hover_lru_eviction_and_manual_evict() {
        let mut cache = GalleryCache::new();
        let placeholder = cache.placeholder_texture();

        for i in 0..MAX_CACHED_HOVER_CLIPS {
            cache.insert_hover_frames(format!("clip-{i}"), vec![placeholder.clone()]);
        }
        // clip-0'ı erişerek LRU kuyruğunun sonuna taşı
        assert!(cache.get_hover_frames("clip-0").is_some());

        // Yeni kayıt eklendiğinde en eski kullanılmayan (clip-1) düşmeli, clip-0 kalmalı
        cache.insert_hover_frames("clip-new".to_string(), vec![placeholder]);
        assert!(cache.hover_frames.len() <= MAX_CACHED_HOVER_CLIPS);
        assert!(cache.hover_frames.contains_key("clip-0"));
        assert!(!cache.hover_frames.contains_key("clip-1"));
        assert!(cache.hover_frames.contains_key("clip-new"));

        cache.evict_clip("clip-new", None);
        assert!(!cache.hover_frames.contains_key("clip-new"));
    }
}
