use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use rustrec_core::{default_socket_path, AppConfig, ClipMetadata, RecorderState};
use rustrec_media::update_clip_metadata;

fn format_elapsed_mmss(started_at: Option<DateTime<Utc>>) -> String {
    let secs = started_at
        .map(|s| Utc::now().signed_duration_since(s).num_seconds().max(0))
        .unwrap_or(0);
    let mins = secs / 60;
    let rem = secs % 60;
    format!("{mins:02}:{rem:02}")
}

use crate::editor::build_editor_view;
use crate::filter::{
    clip_display_title, compute_clips_dir_fingerprint, delete_clip_files, filter_and_sort_clips,
    format_size, group_clips_by_date, group_game_counts, total_library_size_bytes, FilterState,
    SortOrder,
};
use crate::gallery::{
    build_clip_tile, open_with_mpv, reveal_in_file_manager, update_visible_thumbnails,
    GalleryCache, TileCallbacks, TileHandle, TileState,
};
use crate::hud::HudController;
use crate::ipc_client::{self, DaemonStatusSnapshot};
use crate::preferences::show_preferences_dialog;

enum UiMsg {
    LibraryLoaded(Vec<ClipMetadata>),
    StatusUpdated(DaemonStatusSnapshot),
    LibraryChanged { new_clip_added: bool },
    ClipSaved(Box<ClipMetadata>),
    Toast(String),
    ActionError(String),
}

thread_local! {
    static UI_DRAIN_CB: RefCell<Option<Rc<dyn Fn()>>> = RefCell::new(None);
}

/// Olay güdümlü (0 boşta uyandırma) UI mesaj kanalı: herhangi bir arka plan iş parçacığından
/// mesaj gönderildiğinde GTK ana döngüsünü `MainContext::invoke` ile anında uyandırır.
#[derive(Clone)]
struct UiBus {
    tx: mpsc::Sender<UiMsg>,
    scheduled: Arc<AtomicBool>,
}

impl UiBus {
    fn new() -> (Self, mpsc::Receiver<UiMsg>) {
        let (tx, rx) = mpsc::channel::<UiMsg>();
        (
            Self {
                tx,
                scheduled: Arc::new(AtomicBool::new(false)),
            },
            rx,
        )
    }

    fn send(&self, msg: UiMsg) {
        if self.tx.send(msg).is_ok() && !self.scheduled.swap(true, Ordering::AcqRel) {
            glib::idle_add_once(|| {
                let cb = UI_DRAIN_CB.with(|cell| cell.borrow().clone());
                if let Some(drain) = cb {
                    drain();
                }
            });
        }
    }
}

/// Tek bir kalıcı arka plan yoklama iş parçacığı için ortak kontrol durumu.
/// Her 2 saniyede yeni iş parçacığı açmak ve GTK ana iş parçacığında disk taraması yapmak yerine
/// durum + dizin parmak izi kontrollerini arka planda hafifçe yürütür.
struct PollerControl {
    state: Mutex<PollerShared>,
    cond: Condvar,
}

struct PollerShared {
    stopped: bool,
    clips_dir: PathBuf,
    poke_status: bool,
    suppress_next_hud: bool,
}

#[derive(Clone)]
struct PollerHandle {
    ctrl: Arc<PollerControl>,
}

impl PollerHandle {
    fn spawn(socket_path: PathBuf, initial_clips_dir: PathBuf, bus: UiBus) -> Self {
        let ctrl = Arc::new(PollerControl {
            state: Mutex::new(PollerShared {
                stopped: false,
                clips_dir: initial_clips_dir.clone(),
                poke_status: true,
                suppress_next_hud: false,
            }),
            cond: Condvar::new(),
        });

        let bg_ctrl = Arc::clone(&ctrl);
        thread::spawn(move || {
            let mut last_status: Option<DaemonStatusSnapshot> = None;
            let mut last_fp = compute_clips_dir_fingerprint(&initial_clips_dir);

            loop {
                let (stopped, clips_dir, force_status, suppress_hud) = {
                    let mut guard = match bg_ctrl.state.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if guard.stopped {
                        break;
                    }
                    let force = guard.poke_status;
                    guard.poke_status = false;
                    let suppress = guard.suppress_next_hud;
                    guard.suppress_next_hud = false;
                    (guard.stopped, guard.clips_dir.clone(), force, suppress)
                };
                if stopped {
                    break;
                }

                let snapshot = ipc_client::fetch_status(&socket_path);
                if force_status || last_status.as_ref() != Some(&snapshot) {
                    last_status = Some(snapshot.clone());
                    bus.send(UiMsg::StatusUpdated(snapshot));
                }

                let fp = compute_clips_dir_fingerprint(&clips_dir);
                if fp != last_fp {
                    let same_dir = fp.clips_dir == last_fp.clips_dir;
                    let new_clip_added = same_dir && fp.count > last_fp.count && !suppress_hud;
                    last_fp = fp;
                    bus.send(UiMsg::LibraryChanged { new_clip_added });
                }

                let guard = match bg_ctrl.state.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if guard.stopped {
                    break;
                }
                if guard.poke_status {
                    continue;
                }
                let _ = bg_ctrl.cond.wait_timeout(guard, Duration::from_secs(2));
            }
        });

        Self { ctrl }
    }

    fn poke_status(&self) {
        if let Ok(mut guard) = self.ctrl.state.lock() {
            guard.poke_status = true;
            self.ctrl.cond.notify_one();
        }
    }

    fn update_clips_dir(&self, clips_dir: PathBuf) {
        if let Ok(mut guard) = self.ctrl.state.lock() {
            guard.clips_dir = clips_dir;
            self.ctrl.cond.notify_one();
        }
    }

    fn suppress_next_hud_flash(&self) {
        if let Ok(mut guard) = self.ctrl.state.lock() {
            guard.suppress_next_hud = true;
        }
    }

    fn stop(&self) {
        if let Ok(mut guard) = self.ctrl.state.lock() {
            guard.stopped = true;
            self.ctrl.cond.notify_all();
        }
    }
}

struct AppState {
    config_path: PathBuf,
    socket_path: PathBuf,
    config: RefCell<AppConfig>,
    clips: RefCell<Vec<ClipMetadata>>,
    visible_clips: RefCell<Vec<ClipMetadata>>,
    tile_handles: RefCell<Vec<TileHandle>>,
    gallery_cache: Rc<RefCell<GalleryCache>>,
    filter: RefCell<FilterState>,
    selected_ids: RefCell<HashSet<String>>,
    pinned_unfavorited_ids: RefCell<HashSet<String>>,
    selection_mode: Cell<bool>,
    focused_index: Cell<Option<usize>>,
    is_recording: Cell<bool>,
    is_manual_recording: Cell<bool>,
    manual_started_at: RefCell<Option<DateTime<Utc>>>,
    is_online: Cell<bool>,
    shared_config: Arc<Mutex<AppConfig>>,
    scan_in_flight: Arc<AtomicBool>,
    scan_pending: Arc<AtomicBool>,
    bus: UiBus,
    poller: PollerHandle,
}

pub fn build_main_window(app: &adw::Application) -> adw::ApplicationWindow {
    let config_path = AppConfig::default_path().unwrap_or_else(|_| PathBuf::from("config.toml"));
    let socket_path = default_socket_path();
    let config = AppConfig::load_or_create(&config_path).unwrap_or_default();

    let hud = HudController::new(
        app,
        config.general.hud_overlay_enabled,
        config.general.hud_position,
        config.general.hud_opacity,
        config.general.hud_duration_ms,
        config.general.hud_size,
        config.general.hud_show_details,
    );

    let (bus, rx) = UiBus::new();
    let poller = PollerHandle::spawn(
        socket_path.clone(),
        config.general.clips_dir.clone(),
        bus.clone(),
    );

    let shared_config = Arc::new(Mutex::new(config.clone()));

    let state = Rc::new(AppState {
        config_path,
        socket_path,
        config: RefCell::new(config),
        clips: RefCell::new(Vec::new()),
        visible_clips: RefCell::new(Vec::new()),
        tile_handles: RefCell::new(Vec::new()),
        gallery_cache: Rc::new(RefCell::new(GalleryCache::new())),
        filter: RefCell::new(FilterState::default()),
        selected_ids: RefCell::new(HashSet::new()),
        pinned_unfavorited_ids: RefCell::new(HashSet::new()),
        selection_mode: Cell::new(false),
        focused_index: Cell::new(None),
        is_recording: Cell::new(false),
        is_manual_recording: Cell::new(false),
        manual_started_at: RefCell::new(None),
        is_online: Cell::new(false),
        shared_config,
        scan_in_flight: Arc::new(AtomicBool::new(false)),
        scan_pending: Arc::new(AtomicBool::new(false)),
        bus,
        poller,
    });

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title(rustrec_core::APP_DISPLAY_NAME)
        .default_width(1280)
        .default_height(760)
        .build();

    let toast_overlay = adw::ToastOverlay::new();

    // --- Üst Çubuk (Kenar çubuğu kaldırıldı) ---
    let header_bar = adw::HeaderBar::builder().show_title(false).build();

    let brand_label = gtk4::Label::builder()
        .label("RustRec")
        .css_classes(["app-brand-title"])
        .build();

    let status_dot = gtk4::Box::builder()
        .valign(gtk4::Align::Center)
        .css_classes(["status-dot", "offline"])
        .build();
    let status_label = gtk4::Label::builder()
        .label("Servis kapalı")
        .valign(gtk4::Align::Center)
        .css_classes(["caption", "dim-label", "tabular-nums"])
        .build();
    let status_pill = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .valign(gtk4::Align::Center)
        .css_classes(["status-pill"])
        .build();
    status_pill.append(&status_dot);
    status_pill.append(&status_label);

    let toggle_btn = gtk4::Button::builder()
        .label("Başlat")
        .tooltip_text("Anlık klip kaydını başlat veya durdur")
        .valign(gtk4::Align::Center)
        .build();
    let save_btn = gtk4::Button::builder()
        .label("Klip Al")
        .tooltip_text("Son anları klip olarak kaydet")
        .sensitive(false)
        .valign(gtk4::Align::Center)
        .css_classes(["suggested-action"])
        .build();
    let manual_btn = gtk4::Button::builder()
        .label("Uzun Kayıt")
        .tooltip_text("Durdurana kadar kesintisiz oturum kaydı başlat")
        .valign(gtk4::Align::Center)
        .css_classes(["manual-rec-btn"])
        .build();

    let left_controls = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk4::Align::Center)
        .build();
    left_controls.append(&brand_label);
    left_controls.append(&status_pill);
    left_controls.append(&toggle_btn);
    left_controls.append(&save_btn);
    left_controls.append(&manual_btn);
    header_bar.pack_start(&left_controls);

    let prefs_btn = gtk4::Button::builder()
        .icon_name("emblem-system-symbolic")
        .tooltip_text("Ayarlar")
        .build();
    let refresh_btn = gtk4::Button::builder()
        .icon_name("view-refresh-symbolic")
        .tooltip_text("Kütüphaneyi yenile")
        .build();
    header_bar.pack_end(&prefs_btn);
    header_bar.pack_end(&refresh_btn);

    // --- Oyun Arama, Favoriler, Çoklu Seçim ve Sıralama Çubuğu ---
    let game_model = gtk4::StringList::new(&["Tüm Oyunlar (0)"]);
    let game_expr = gtk4::PropertyExpression::new(
        gtk4::StringObject::static_type(),
        gtk4::Expression::NONE,
        "string",
    );
    let game_dropdown = gtk4::DropDown::builder()
        .model(&game_model)
        .expression(&game_expr)
        .selected(0)
        .enable_search(true)
        .tooltip_text("Oyuna göre filtrele")
        .build();

    let select_mode_btn = gtk4::ToggleButton::builder()
        .icon_name("selection-mode-symbolic")
        .label("Seç")
        .tooltip_text("Toplu seçim modunu aç / kapat")
        .build();

    let search_entry = gtk4::SearchEntry::builder()
        .placeholder_text("Oyun, klip, açıklama veya etiket ara…")
        .hexpand(true)
        .build();

    let count_label = gtk4::Label::builder()
        .label("0 klip · 0 KB")
        .valign(gtk4::Align::Center)
        .css_classes(["dim-label", "caption", "tabular-nums"])
        .build();

    let sort_model = gtk4::StringList::new(&["En Yeni", "En Eski", "En Büyük", "En Uzun"]);
    let sort_dropdown = gtk4::DropDown::builder()
        .model(&sort_model)
        .selected(0)
        .tooltip_text("Sıralama ölçütü")
        .build();

    let filter_bar = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .css_classes(["filter-bar"])
        .build();
    filter_bar.append(&game_dropdown);
    filter_bar.append(&search_entry);
    filter_bar.append(&count_label);
    filter_bar.append(&sort_dropdown);
    filter_bar.append(&select_mode_btn);

    // --- Toplu İşlem Şeridi (seçili klip > 0 iken görünür) ---
    let bulk_bar = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .visible(false)
        .css_classes(["bulk-action-bar"])
        .build();
    let bulk_count_lbl = gtk4::Label::builder()
        .label("0 klip seçildi")
        .hexpand(true)
        .halign(gtk4::Align::Start)
        .css_classes(["caption", "tabular-nums"])
        .build();
    let bulk_all_btn = gtk4::Button::builder().label("Tümünü Seç").build();
    let bulk_fav_btn = gtk4::Button::builder().label("Favorile").build();
    let bulk_delete_btn = gtk4::Button::builder()
        .label("Seçilenleri Sil")
        .css_classes(["destructive-action"])
        .build();
    let bulk_clear_btn = gtk4::Button::builder().label("Vazgeç").build();
    bulk_bar.append(&bulk_count_lbl);
    bulk_bar.append(&bulk_all_btn);
    bulk_bar.append(&bulk_fav_btn);
    bulk_bar.append(&bulk_delete_btn);
    bulk_bar.append(&bulk_clear_btn);

    // --- 4 Sütunlu Tarih Gruplamalı Esnek Galeri ---
    let sections_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .hexpand(true)
        .vexpand(true)
        .margin_bottom(18)
        .build();

    let gallery_scroll = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .hexpand(true)
        .vexpand(true)
        .child(&sections_box)
        .build();

    // Kaydırma sırasında görünür bölgeye yakın kartların küçük resimlerini tembel (lazy) yükle
    let schedule_lazy_thumbs: Rc<dyn Fn()> = {
        let state = Rc::clone(&state);
        let sections_box = sections_box.clone();
        let gallery_scroll = gallery_scroll.clone();
        let scheduled = Rc::new(Cell::new(false));
        Rc::new(move || {
            if scheduled.replace(true) {
                return;
            }
            let state = Rc::clone(&state);
            let sections_box = sections_box.clone();
            let gallery_scroll = gallery_scroll.clone();
            let scheduled = Rc::clone(&scheduled);
            glib::idle_add_local_once(move || {
                scheduled.set(false);
                let handles = state.tile_handles.borrow();
                update_visible_thumbnails(
                    &handles,
                    &sections_box,
                    &gallery_scroll,
                    &state.gallery_cache,
                );
            });
        })
    };
    {
        let vadj = gallery_scroll.vadjustment();
        let sched_val = Rc::clone(&schedule_lazy_thumbs);
        vadj.connect_value_changed(move |_| sched_val());
        let sched_page = Rc::clone(&schedule_lazy_thumbs);
        vadj.connect_page_size_notify(move |_| sched_page());
    }

    let empty_status = adw::StatusPage::builder()
        .icon_name("video-x-generic-symbolic")
        .title("Henüz klip yok")
        .description("Kayıt başlatıp klip aldığınızda burada görünecektir.")
        .build();

    let gallery_stack = gtk4::Stack::new();
    gallery_stack.add_named(&gallery_scroll, Some("gallery"));
    gallery_stack.add_named(&empty_status, Some("empty"));

    let library_body = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .hexpand(true)
        .vexpand(true)
        .build();
    library_body.append(&filter_bar);
    library_body.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
    library_body.append(&bulk_bar);
    library_body.append(&gallery_stack);

    let library_toolbar = adw::ToolbarView::new();
    library_toolbar.add_top_bar(&header_bar);
    library_toolbar.set_content(Some(&library_body));

    let root_stack = gtk4::Stack::builder()
        .transition_type(gtk4::StackTransitionType::Crossfade)
        .transition_duration(140)
        .build();
    root_stack.add_named(&library_toolbar, Some("library"));
    let editor_slot: Rc<RefCell<Option<adw::ToolbarView>>> = Rc::new(RefCell::new(None));

    toast_overlay.set_child(Some(&root_stack));
    window.set_content(Some(&toast_overlay));

    // Editörü kapatıp GL/mpv kaynaklarını temizleyen yardımcı
    let close_editor: Rc<dyn Fn()> = {
        let root_stack = root_stack.clone();
        let editor_slot = Rc::clone(&editor_slot);
        let library_toolbar_close = library_toolbar.clone();
        Rc::new(move || {
            root_stack.set_visible_child_name("library");
            if let Some(old) = editor_slot.borrow_mut().take() {
                root_stack.remove(&old);
            }
            library_toolbar_close.grab_focus();
        })
    };

    let update_bulk_bar: Rc<dyn Fn()> = {
        let state = Rc::clone(&state);
        let bulk_bar = bulk_bar.clone();
        let bulk_count_lbl = bulk_count_lbl.clone();
        let bulk_fav_btn = bulk_fav_btn.clone();
        let bulk_delete_btn = bulk_delete_btn.clone();
        Rc::new(move || {
            let n = state.selected_ids.borrow().len();
            bulk_count_lbl.set_label(&format!("{n} klip seçildi"));
            bulk_fav_btn.set_sensitive(n > 0);
            bulk_delete_btn.set_sensitive(n > 0);
            bulk_bar.set_visible(n > 0 || state.selection_mode.get());
        })
    };

    // Mevcut kartlar üzerinde yerinde (sıfır FlowBox yıkımı) odak / seçim güncelleme yardımcıları
    let set_focus_in_place: Rc<dyn Fn(Option<usize>)> = {
        let state = Rc::clone(&state);
        let sections_box = sections_box.clone();
        let gallery_scroll = gallery_scroll.clone();
        Rc::new(move |next: Option<usize>| {
            let prev = state.focused_index.get();
            if prev == next {
                return;
            }
            let handles = state.tile_handles.borrow();
            if let Some(old_idx) = prev {
                if let Some(h) = handles.get(old_idx) {
                    h.set_focused(false);
                }
            }
            state.focused_index.set(next);
            if let Some(new_idx) = next {
                if let Some(h) = handles.get(new_idx) {
                    h.set_focused(true);
                    if let Some(bounds) = h.root.compute_bounds(&sections_box) {
                        let vadj = gallery_scroll.vadjustment();
                        let top = f64::from(bounds.y());
                        let bottom = f64::from(bounds.y() + bounds.height());
                        let cur = vadj.value();
                        let page = vadj.page_size();
                        if top < cur {
                            vadj.set_value((top - 12.0).max(vadj.lower()));
                        } else if bottom > cur + page {
                            let max_val = (vadj.upper() - page).max(vadj.lower());
                            vadj.set_value((bottom - page + 12.0).min(max_val));
                        }
                    }
                }
            }
        })
    };

    let sync_selection_in_place: Rc<dyn Fn()> = {
        let state = Rc::clone(&state);
        Rc::new(move || {
            let sel_mode = state.selection_mode.get();
            let selected = state.selected_ids.borrow();
            let handles = state.tile_handles.borrow();
            for handle in handles.iter() {
                handle.set_selection_mode(sel_mode);
                handle.set_selected(selected.contains(&handle.clip_id));
            }
        })
    };

    // Klip silme onay penceresi
    let make_delete_handler = {
        let state = Rc::clone(&state);
        let window_clone = window.clone();
        let toast_overlay = toast_overlay.clone();
        let close_editor = Rc::clone(&close_editor);
        let update_bulk_bar = Rc::clone(&update_bulk_bar);
        move |close_editor_on_confirm: bool| -> Rc<dyn Fn(ClipMetadata)> {
            let state = Rc::clone(&state);
            let window_clone = window_clone.clone();
            let toast_overlay = toast_overlay.clone();
            let close_editor = Rc::clone(&close_editor);
            let update_bulk_bar = Rc::clone(&update_bulk_bar);
            Rc::new(move |clip: ClipMetadata| {
                let dialog = adw::AlertDialog::builder()
                    .heading("Klip silinsin mi?")
                    .body(format!(
                        "\"{}\" diskten kalıcı olarak silinecek.",
                        clip_display_title(&clip)
                    ))
                    .build();
                dialog.add_response("cancel", "Vazgeç");
                dialog.add_response("delete", "Sil");
                dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
                dialog.set_default_response(Some("cancel"));
                dialog.set_close_response("cancel");

                let state = Rc::clone(&state);
                let toast_overlay = toast_overlay.clone();
                let close_editor = Rc::clone(&close_editor);
                let update_bulk_bar = Rc::clone(&update_bulk_bar);
                dialog.choose(&window_clone, gio::Cancellable::NONE, move |resp| {
                    if resp == "delete" {
                        if close_editor_on_confirm {
                            close_editor();
                        }
                        let cfg = state.config.borrow().clone();
                        match delete_clip_files(&clip, &cfg) {
                            Ok(()) => {
                                state.gallery_cache.borrow_mut().evict_clip(
                                    &clip.id,
                                    clip.thumbnail_path.as_deref(),
                                );
                                state.selected_ids.borrow_mut().remove(&clip.id);
                                state.pinned_unfavorited_ids.borrow_mut().remove(&clip.id);
                                update_bulk_bar();
                                toast_overlay.add_toast(adw::Toast::new("Klip silindi"));
                                trigger_library_scan(&state);
                            }
                            Err(err) => {
                                toast_overlay
                                    .add_toast(adw::Toast::new(&format!("Silinemedi: {err}")));
                            }
                        }
                    }
                });
            })
        }
    };

    let gallery_delete_handler = make_delete_handler(false);
    let editor_delete_handler = make_delete_handler(true);

    let confirm_bulk_delete: Rc<dyn Fn(Vec<ClipMetadata>)> = {
        let state = Rc::clone(&state);
        let window_clone = window.clone();
        let toast_overlay = toast_overlay.clone();
        let update_bulk_bar = Rc::clone(&update_bulk_bar);
        let select_mode_btn = select_mode_btn.clone();
        Rc::new(move |targets: Vec<ClipMetadata>| {
            if targets.is_empty() {
                return;
            }
            let count = targets.len();
            let dialog = adw::AlertDialog::builder()
                .heading(format!("{count} klip silinsin mi?"))
                .body("Seçilen klipler diskten kalıcı olarak silinecek.")
                .build();
            dialog.add_response("cancel", "Vazgeç");
            dialog.add_response("delete", "Sil");
            dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
            dialog.set_default_response(Some("cancel"));
            dialog.set_close_response("cancel");

            let state = Rc::clone(&state);
            let toast_overlay = toast_overlay.clone();
            let update_bulk_bar = Rc::clone(&update_bulk_bar);
            let select_mode_btn = select_mode_btn.clone();
            dialog.choose(&window_clone, gio::Cancellable::NONE, move |resp| {
                if resp == "delete" {
                    let cfg = state.config.borrow().clone();
                    let mut deleted = 0usize;
                    let mut cache = state.gallery_cache.borrow_mut();
                    for clip in &targets {
                        if delete_clip_files(clip, &cfg).is_ok() {
                            cache.evict_clip(&clip.id, clip.thumbnail_path.as_deref());
                            state.pinned_unfavorited_ids.borrow_mut().remove(&clip.id);
                            deleted += 1;
                        }
                    }
                    drop(cache);
                    state.selected_ids.borrow_mut().clear();
                    state.selection_mode.set(false);
                    select_mode_btn.set_active(false);
                    update_bulk_bar();
                    toast_overlay.add_toast(adw::Toast::new(&format!("{deleted} klip silindi")));
                    trigger_library_scan(&state);
                }
            });
        })
    };

    let open_editor: Rc<dyn Fn(ClipMetadata)> = {
        let state = Rc::clone(&state);
        let root_stack = root_stack.clone();
        let editor_slot = Rc::clone(&editor_slot);
        let close_editor = Rc::clone(&close_editor);
        let editor_delete_handler = Rc::clone(&editor_delete_handler);
        let toast_overlay = toast_overlay.clone();
        Rc::new(move |clip: ClipMetadata| {
            if let Some(old) = editor_slot.borrow_mut().take() {
                root_stack.remove(&old);
            }

            let cfg = state.config.borrow().clone();
            let on_back = Rc::clone(&close_editor);
            let state_exp = Rc::clone(&state);
            let toast_exp = toast_overlay.clone();
            let on_exported: Rc<dyn Fn(String, PathBuf)> = Rc::new(move |label, path| {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("dosya");
                toast_exp.add_toast(adw::Toast::new(&format!("{label} hazır: {name}")));
                state_exp.poller.suppress_next_hud_flash();
                trigger_library_scan(&state_exp);
            });
            let state_upd = Rc::clone(&state);
            let toast_upd = toast_overlay.clone();
            let on_clip_updated: Rc<dyn Fn(ClipMetadata)> = Rc::new(move |_updated| {
                toast_upd.add_toast(adw::Toast::new("Klip bilgileri güncellendi"));
                trigger_library_scan(&state_upd);
            });
            let on_delete = Rc::clone(&editor_delete_handler);
            let toast_err = toast_overlay.clone();
            let on_error: Rc<dyn Fn(String)> = Rc::new(move |msg| {
                toast_err.add_toast(adw::Toast::new(&msg));
            });

            let editor_view = build_editor_view(
                &clip,
                &cfg,
                on_back,
                on_exported,
                on_clip_updated,
                on_delete,
                on_error,
            );
            root_stack.add_named(&editor_view, Some("editor"));
            root_stack.set_visible_child_name("editor");
            editor_view.grab_focus();
            let ev_focus = editor_view.clone();
            glib::idle_add_local_once(move || {
                ev_focus.grab_focus();
            });
            *editor_slot.borrow_mut() = Some(editor_view);
        })
    };

    // --- Render yardımcıları ---
    #[derive(Clone)]
    enum GameFilterEntry {
        All,
        Favorites,
        Game(String),
    }

    let dropdown_entries: Rc<RefCell<Vec<GameFilterEntry>>> =
        Rc::new(RefCell::new(vec![GameFilterEntry::All, GameFilterEntry::Favorites]));
    let updating_game_dropdown = Rc::new(Cell::new(false));
    type RenderDropdownSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
    let render_game_dropdown_cell: RenderDropdownSlot = Rc::new(RefCell::new(None));

    let render_gallery: Rc<dyn Fn()> = {
        let state = Rc::clone(&state);
        let sections_box = sections_box.clone();
        let gallery_stack = gallery_stack.clone();
        let empty_status = empty_status.clone();
        let count_label = count_label.clone();
        let open_editor = Rc::clone(&open_editor);
        let gallery_delete_handler = Rc::clone(&gallery_delete_handler);
        let update_bulk_bar = Rc::clone(&update_bulk_bar);
        let render_dropdown_cell_ref = Rc::clone(&render_game_dropdown_cell);
        let schedule_lazy_thumbs = Rc::clone(&schedule_lazy_thumbs);
        let toast_overlay = toast_overlay.clone();

        Rc::new(move || {
            let clips = state.clips.borrow();
            let filter = state.filter.borrow();
            let pinned = state.pinned_unfavorited_ids.borrow();
            let filtered = if filter.favorites_only && !pinned.is_empty() {
                let eligible: Vec<ClipMetadata> = clips
                    .iter()
                    .filter(|c| c.favorite || pinned.contains(&c.id))
                    .cloned()
                    .collect();
                let relaxed = FilterState {
                    selected_game: filter.selected_game.clone(),
                    query: filter.query.clone(),
                    sort: filter.sort,
                    favorites_only: false,
                };
                filter_and_sort_clips(&eligible, &relaxed)
            } else {
                filter_and_sort_clips(&clips, &filter)
            };
            drop(pinned);
            let sort = filter.sort;
            let total_bytes = total_library_size_bytes(&filtered);
            drop(filter);

            count_label.set_label(&format!(
                "{} klip · {}",
                filtered.len(),
                format_size(total_bytes)
            ));
            *state.visible_clips.borrow_mut() = filtered.clone();
            state.tile_handles.borrow_mut().clear();

            if let Some(idx) = state.focused_index.get() {
                if filtered.is_empty() {
                    state.focused_index.set(None);
                } else if idx >= filtered.len() {
                    state.focused_index.set(Some(filtered.len() - 1));
                }
            }

            while let Some(child) = sections_box.first_child() {
                sections_box.remove(&child);
            }

            if filtered.is_empty() {
                if clips.is_empty() {
                    empty_status.set_title("Henüz klip yok");
                    empty_status
                        .set_description(Some("Kayıt başlatıp klip aldığınızda burada görünecektir."));
                } else {
                    empty_status.set_title("Eşleşen klip bulunamadı");
                    empty_status.set_description(Some(
                        "Arama sorgusunu veya filtreleri değiştirmeyi deneyin.",
                    ));
                }
                gallery_stack.set_visible_child_name("empty");
                return;
            }
            gallery_stack.set_visible_child_name("gallery");

            let cfg = state.config.borrow().clone();
            let sel_mode = state.selection_mode.get();
            let focused_idx = state.focused_index.get();
            let selected_snapshot = state.selected_ids.borrow().clone();

            let on_toggle_favorite: Rc<dyn Fn(ClipMetadata, bool)> = {
                let state = Rc::clone(&state);
                let toast_overlay = toast_overlay.clone();
                let render_dd_cell = Rc::clone(&render_dropdown_cell_ref);
                Rc::new(move |clip: ClipMetadata, fav: bool| {
                    let mut updated = clip.clone();
                    updated.favorite = fav;
                    let cfg = state.config.borrow().clone();
                    if let Err(err) = update_clip_metadata(&updated, &cfg) {
                        toast_overlay.add_toast(adw::Toast::new(&format!("Kaydedilemedi: {err}")));
                        return;
                    }
                    if let Some(item) = state.clips.borrow_mut().iter_mut().find(|c| c.id == clip.id)
                    {
                        item.favorite = fav;
                    }
                    if let Some(item) = state
                        .visible_clips
                        .borrow_mut()
                        .iter_mut()
                        .find(|c| c.id == clip.id)
                    {
                        item.favorite = fav;
                    }
                    if state.filter.borrow().favorites_only {
                        let mut pinned = state.pinned_unfavorited_ids.borrow_mut();
                        if fav {
                            pinned.remove(&clip.id);
                        } else {
                            pinned.insert(clip.id.clone());
                        }
                    }
                    if let Some(r_dd) = render_dd_cell.borrow().as_ref() {
                        r_dd();
                    }
                })
            };

            let on_toggle_select: Rc<dyn Fn(String, bool)> = {
                let state = Rc::clone(&state);
                let update_bulk_bar = Rc::clone(&update_bulk_bar);
                Rc::new(move |clip_id: String, checked: bool| {
                    let changed = {
                        let mut set = state.selected_ids.borrow_mut();
                        if checked {
                            set.insert(clip_id.clone())
                        } else {
                            set.remove(&clip_id)
                        }
                    };
                    if changed {
                        update_bulk_bar();
                        if let Some(handle) = state
                            .tile_handles
                            .borrow()
                            .iter()
                            .find(|h| h.clip_id == clip_id)
                        {
                            handle.set_selected(checked);
                        }
                    }
                })
            };

            let cb = TileCallbacks {
                on_edit: Rc::clone(&open_editor),
                on_play_external: Rc::new(|clip: ClipMetadata| open_with_mpv(&clip.file_path)),
                on_reveal: Rc::new(|clip: ClipMetadata| reveal_in_file_manager(&clip.file_path)),
                on_delete: Rc::clone(&gallery_delete_handler),
                on_toggle_favorite,
                on_toggle_select,
            };

            let groups: Vec<(Option<&'static str>, Vec<ClipMetadata>)> =
                if matches!(sort, SortOrder::Newest | SortOrder::Oldest) {
                    group_clips_by_date(&filtered, Local::now())
                        .into_iter()
                        .map(|(bucket, items)| (Some(bucket.label()), items))
                        .collect()
                } else {
                    vec![(None, filtered)]
                };

            let mut handles = Vec::with_capacity(state.visible_clips.borrow().len());
            let mut global_idx = 0usize;
            for (header_opt, items) in groups {
                if let Some(header_text) = header_opt {
                    let header_lbl = gtk4::Label::builder()
                        .label(header_text)
                        .halign(gtk4::Align::Start)
                        .css_classes(["date-section-header"])
                        .build();
                    sections_box.append(&header_lbl);
                }

                let flow_box = gtk4::FlowBox::builder()
                    .valign(gtk4::Align::Start)
                    .hexpand(true)
                    .homogeneous(true)
                    .min_children_per_line(4)
                    .max_children_per_line(4)
                    .selection_mode(gtk4::SelectionMode::None)
                    .row_spacing(14)
                    .column_spacing(14)
                    .margin_start(18)
                    .margin_end(18)
                    .margin_top(10)
                    .margin_bottom(8)
                    .build();

                for clip in &items {
                    let handle = build_clip_tile(
                        clip,
                        &cfg,
                        TileState {
                            selected: selected_snapshot.contains(&clip.id),
                            selection_mode: sel_mode,
                            focused: focused_idx == Some(global_idx),
                        },
                        &cb,
                        &state.gallery_cache,
                    );
                    flow_box.insert(&handle.root, -1);
                    handles.push(handle);
                    global_idx += 1;
                }

                sections_box.append(&flow_box);
            }
            *state.tile_handles.borrow_mut() = handles;
            schedule_lazy_thumbs();
        })
    };

    let render_game_dropdown: Rc<dyn Fn()> = {
        let state = Rc::clone(&state);
        let game_dropdown = game_dropdown.clone();
        let dropdown_entries = Rc::clone(&dropdown_entries);
        let updating_game_dropdown = Rc::clone(&updating_game_dropdown);

        Rc::new(move || {
            updating_game_dropdown.set(true);
            let clips = state.clips.borrow();
            let fav_count = clips.iter().filter(|c| c.favorite).count();
            let (selected_game, fav_only) = {
                let f = state.filter.borrow();
                (f.selected_game.clone(), f.favorites_only)
            };

            let mut entries: Vec<GameFilterEntry> = Vec::new();
            let mut labels: Vec<String> = Vec::new();
            let mut selected_index = 0u32;

            labels.push(format!("Tüm Oyunlar ({})", clips.len()));
            entries.push(GameFilterEntry::All);

            labels.push(format!("★ Favoriler ({fav_count})"));
            entries.push(GameFilterEntry::Favorites);

            if fav_only && selected_game.is_none() {
                selected_index = 1;
            }

            for (idx, (game, count)) in group_game_counts(&clips).into_iter().enumerate() {
                if selected_game.as_deref() == Some(game.as_str()) {
                    selected_index = (idx + 2) as u32;
                }
                labels.push(format!("{game} ({count})"));
                entries.push(GameFilterEntry::Game(game));
            }

            if selected_game.is_some() && selected_index == 0 {
                state.filter.borrow_mut().selected_game = None;
            }

            let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
            let new_model = gtk4::StringList::new(&label_refs);
            *dropdown_entries.borrow_mut() = entries;
            game_dropdown.set_model(Some(&new_model));
            game_dropdown.set_selected(selected_index);
            updating_game_dropdown.set(false);
        })
    };
    *render_game_dropdown_cell.borrow_mut() = Some(Rc::clone(&render_game_dropdown));

    // --- Sinyal bağlantıları ---
    {
        let state = Rc::clone(&state);
        let dropdown_entries = Rc::clone(&dropdown_entries);
        let updating_game_dropdown = Rc::clone(&updating_game_dropdown);
        let render_gallery = Rc::clone(&render_gallery);
        game_dropdown.connect_selected_notify(move |dd| {
            if updating_game_dropdown.get() {
                return;
            }
            let idx = dd.selected() as usize;
            let entry = dropdown_entries
                .borrow()
                .get(idx)
                .cloned()
                .unwrap_or(GameFilterEntry::All);
            {
                let mut f = state.filter.borrow_mut();
                match entry {
                    GameFilterEntry::All => {
                        f.selected_game = None;
                        f.favorites_only = false;
                        state.pinned_unfavorited_ids.borrow_mut().clear();
                    }
                    GameFilterEntry::Favorites => {
                        f.selected_game = None;
                        f.favorites_only = true;
                    }
                    GameFilterEntry::Game(g) => {
                        f.selected_game = Some(g);
                        f.favorites_only = false;
                        state.pinned_unfavorited_ids.borrow_mut().clear();
                    }
                }
            }
            state.focused_index.set(None);
            render_gallery();
        });
    }

    {
        let state = Rc::clone(&state);
        let sync_selection_in_place = Rc::clone(&sync_selection_in_place);
        let update_bulk_bar = Rc::clone(&update_bulk_bar);
        select_mode_btn.connect_toggled(move |btn| {
            let active = btn.is_active();
            state.selection_mode.set(active);
            if !active {
                state.selected_ids.borrow_mut().clear();
            }
            update_bulk_bar();
            sync_selection_in_place();
        });
    }

    {
        let state = Rc::clone(&state);
        let update_bulk_bar = Rc::clone(&update_bulk_bar);
        let sync_selection_in_place = Rc::clone(&sync_selection_in_place);
        bulk_all_btn.connect_clicked(move |_| {
            let mut set = state.selected_ids.borrow_mut();
            for clip in state.visible_clips.borrow().iter() {
                set.insert(clip.id.clone());
            }
            drop(set);
            update_bulk_bar();
            sync_selection_in_place();
        });
    }

    {
        let state = Rc::clone(&state);
        let toast_overlay = toast_overlay.clone();
        let render_game_dropdown = Rc::clone(&render_game_dropdown);
        bulk_fav_btn.connect_clicked(move |_| {
            let ids = state.selected_ids.borrow().clone();
            let cfg = state.config.borrow().clone();
            let mut changed = 0usize;
            let mut updated_ids = HashSet::new();
            for clip in state.clips.borrow_mut().iter_mut() {
                if ids.contains(&clip.id) && !clip.favorite {
                    clip.favorite = true;
                    if update_clip_metadata(clip, &cfg).is_ok() {
                        changed += 1;
                        updated_ids.insert(clip.id.clone());
                    }
                }
            }
            if !updated_ids.is_empty() {
                for clip in state.visible_clips.borrow_mut().iter_mut() {
                    if updated_ids.contains(&clip.id) {
                        clip.favorite = true;
                    }
                }
                for handle in state.tile_handles.borrow().iter() {
                    if updated_ids.contains(&handle.clip_id) {
                        handle.set_favorite(true);
                    }
                }
                render_game_dropdown();
            }
            toast_overlay.add_toast(adw::Toast::new(&format!("{changed} klip favorilendi")));
        });
    }

    {
        let state = Rc::clone(&state);
        let confirm_bulk_delete = Rc::clone(&confirm_bulk_delete);
        bulk_delete_btn.connect_clicked(move |_| {
            let ids = state.selected_ids.borrow().clone();
            let targets: Vec<ClipMetadata> = state
                .clips
                .borrow()
                .iter()
                .filter(|c| ids.contains(&c.id))
                .cloned()
                .collect();
            confirm_bulk_delete(targets);
        });
    }

    {
        let state = Rc::clone(&state);
        let update_bulk_bar = Rc::clone(&update_bulk_bar);
        let sync_selection_in_place = Rc::clone(&sync_selection_in_place);
        let select_mode_btn = select_mode_btn.clone();
        bulk_clear_btn.connect_clicked(move |_| {
            state.selected_ids.borrow_mut().clear();
            state.selection_mode.set(false);
            select_mode_btn.set_active(false);
            update_bulk_bar();
            sync_selection_in_place();
        });
    }

    {
        let state = Rc::clone(&state);
        let render_gallery = Rc::clone(&render_gallery);
        search_entry.connect_search_changed(move |entry| {
            state.filter.borrow_mut().query = entry.text().to_string();
            state.focused_index.set(None);
            render_gallery();
        });
    }

    {
        let state = Rc::clone(&state);
        let render_gallery = Rc::clone(&render_gallery);
        sort_dropdown.connect_selected_notify(move |dd| {
            state.filter.borrow_mut().sort = SortOrder::from_index(dd.selected());
            state.focused_index.set(None);
            render_gallery();
        });
    }

    {
        let state = Rc::clone(&state);
        refresh_btn.connect_clicked(move |_| {
            trigger_library_scan(&state);
            state.poller.poke_status();
        });
    }

    // Galeri klavye navigasyonu (üst düzey pencerede Capture fazında; ok tuşları, Enter, Delete, Esc)
    {
        library_toolbar.set_focusable(true);
        let key_ctrl = gtk4::EventControllerKey::new();
        key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let state = Rc::clone(&state);
        let window_for_focus = window.clone();
        let root_stack_ref = root_stack.clone();
        let library_toolbar_for_key = library_toolbar.clone();
        let open_editor = Rc::clone(&open_editor);
        let confirm_bulk_delete = Rc::clone(&confirm_bulk_delete);
        let update_bulk_bar = Rc::clone(&update_bulk_bar);
        let set_focus_in_place = Rc::clone(&set_focus_in_place);
        let sync_selection_in_place = Rc::clone(&sync_selection_in_place);
        let select_mode_btn = select_mode_btn.clone();

        key_ctrl.connect_key_pressed(move |_, key, _, _| {
            if root_stack_ref.visible_child_name().as_deref() != Some("library") {
                return glib::Propagation::Proceed;
            }
            if window_for_focus.visible_dialog().is_some() {
                return glib::Propagation::Proceed;
            }
            let focus = gtk4::prelude::GtkWindowExt::focus(&window_for_focus);
            if let Some(ref f) = focus {
                if f != &root_stack_ref && !f.is_ancestor(&root_stack_ref) {
                    return glib::Propagation::Proceed;
                }
            }
            let entry_focused = focus.as_ref().is_some_and(|w| {
                w.is::<gtk4::Editable>()
                    || w.is::<gtk4::SearchEntry>()
                    || w.is::<gtk4::Text>()
            });
            if entry_focused {
                if key == gdk::Key::Escape {
                    library_toolbar_for_key.grab_focus();
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }

            let len = state.visible_clips.borrow().len();
            if len == 0 {
                return glib::Propagation::Proceed;
            }

            match key {
                gdk::Key::Left | gdk::Key::Right | gdk::Key::Up | gdk::Key::Down => {
                    let next = match state.focused_index.get() {
                        None => 0,
                        Some(cur) => match key {
                            gdk::Key::Left => cur.saturating_sub(1),
                            gdk::Key::Right => (cur + 1).min(len - 1),
                            gdk::Key::Up => cur.saturating_sub(4),
                            gdk::Key::Down => (cur + 4).min(len - 1),
                            _ => cur,
                        },
                    };
                    set_focus_in_place(Some(next));
                    glib::Propagation::Stop
                }
                gdk::Key::Return | gdk::Key::KP_Enter => {
                    if let Some(idx) = state.focused_index.get() {
                        if let Some(clip) = state.visible_clips.borrow().get(idx).cloned() {
                            open_editor(clip);
                            return glib::Propagation::Stop;
                        }
                    }
                    glib::Propagation::Proceed
                }
                gdk::Key::Delete => {
                    let ids = state.selected_ids.borrow().clone();
                    let targets: Vec<ClipMetadata> = if !ids.is_empty() {
                        state
                            .clips
                            .borrow()
                            .iter()
                            .filter(|c| ids.contains(&c.id))
                            .cloned()
                            .collect()
                    } else if let Some(idx) = state.focused_index.get() {
                        state
                            .visible_clips
                            .borrow()
                            .get(idx)
                            .cloned()
                            .into_iter()
                            .collect()
                    } else {
                        Vec::new()
                    };
                    if !targets.is_empty() {
                        confirm_bulk_delete(targets);
                        return glib::Propagation::Stop;
                    }
                    glib::Propagation::Proceed
                }
                gdk::Key::Escape => {
                    if !state.selected_ids.borrow().is_empty() || state.selection_mode.get() {
                        state.selected_ids.borrow_mut().clear();
                        state.selection_mode.set(false);
                        select_mode_btn.set_active(false);
                        update_bulk_bar();
                        sync_selection_in_place();
                        return glib::Propagation::Stop;
                    }
                    if state.focused_index.get().is_some() {
                        set_focus_in_place(None);
                        return glib::Propagation::Stop;
                    }
                    glib::Propagation::Proceed
                }
                _ => glib::Propagation::Proceed,
            }
        });
        window.add_controller(key_ctrl);
    }

    {
        let state = Rc::clone(&state);
        toggle_btn.connect_clicked(move |_| {
            let bus = state.bus.clone();
            let sock = state.socket_path.clone();
            let is_online = state.is_online.get();
            let is_recording = state.is_recording.get();

            thread::spawn(move || {
                if !is_online {
                    if let Err(err) = ipc_client::spawn_daemon_background() {
                        bus.send(UiMsg::ActionError(err));
                        return;
                    }
                    for _ in 0..20 {
                        thread::sleep(Duration::from_millis(100));
                        if matches!(
                            ipc_client::fetch_status(&sock),
                            DaemonStatusSnapshot::Online { .. }
                        ) {
                            break;
                        }
                    }
                    match ipc_client::start_replay(&sock) {
                        Ok(_) => {
                            bus.send(UiMsg::Toast("Kayıt başlatıldı".to_string()));
                        }
                        Err(err) => {
                            bus.send(UiMsg::ActionError(err));
                        }
                    }
                } else if is_recording {
                    match ipc_client::stop_replay(&sock) {
                        Ok(()) => {
                            bus.send(UiMsg::Toast("Kayıt durduruldu".to_string()));
                        }
                        Err(err) => {
                            bus.send(UiMsg::ActionError(err));
                        }
                    }
                } else {
                    match ipc_client::start_replay(&sock) {
                        Ok(_) => {
                            bus.send(UiMsg::Toast("Kayıt başlatıldı".to_string()));
                        }
                        Err(err) => {
                            bus.send(UiMsg::ActionError(err));
                        }
                    }
                }
                bus.send(UiMsg::StatusUpdated(ipc_client::fetch_status(&sock)));
            });
        });
    }

    {
        let state = Rc::clone(&state);
        save_btn.connect_clicked(move |_| {
            let bus = state.bus.clone();
            let sock = state.socket_path.clone();
            let poller = state.poller.clone();
            thread::spawn(move || match ipc_client::save_clip(&sock, None) {
                Ok(clip) => {
                    poller.suppress_next_hud_flash();
                    bus.send(UiMsg::ClipSaved(Box::new(clip)));
                }
                Err(err) => {
                    bus.send(UiMsg::ActionError(err));
                }
            });
        });
    }

    {
        let state = Rc::clone(&state);
        manual_btn.connect_clicked(move |_| {
            let bus = state.bus.clone();
            let sock = state.socket_path.clone();
            let poller = state.poller.clone();
            let is_online = state.is_online.get();
            let is_manual = state.is_manual_recording.get();

            thread::spawn(move || {
                if !is_online {
                    if let Err(err) = ipc_client::spawn_daemon_background() {
                        bus.send(UiMsg::ActionError(err));
                        return;
                    }
                    for _ in 0..20 {
                        thread::sleep(Duration::from_millis(100));
                        if matches!(
                            ipc_client::fetch_status(&sock),
                            DaemonStatusSnapshot::Online { .. }
                        ) {
                            break;
                        }
                    }
                    match ipc_client::start_manual_record(&sock) {
                        Ok(()) => bus.send(UiMsg::Toast("Uzun kayıt başlatıldı".to_string())),
                        Err(err) => bus.send(UiMsg::ActionError(err)),
                    }
                } else if is_manual {
                    match ipc_client::stop_manual_record(&sock) {
                        Ok(Some(clip)) => {
                            poller.suppress_next_hud_flash();
                            bus.send(UiMsg::ClipSaved(Box::new(clip)));
                        }
                        Ok(None) => {
                            bus.send(UiMsg::Toast("Uzun kayıt durduruldu".to_string()));
                            bus.send(UiMsg::LibraryChanged {
                                new_clip_added: false,
                            });
                        }
                        Err(err) => bus.send(UiMsg::ActionError(err)),
                    }
                } else {
                    match ipc_client::start_manual_record(&sock) {
                        Ok(()) => bus.send(UiMsg::Toast("Uzun kayıt başlatıldı".to_string())),
                        Err(err) => bus.send(UiMsg::ActionError(err)),
                    }
                }
                bus.send(UiMsg::StatusUpdated(ipc_client::fetch_status(&sock)));
            });
        });
    }

    {
        let window_clone = window.clone();
        let state = Rc::clone(&state);
        let toast_overlay = toast_overlay.clone();
        let hud = hud.clone();
        prefs_btn.connect_clicked(move |_| {
            let state_saved = Rc::clone(&state);
            let toast_overlay = toast_overlay.clone();
            let hud_saved = hud.clone();
            show_preferences_dialog(
                &window_clone,
                state.config_path.clone(),
                state.socket_path.clone(),
                hud.clone(),
                Rc::new(move |updated_cfg| {
                    hud_saved.update_config(
                        updated_cfg.general.hud_overlay_enabled,
                        updated_cfg.general.hud_position,
                        updated_cfg.general.hud_opacity,
                        updated_cfg.general.hud_duration_ms,
                        updated_cfg.general.hud_size,
                        updated_cfg.general.hud_show_details,
                    );
                    state_saved
                        .poller
                        .update_clips_dir(updated_cfg.general.clips_dir.clone());
                    if let Ok(mut guard) = state_saved.shared_config.lock() {
                        *guard = updated_cfg.clone();
                    }
                    *state_saved.config.borrow_mut() = updated_cfg;
                    toast_overlay.add_toast(adw::Toast::new("Ayarlar kaydedildi"));
                    trigger_library_scan(&state_saved);
                    state_saved.poller.poke_status();
                }),
            );
        });
    }

    // --- Olay güdümlü UI mesaj dağıtıcısı (boşta 0 CPU uyandırması) ---
    {
        let state = Rc::clone(&state);
        let render_game_dropdown = Rc::clone(&render_game_dropdown);
        let render_gallery = Rc::clone(&render_gallery);
        let status_dot = status_dot.clone();
        let status_label = status_label.clone();
        let toggle_btn = toggle_btn.clone();
        let save_btn = save_btn.clone();
        let manual_btn = manual_btn.clone();
        let manual_timer_active = Rc::new(Cell::new(false));
        let toast_overlay = toast_overlay.clone();
        let hud = hud.clone();
        let scheduled = Arc::clone(&state.bus.scheduled);
        let rx = RefCell::new(rx);

        let drain_fn: Rc<dyn Fn()> = Rc::new(move || {
            scheduled.swap(false, Ordering::AcqRel);
            let Ok(receiver) = rx.try_borrow() else {
                return;
            };
            while let Ok(msg) = receiver.try_recv() {
                match msg {
                    UiMsg::LibraryLoaded(clips) => {
                        state.gallery_cache.borrow_mut().retain_clips(&clips);
                        let valid_ids: HashSet<&str> =
                            clips.iter().map(|c| c.id.as_str()).collect();
                        state
                            .pinned_unfavorited_ids
                            .borrow_mut()
                            .retain(|id| valid_ids.contains(id.as_str()));
                        *state.clips.borrow_mut() = clips;
                        render_game_dropdown();
                        render_gallery();
                    }
                    UiMsg::StatusUpdated(snapshot) => {
                        status_dot.remove_css_class("recording");
                        status_dot.remove_css_class("idle");
                        status_dot.remove_css_class("offline");

                        match snapshot {
                            DaemonStatusSnapshot::Offline => {
                                state.is_online.set(false);
                                state.is_recording.set(false);
                                state.is_manual_recording.set(false);
                                *state.manual_started_at.borrow_mut() = None;
                                status_dot.add_css_class("offline");
                                status_label.set_label("Servis kapalı");
                                toggle_btn.set_label("Başlat");
                                save_btn.set_sensitive(false);
                                manual_btn.set_label("Uzun Kayıt");
                                manual_btn.remove_css_class("recording");
                            }
                            DaemonStatusSnapshot::Online {
                                state: rec_state,
                                replay_seconds,
                                manual_recording,
                                manual_started_at,
                            } => {
                                state.is_online.set(true);
                                state.is_manual_recording.set(manual_recording);
                                *state.manual_started_at.borrow_mut() = manual_started_at;

                                if manual_recording {
                                    let elapsed = format_elapsed_mmss(manual_started_at);
                                    manual_btn.set_label(&format!("Kaydı Bitir · {elapsed}"));
                                    manual_btn.add_css_class("recording");
                                    if !manual_timer_active.replace(true) {
                                        let state_t = Rc::clone(&state);
                                        let manual_btn_t = manual_btn.clone();
                                        let status_lbl_t = status_label.clone();
                                        let active_flag = Rc::clone(&manual_timer_active);
                                        glib::timeout_add_local(
                                            Duration::from_secs(1),
                                            move || {
                                                if !state_t.is_manual_recording.get() {
                                                    active_flag.set(false);
                                                    return glib::ControlFlow::Break;
                                                }
                                                let el = format_elapsed_mmss(
                                                    *state_t.manual_started_at.borrow(),
                                                );
                                                manual_btn_t
                                                    .set_label(&format!("Kaydı Bitir · {el}"));
                                                status_lbl_t
                                                    .set_label(&format!("Uzun Kayıt · {el}"));
                                                glib::ControlFlow::Continue
                                            },
                                        );
                                    }
                                } else {
                                    manual_btn.set_label("Uzun Kayıt");
                                    manual_btn.remove_css_class("recording");
                                }

                                match rec_state {
                                    RecorderState::Recording { .. } => {
                                        state.is_recording.set(true);
                                        status_dot.add_css_class("recording");
                                        if manual_recording {
                                            let elapsed = format_elapsed_mmss(manual_started_at);
                                            status_label
                                                .set_label(&format!("Uzun Kayıt · {elapsed}"));
                                        } else {
                                            status_label
                                                .set_label(&format!("Kayıt · {replay_seconds} sn"));
                                        }
                                        toggle_btn.set_label("Durdur");
                                        save_btn.set_sensitive(true);
                                    }
                                    RecorderState::Starting => {
                                        state.is_recording.set(false);
                                        status_dot.add_css_class("idle");
                                        status_label.set_label("Başlatılıyor…");
                                        toggle_btn.set_label("Durdur");
                                        save_btn.set_sensitive(false);
                                    }
                                    RecorderState::Error { message } => {
                                        state.is_recording.set(false);
                                        status_dot.add_css_class("offline");
                                        status_label.set_label(&format!("Hata: {message}"));
                                        toggle_btn.set_label("Başlat");
                                        save_btn.set_sensitive(false);
                                    }
                                    RecorderState::Stopped => {
                                        state.is_recording.set(false);
                                        if manual_recording {
                                            let elapsed = format_elapsed_mmss(manual_started_at);
                                            status_dot.add_css_class("recording");
                                            status_label
                                                .set_label(&format!("Uzun Kayıt · {elapsed}"));
                                        } else {
                                            status_dot.add_css_class("idle");
                                            status_label.set_label("Hazır");
                                        }
                                        toggle_btn.set_label("Başlat");
                                        save_btn.set_sensitive(false);
                                    }
                                }
                            }
                        }
                    }
                    UiMsg::LibraryChanged { new_clip_added } => {
                        if new_clip_added {
                            hud.flash_clip_saved("Klip Kaydedildi");
                        }
                        trigger_library_scan(&state);
                    }
                    UiMsg::ClipSaved(clip) => {
                        let name = clip_display_title(&clip);
                        hud.flash_clip_saved("Klip Kaydedildi");
                        toast_overlay.add_toast(adw::Toast::new(&format!("Kaydedildi: {name}")));
                        trigger_library_scan(&state);
                    }
                    UiMsg::Toast(text) => {
                        toast_overlay.add_toast(adw::Toast::new(&text));
                    }
                    UiMsg::ActionError(err) => {
                        toast_overlay.add_toast(adw::Toast::new(&format!("Hata: {err}")));
                    }
                }
            }
        });

        UI_DRAIN_CB.with(|cell| {
            *cell.borrow_mut() = Some(drain_fn);
        });
    }

    // Pencere kapanınca arka plan yoklayıcısını, mesaj kanalını ve HUD penceresini temizle
    {
        let poller = state.poller.clone();
        let hud_close = hud.clone();
        window.connect_destroy(move |_| {
            poller.stop();
            hud_close.close();
            UI_DRAIN_CB.with(|cell| {
                *cell.borrow_mut() = None;
            });
        });
    }

    // İlk yükleme (arka plan poller başlangıçta zaten ilk durum yoklamasını yapar)
    trigger_library_scan(&state);

    window
}

fn trigger_library_scan(state: &Rc<AppState>) {
    if state.scan_in_flight.swap(true, Ordering::AcqRel) {
        state.scan_pending.store(true, Ordering::Release);
        return;
    }

    let shared_config = Arc::clone(&state.shared_config);
    let bus = state.bus.clone();
    let in_flight = Arc::clone(&state.scan_in_flight);
    let pending = Arc::clone(&state.scan_pending);

    thread::spawn(move || loop {
        pending.store(false, Ordering::Release);
        let cfg = match shared_config.lock() {
            Ok(g) => g.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        if let Ok(clips) = rustrec_media::scan_library(&cfg) {
            bus.send(UiMsg::LibraryLoaded(clips));
        }
        if !pending.swap(false, Ordering::AcqRel) {
            in_flight.store(false, Ordering::Release);
            // Küçük yarış penceresini kapat: store(false) öncesi pending tekrar true olduysa bir kez daha tara
            if pending.load(Ordering::Acquire) && !in_flight.swap(true, Ordering::AcqRel) {
                continue;
            }
            break;
        }
    });
}
