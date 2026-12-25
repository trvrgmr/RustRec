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
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use rustrec_core::{AppConfig, ClipMetadata};
use rustrec_media::{
    extract_filmstrip_sprite, filmstrip_cache_dir, SpriteSheetInfo, DEFAULT_HOVER_FRAMES,
};

use crate::filter::{
    clip_display_title, clip_game_display_name, format_clip_datetime, format_duration, format_size,
};

pub const MAX_HOVER_CLIPS: usize = 12;
pub const MAX_THUMB_TEXTURES: usize = 64;
const INITIAL_LAZY_PRELOAD_COUNT: usize = 20;
/// Aynı anda en fazla tek bir hover filmstrip `ffmpeg` sürecine izin ver (PC kasılmasını önler).
static HOVER_FFMPEG_BUSY: AtomicBool = AtomicBool::new(false);

struct HoverGateGuard;
impl Drop for HoverGateGuard {
    fn drop(&mut self) {
        HOVER_FFMPEG_BUSY.store(false, Ordering::Release);
    }
}

mod sprite_paintable {
    use std::cell::{Cell, RefCell};

    use gtk4::gdk;
    use gtk4::glib;
    use gtk4::graphene;
    use gtk4::prelude::*;
    use gtk4::subclass::prelude::*;

    #[derive(Default)]
    pub struct SpriteFramePaintableImp {
        pub texture: RefCell<Option<gdk::Texture>>,
        pub frame_idx: Cell<usize>,
        pub frame_count: Cell<usize>,
        pub frame_width: Cell<i32>,
        pub frame_height: Cell<i32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SpriteFramePaintableImp {
        const NAME: &'static str = "RustRecSpriteFramePaintable";
        type Type = super::SpriteFramePaintable;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for SpriteFramePaintableImp {}

    impl PaintableImpl for SpriteFramePaintableImp {
        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            let count = self.frame_count.get();
            if count == 0 || width <= 0.0 || height <= 0.0 {
                return;
            }
            let Some(tex) = self.texture.borrow().clone() else {
                return;
            };
            let Some(snap) = snapshot.downcast_ref::<gtk4::Snapshot>() else {
                return;
            };
            let idx = self.frame_idx.get().min(count - 1);
            let bounds = graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
            snap.push_clip(&bounds);
            let total_w = width * count as f64;
            let x_offset = -(idx as f64 * width);
            let tex_rect =
                graphene::Rect::new(x_offset as f32, 0.0, total_w as f32, height as f32);
            snap.append_texture(&tex, &tex_rect);
            snap.pop();
        }

        fn intrinsic_width(&self) -> i32 {
            self.frame_width.get()
        }

        fn intrinsic_height(&self) -> i32 {
            self.frame_height.get()
        }

        fn intrinsic_aspect_ratio(&self) -> f64 {
            let w = self.frame_width.get();
            let h = self.frame_height.get();
            if w > 0 && h > 0 {
                f64::from(w) / f64::from(h)
            } else {
                0.0
            }
        }
    }
}

glib::wrapper! {
    pub struct SpriteFramePaintable(ObjectSubclass<sprite_paintable::SpriteFramePaintableImp>)
        @implements gdk::Paintable;
}

impl SpriteFramePaintable {
    fn new(sprite: &HoverSprite, initial_idx: usize) -> Self {
        let obj: Self = glib::Object::new();
        let imp = obj.imp();
        *imp.texture.borrow_mut() = Some(sprite.texture.clone());
        imp.frame_count.set(sprite.frame_count);
        imp.frame_width.set(sprite.frame_width);
        imp.frame_height.set(sprite.frame_height);
        imp.frame_idx
            .set(initial_idx.min(sprite.frame_count.saturating_sub(1)));
        obj
    }

    fn set_frame(&self, idx: usize) {
        let imp = self.imp();
        let clamped = idx.min(imp.frame_count.get().saturating_sub(1));
        if imp.frame_idx.replace(clamped) != clamped {
            self.invalidate_contents();
        }
    }
}

#[derive(Clone)]
pub struct HoverSprite {
    pub texture: gdk::Texture,
    pub frame_count: usize,
    pub frame_width: i32,
    pub frame_height: i32,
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

/// Galeri genelinde paylaşılan küçük resim & hover sprite sheet `gdk::Texture` LRU önbelleği ve
/// eşzamanlı `ffmpeg` filmstrip çıkarımını tekilleştiren (dedup) takip kümesi.
pub struct GalleryCache {
    placeholder_texture: gdk::Texture,
    thumbnails: HashMap<PathBuf, (Option<SystemTime>, gdk::Texture)>,
    thumb_order: VecDeque<PathBuf>,
    hover_sprites: HashMap<String, HoverSprite>,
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
            thumb_order: VecDeque::new(),
            hover_sprites: HashMap::new(),
            hover_order: VecDeque::new(),
            in_flight_filmstrips: HashSet::new(),
        }
    }

    pub fn placeholder_texture(&self) -> gdk::Texture {
        self.placeholder_texture.clone()
    }

    fn touch_thumb(&mut self, path: &Path) {
        if let Some(pos) = self.thumb_order.iter().position(|p| p == path) {
            self.thumb_order.remove(pos);
        }
        self.thumb_order.push_back(path.to_path_buf());
    }

    fn insert_thumbnail_entry(
        &mut self,
        path: PathBuf,
        mtime: Option<SystemTime>,
        tex: gdk::Texture,
    ) {
        self.touch_thumb(&path);
        self.thumbnails.insert(path, (mtime, tex));
        while self.thumb_order.len() > MAX_THUMB_TEXTURES {
            if let Some(evicted) = self.thumb_order.pop_front() {
                self.thumbnails.remove(&evicted);
            }
        }
    }

    pub fn get_cached_thumbnail(&mut self, path: &Path) -> Option<gdk::Texture> {
        let tex = self.thumbnails.get(path).map(|(_, t)| t.clone())?;
        self.touch_thumb(path);
        Some(tex)
    }

    pub fn get_or_load_thumbnail(&mut self, path: &Path) -> Option<gdk::Texture> {
        let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
        if let Some((cached_mtime, tex)) = self.thumbnails.get(path) {
            if *cached_mtime == mtime {
                let cloned = tex.clone();
                self.touch_thumb(path);
                return Some(cloned);
            }
        }
        let tex = gdk::Texture::from_filename(path).ok()?;
        self.insert_thumbnail_entry(path.to_path_buf(), mtime, tex.clone());
        Some(tex)
    }

    pub fn get_hover_sprite(&mut self, clip_id: &str) -> Option<HoverSprite> {
        let sprite = self.hover_sprites.get(clip_id)?.clone();
        if let Some(pos) = self.hover_order.iter().position(|id| id == clip_id) {
            self.hover_order.remove(pos);
            self.hover_order.push_back(clip_id.to_string());
        }
        Some(sprite)
    }

    pub fn peek_hover_sprite(&self, clip_id: &str) -> Option<&HoverSprite> {
        self.hover_sprites.get(clip_id)
    }

    pub fn insert_hover_sprite(&mut self, clip_id: String, sprite: HoverSprite) {
        if let Some(pos) = self.hover_order.iter().position(|id| id == &clip_id) {
            self.hover_order.remove(pos);
        }
        self.hover_sprites.insert(clip_id.clone(), sprite);
        self.hover_order.push_back(clip_id);

        while self.hover_order.len() > MAX_HOVER_CLIPS {
            if let Some(evicted) = self.hover_order.pop_front() {
                self.hover_sprites.remove(&evicted);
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
        self.hover_sprites.remove(clip_id);
        self.hover_order.retain(|id| id != clip_id);
        if let Some(p) = thumb_path {
            self.thumbnails.remove(p);
            self.thumb_order.retain(|tp| tp != p);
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
        self.thumb_order
            .retain(|path| valid_thumbs.contains(path.as_path()));
        self.hover_sprites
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
    picture: gtk4::Picture,
    placeholder_icon: gtk4::Image,
    thumb_path: Option<PathBuf>,
    thumb_loaded: Cell<bool>,
    select_btn: gtk4::ToggleButton,
    select_icon: gtk4::Image,
    fav_btn: gtk4::ToggleButton,
    selection_mode: Rc<Cell<bool>>,
    hover_active: Rc<Cell<bool>>,
    updating_ui: Rc<Cell<bool>>,
}

impl TileHandle {
    pub fn load_thumb_if_needed(&self, cache: &Rc<RefCell<GalleryCache>>) {
        if self.thumb_loaded.get() || self.hover_active.get() {
            return;
        }
        let Some(ref path) = self.thumb_path else {
            return;
        };
        if let Some(tex) = cache.borrow_mut().get_or_load_thumbnail(path) {
            self.picture.set_paintable(Some(&tex));
            self.placeholder_icon.set_visible(false);
            self.thumb_loaded.set(true);
        }
    }

    pub fn unload_thumb(&self, cache: &Rc<RefCell<GalleryCache>>) {
        if !self.thumb_loaded.get() || self.hover_active.get() {
            return;
        }
        let placeholder = cache.borrow().placeholder_texture();
        self.picture.set_paintable(Some(&placeholder));
        self.placeholder_icon.set_visible(true);
        self.thumb_loaded.set(false);
    }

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
        .and_then(|p| cache.borrow_mut().get_cached_thumbnail(p));
    let has_real_thumb = cached_thumb.is_some();
    let initial_paintable = cached_thumb.unwrap_or_else(|| cache.borrow().placeholder_texture());

    let picture = gtk4::Picture::for_paintable(&initial_paintable);
    picture.set_content_fit(gtk4::ContentFit::Cover);
    picture.set_can_shrink(true);
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    thumb_frame.set_child(Some(&picture));

    let placeholder_icon = gtk4::Image::builder()
        .icon_name("video-x-generic-symbolic")
        .pixel_size(32)
        .halign(gtk4::Align::Center)
        .valign(gtk4::Align::Center)
        .opacity(0.35)
        .can_target(false)
        .visible(!has_real_thumb)
        .build();
    thumb_frame.add_overlay(&placeholder_icon);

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

    // Hover video scrubbing (tek sprite sheet diskten 1 kez okunur, GPU'da Paintable ile dilimlenir)
    let active_sprite: Rc<RefCell<Option<SpriteFramePaintable>>> = Rc::new(RefCell::new(None));
    let last_frame_idx: Rc<Cell<Option<usize>>> = Rc::new(Cell::new(None));
    let filmstrip_root = filmstrip_cache_dir(config);
    let clip_path_for_hover = clip.file_path.clone();
    let clip_id_for_hover = clip.id.clone();
    let clip_dur_for_hover = clip.duration_secs;
    let thumb_path_for_hover = clip.thumbnail_path.clone();

    let motion = gtk4::EventControllerMotion::new();
    {
        let fav_btn_ref = fav_btn.clone();
        let select_btn_ref = select_btn.clone();
        let scrub_bar_ref = scrub_bar.clone();
        let placeholder_ref = placeholder_icon.clone();
        let hover_active = Rc::clone(&hover_active);
        let active_sprite = Rc::clone(&active_sprite);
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

            let cached = cache_ref.borrow_mut().get_hover_sprite(&clip_id_for_hover);
            if let Some(sprite) = cached {
                let ratio = scrub_bar_ref.fraction().clamp(0.0, 0.999);
                let idx = ((ratio * sprite.frame_count as f64) as usize)
                    .min(sprite.frame_count.saturating_sub(1));
                let paintable = SpriteFramePaintable::new(&sprite, idx);
                picture_ref.set_paintable(Some(&paintable));
                placeholder_ref.set_visible(false);
                *active_sprite.borrow_mut() = Some(paintable);
                last_frame_idx.set(Some(idx));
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
            let placeholder_weak = placeholder_ref.downgrade();
            let active_sprite_done = Rc::clone(&active_sprite);
            let last_idx_done = Rc::clone(&last_frame_idx);

            glib::timeout_add_local_once(Duration::from_millis(220), move || {
                if !hover_check.get() {
                    return;
                }
                if let Some(sprite) = cache_start.borrow_mut().get_hover_sprite(&clip_id_start) {
                    if let (Some(pic), Some(bar)) = (pic_weak.upgrade(), scrub_weak.upgrade()) {
                        let ratio = bar.fraction().clamp(0.0, 0.999);
                        let idx = ((ratio * sprite.frame_count as f64) as usize)
                            .min(sprite.frame_count.saturating_sub(1));
                        let paintable = SpriteFramePaintable::new(&sprite, idx);
                        pic.set_paintable(Some(&paintable));
                        if let Some(ph) = placeholder_weak.upgrade() {
                            ph.set_visible(false);
                        }
                        *active_sprite_done.borrow_mut() = Some(paintable);
                        last_idx_done.set(Some(idx));
                    }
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

                let (tx, rx) = mpsc::channel::<Option<SpriteSheetInfo>>();
                let id_bg = clip_id_start.clone();
                thread::spawn(move || {
                    let _guard = HoverGateGuard;
                    let info = extract_filmstrip_sprite(
                        &p,
                        &cache_dir,
                        &id_bg,
                        dur,
                        DEFAULT_HOVER_FRAMES,
                    )
                    .ok();
                    let _ = tx.send(info);
                });

                let cache_done = Rc::clone(&cache_start);
                let clip_id_done = clip_id_start;
                let hover_active_done = Rc::clone(&hover_check);

                glib::timeout_add_local(Duration::from_millis(80), move || match rx.try_recv() {
                    Ok(info_opt) => {
                        let sprite_opt = info_opt.and_then(|info| {
                            if info.frame_count == 0 {
                                return None;
                            }
                            let texture = gdk::Texture::from_filename(&info.path).ok()?;
                            Some(HoverSprite {
                                texture,
                                frame_count: info.frame_count,
                                frame_width: info.frame_width.max(1) as i32,
                                frame_height: info.frame_height.max(1) as i32,
                            })
                        });
                        let mut c = cache_done.borrow_mut();
                        c.finish_filmstrip(&clip_id_done);
                        if let Some(sprite) = sprite_opt {
                            if hover_active_done.get() {
                                if let (Some(pic), Some(bar)) =
                                    (pic_weak.upgrade(), scrub_weak.upgrade())
                                {
                                    let ratio = bar.fraction().clamp(0.0, 0.999);
                                    let idx = ((ratio * sprite.frame_count as f64) as usize)
                                        .min(sprite.frame_count.saturating_sub(1));
                                    let paintable = SpriteFramePaintable::new(&sprite, idx);
                                    pic.set_paintable(Some(&paintable));
                                    if let Some(ph) = placeholder_weak.upgrade() {
                                        ph.set_visible(false);
                                    }
                                    *active_sprite_done.borrow_mut() = Some(paintable);
                                    last_idx_done.set(Some(idx));
                                }
                            }
                            c.insert_hover_sprite(clip_id_done.clone(), sprite);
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
        let placeholder_ref = placeholder_icon.clone();
        let scrub_bar_ref = scrub_bar.clone();
        let active_sprite = Rc::clone(&active_sprite);
        let last_frame_idx = Rc::clone(&last_frame_idx);
        motion.connect_motion(move |_, x, _| {
            let Some(frame) = thumb_weak.upgrade() else {
                return;
            };
            let width = f64::from(frame.width()).max(1.0);
            let ratio = (x / width).clamp(0.0, 0.999);
            scrub_bar_ref.set_fraction(ratio);

            if let Some(paintable) = active_sprite.borrow().as_ref() {
                let count = paintable.imp().frame_count.get();
                if count > 0 {
                    let idx = ((ratio * count as f64) as usize).min(count - 1);
                    if last_frame_idx.get() != Some(idx) {
                        paintable.set_frame(idx);
                        last_frame_idx.set(Some(idx));
                    }
                }
                return;
            }

            let c = cache_ref.borrow();
            if let Some(sprite) = c.peek_hover_sprite(&clip_id_motion) {
                if sprite.frame_count > 0 {
                    let idx = ((ratio * sprite.frame_count as f64) as usize)
                        .min(sprite.frame_count - 1);
                    let paintable = SpriteFramePaintable::new(sprite, idx);
                    picture_ref.set_paintable(Some(&paintable));
                    placeholder_ref.set_visible(false);
                    *active_sprite.borrow_mut() = Some(paintable);
                    last_frame_idx.set(Some(idx));
                }
            }
        });
    }
    {
        let fav_btn_ref = fav_btn.clone();
        let select_btn_ref = select_btn.clone();
        let scrub_bar_ref = scrub_bar.clone();
        let placeholder_ref = placeholder_icon.clone();
        let hover_active = Rc::clone(&hover_active);
        let active_sprite = Rc::clone(&active_sprite);
        let last_frame_idx = Rc::clone(&last_frame_idx);
        let picture_ref = picture.clone();
        let cache_ref = Rc::clone(cache);
        let thumb_path_leave = thumb_path_for_hover.clone();
        let selection_mode = Rc::clone(&selection_mode);
        motion.connect_leave(move |_| {
            hover_active.set(false);
            last_frame_idx.set(None);
            *active_sprite.borrow_mut() = None;
            scrub_bar_ref.set_visible(false);
            if !fav_btn_ref.is_active() {
                set_overlay_shown(&fav_btn_ref, false);
            }
            if !selection_mode.get() && !select_btn_ref.is_active() {
                set_overlay_shown(&select_btn_ref, false);
            }
            let restored = thumb_path_leave
                .as_deref()
                .and_then(|p| cache_ref.borrow_mut().get_or_load_thumbnail(p));
            if let Some(tex) = restored {
                picture_ref.set_paintable(Some(&tex));
                placeholder_ref.set_visible(false);
            } else {
                let ph = cache_ref.borrow().placeholder_texture();
                picture_ref.set_paintable(Some(&ph));
                placeholder_ref.set_visible(true);
            }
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
        picture,
        placeholder_icon,
        thumb_path: clip.thumbnail_path.clone(),
        thumb_loaded: Cell::new(has_real_thumb),
        select_btn,
        select_icon,
        fav_btn,
        selection_mode,
        hover_active,
        updating_ui,
    }
}

/// Görünür kaydırma bölgesine yakın kartların küçük resimlerini tembel (lazy) yükler ve
/// çok uzaktaki kartların dokularını serbest bırakarak bellek kullanımını sınırlar.
pub fn update_visible_thumbnails(
    handles: &[TileHandle],
    sections_box: &gtk4::Box,
    scroll: &gtk4::ScrolledWindow,
    cache: &Rc<RefCell<GalleryCache>>,
) {
    let vadj = scroll.vadjustment();
    let cur = vadj.value();
    let page = vadj.page_size();
    let layout_ready = page > 1.0;
    let preload_margin = page.max(600.0);
    let load_top = cur - preload_margin;
    let load_bottom = cur + page + preload_margin;
    let unload_margin = preload_margin * 2.0;
    let unload_top = cur - unload_margin;
    let unload_bottom = cur + page + unload_margin;
    let allow_unload = handles.len() > MAX_THUMB_TEXTURES;

    for (idx, handle) in handles.iter().enumerate() {
        let in_load_zone = if !layout_ready {
            idx < INITIAL_LAZY_PRELOAD_COUNT
        } else if let Some(bounds) = handle.root.compute_bounds(sections_box) {
            let top = f64::from(bounds.y());
            let bottom = f64::from(bounds.y() + bounds.height());
            if bottom <= top {
                idx < INITIAL_LAZY_PRELOAD_COUNT
            } else {
                bottom >= load_top && top <= load_bottom
            }
        } else {
            idx < INITIAL_LAZY_PRELOAD_COUNT
        };

        if in_load_zone {
            handle.load_thumb_if_needed(cache);
        } else if allow_unload && layout_ready {
            if let Some(bounds) = handle.root.compute_bounds(sections_box) {
                let top = f64::from(bounds.y());
                let bottom = f64::from(bounds.y() + bounds.height());
                if bottom < unload_top || top > unload_bottom {
                    handle.unload_thumb(cache);
                }
            }
        }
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
        let sprite = HoverSprite {
            texture: placeholder,
            frame_count: 10,
            frame_width: 240,
            frame_height: 134,
        };

        for i in 0..MAX_HOVER_CLIPS {
            cache.insert_hover_sprite(format!("clip-{i}"), sprite.clone());
        }
        // clip-0'ı erişerek LRU kuyruğunun sonuna taşı
        assert!(cache.get_hover_sprite("clip-0").is_some());

        // Yeni kayıt eklendiğinde en eski kullanılmayan (clip-1) düşmeli, clip-0 kalmalı
        cache.insert_hover_sprite("clip-new".to_string(), sprite);
        assert!(cache.hover_sprites.len() <= MAX_HOVER_CLIPS);
        assert!(cache.hover_sprites.contains_key("clip-0"));
        assert!(!cache.hover_sprites.contains_key("clip-1"));
        assert!(cache.hover_sprites.contains_key("clip-new"));

        cache.evict_clip("clip-new", None);
        assert!(!cache.hover_sprites.contains_key("clip-new"));
    }

    #[test]
    fn gallery_cache_thumbnail_lru_eviction() {
        let mut cache = GalleryCache::new();
        let placeholder = cache.placeholder_texture();

        for i in 0..MAX_THUMB_TEXTURES {
            cache.insert_thumbnail_entry(
                PathBuf::from(format!("/tmp/thumb-{i}.jpg")),
                None,
                placeholder.clone(),
            );
        }
        // thumb-0'a erişerek LRU kuyruğunun sonuna taşı
        assert!(cache
            .get_cached_thumbnail(Path::new("/tmp/thumb-0.jpg"))
            .is_some());

        // Sınır aşıldığında thumb-1 düşmeli, thumb-0 ve yeni eklenen kalmalı
        cache.insert_thumbnail_entry(PathBuf::from("/tmp/thumb-new.jpg"), None, placeholder);
        assert!(cache.thumbnails.len() <= MAX_THUMB_TEXTURES);
        assert!(cache
            .thumbnails
            .contains_key(Path::new("/tmp/thumb-0.jpg")));
        assert!(!cache
            .thumbnails
            .contains_key(Path::new("/tmp/thumb-1.jpg")));
        assert!(cache
            .thumbnails
            .contains_key(Path::new("/tmp/thumb-new.jpg")));
    }
}
