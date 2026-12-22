use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText, Stroke};
use rustrec_core::{
    configure_background_command, default_socket_path, resolve_bundled_binary, AppConfig,
    ClipMetadata, IpcData, IpcRequest, IpcResponse, RecorderState,
};
use rustrec_daemon::client;
use rustrec_media::{delete_clip_caches, scan_library, update_clip_metadata};

use crate::editor::{EditorOutcome, EditorView};
use crate::gallery::{show_gallery, GalleryCache, GalleryEvent};
use crate::preferences::{PreferencesModal, PrefsOutcome};
use crate::theme::{
    apply_dark_theme, filter_and_sort_clips, format_size, group_game_counts,
    total_library_size_bytes, FilterState, SortOrder, ACCENT_RED, ACCENT_STAR, ACCENT_TEAL,
    BG_DECK, BG_STAGE, BORDER_SUBTLE, TEXT_MUTED,
};

enum BgMsg {
    Status(Option<(RecorderState, u32)>),
    Library(Vec<ClipMetadata>),
    Toast(String),
}

pub struct RustRecWinApp {
    config_path: PathBuf,
    socket_path: PathBuf,
    config: AppConfig,
    clips: Vec<ClipMetadata>,
    visible_clips: Vec<ClipMetadata>,
    filter: FilterState,
    selection_mode: bool,
    selected_ids: HashSet<String>,
    focused_index: Option<usize>,
    daemon_state: Option<(RecorderState, u32)>,
    gallery_cache: GalleryCache,
    editor: Option<EditorView>,
    prefs: Option<PreferencesModal>,
    confirm_bulk_delete: Option<Vec<ClipMetadata>>,
    toast: Option<(String, Instant)>,
    bg_rx: mpsc::Receiver<BgMsg>,
    bg_tx: mpsc::Sender<BgMsg>,
    last_poll: Instant,
    last_scan: Instant,
}

impl RustRecWinApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_dark_theme(&cc.egui_ctx);

        let config_path = AppConfig::default_path()
            .unwrap_or_else(|_| PathBuf::from("rustrec-config.toml"));
        let config = AppConfig::load_or_create(&config_path).unwrap_or_default();
        let socket_path = default_socket_path();
        let (bg_tx, bg_rx) = mpsc::channel();

        let mut app = Self {
            config_path,
            socket_path,
            config,
            clips: Vec::new(),
            visible_clips: Vec::new(),
            filter: FilterState::default(),
            selection_mode: false,
            selected_ids: HashSet::new(),
            focused_index: None,
            daemon_state: None,
            gallery_cache: GalleryCache::default(),
            editor: None,
            prefs: None,
            confirm_bulk_delete: None,
            toast: None,
            bg_rx,
            bg_tx,
            last_poll: Instant::now() - Duration::from_secs(10),
            last_scan: Instant::now() - Duration::from_secs(30),
        };
        app.trigger_poll();
        app.trigger_scan();
        app
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn trigger_poll(&mut self) {
        self.last_poll = Instant::now();
        let sock = self.socket_path.clone();
        let tx = self.bg_tx.clone();
        thread::spawn(move || {
            let status = match client::send_request(
                &sock,
                &IpcRequest::GetStatus,
                Duration::from_millis(600),
            ) {
                Ok(IpcResponse::Ok {
                    data:
                        IpcData::Status {
                            state,
                            replay_seconds,
                            ..
                        },
                }) => Some((state, replay_seconds)),
                _ => None,
            };
            let _ = tx.send(BgMsg::Status(status));
        });
    }

    fn trigger_scan(&mut self) {
        self.last_scan = Instant::now();
        let cfg = self.config.clone();
        let tx = self.bg_tx.clone();
        thread::spawn(move || {
            if let Ok(clips) = scan_library(&cfg) {
                let _ = tx.send(BgMsg::Library(clips));
            }
        });
    }

    fn refilter(&mut self) {
        self.visible_clips = filter_and_sort_clips(&self.clips, &self.filter);
    }

    fn send_daemon_action(&self, req: IpcRequest, spawn_if_offline: bool) {
        let sock = self.socket_path.clone();
        let tx = self.bg_tx.clone();
        thread::spawn(move || {
            if spawn_if_offline {
                let alive = client::send_request(&sock, &IpcRequest::Ping, Duration::from_millis(300))
                    .is_ok();
                if !alive {
                    let bin = resolve_bundled_binary("rustrec");
                    let mut cmd = Command::new(&bin);
                    configure_background_command(&mut cmd);
                    if let Err(e) = cmd.arg("daemon").spawn() {
                        let _ = tx.send(BgMsg::Toast(format!("Servis başlatılamadı: {e}")));
                        return;
                    }
                    for _ in 0..20 {
                        thread::sleep(Duration::from_millis(120));
                        if client::send_request(&sock, &IpcRequest::Ping, Duration::from_millis(250))
                            .is_ok()
                        {
                            break;
                        }
                    }
                }
            }
            match client::send_request(&sock, &req, Duration::from_secs(20)) {
                Ok(IpcResponse::Ok {
                    data: IpcData::ClipSaved { .. },
                }) => {
                    let _ = tx.send(BgMsg::Toast("Klip kaydedildi!".into()));
                }
                Ok(IpcResponse::Error { message }) => {
                    let _ = tx.send(BgMsg::Toast(format!("Hata: {message}")));
                }
                Err(e) => {
                    let _ = tx.send(BgMsg::Toast(format!("Servis hatası: {e}")));
                }
                _ => {}
            }
        });
    }

    fn drain_bg(&mut self) {
        while let Ok(msg) = self.bg_rx.try_recv() {
            match msg {
                BgMsg::Status(s) => self.daemon_state = s,
                BgMsg::Library(clips) => {
                    let ids: HashSet<String> = clips.iter().map(|c| c.id.clone()).collect();
                    self.gallery_cache.retain_clips(&ids);
                    self.selected_ids.retain(|id| ids.contains(id));
                    self.clips = clips;
                    self.refilter();
                }
                BgMsg::Toast(t) => {
                    self.set_toast(t);
                    self.trigger_scan();
                    self.trigger_poll();
                }
            }
        }
    }
}

impl eframe::App for RustRecWinApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_bg();

        if self.last_poll.elapsed() >= Duration::from_secs(2) {
            self.trigger_poll();
        }
        if self.editor.is_none() && self.last_scan.elapsed() >= Duration::from_secs(5) {
            self.trigger_scan();
        }

        // Düzenleyici aktifse tüm ekranı düzenleyiciye ver
        if let Some(editor) = self.editor.as_mut() {
            match editor.show(ctx) {
                EditorOutcome::Close => {
                    self.editor = None;
                    self.trigger_scan();
                }
                EditorOutcome::ClipUpdated(_) => {
                    self.set_toast("Klip bilgileri güncellendi");
                    self.trigger_scan();
                }
                EditorOutcome::ClipDeleted(id) => {
                    self.gallery_cache.evict_clip(&id);
                    self.selected_ids.remove(&id);
                    self.editor = None;
                    self.set_toast("Klip silindi");
                    self.trigger_scan();
                }
                EditorOutcome::Toast(msg) => {
                    self.set_toast(msg);
                    self.trigger_scan();
                }
                EditorOutcome::None => {}
            }
            self.render_toast(ctx);
            return;
        }

        // Üst kompakt araç çubuğu (sol yan çubuk yok)
        egui::TopBottomPanel::top("top_bar")
            .frame(
                egui::Frame::NONE
                    .fill(BG_DECK)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (dot_color, status_text, is_rec) = match &self.daemon_state {
                        Some((RecorderState::Recording { .. }, secs)) => {
                            (ACCENT_RED, format!("Kayıt · {secs} sn"), true)
                        }
                        Some((RecorderState::Starting, _)) => {
                            (ACCENT_STAR, "Başlatılıyor…".to_string(), false)
                        }
                        Some((RecorderState::Error { message }, _)) => {
                            (ACCENT_RED, format!("Hata: {message}"), false)
                        }
                        Some((RecorderState::Stopped, _)) => {
                            (ACCENT_TEAL, "Hazır".to_string(), false)
                        }
                        None => (TEXT_MUTED, "Servis kapalı".to_string(), false),
                    };

                    let (dot_rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter().circle_filled(dot_rect.center(), 4.5, dot_color);
                    ui.label(RichText::new(status_text).strong());

                    let toggle_lbl = if is_rec { "Durdur" } else { "Başlat" };
                    if ui.button(toggle_lbl).clicked() {
                        if is_rec {
                            self.send_daemon_action(IpcRequest::StopReplay, false);
                        } else {
                            self.send_daemon_action(IpcRequest::StartReplay, true);
                        }
                    }

                    let save_btn = egui::Button::new(RichText::new("Klip Al").strong().color(BG_STAGE))
                        .fill(if is_rec { ACCENT_TEAL } else { Color32::from_rgb(0x3a, 0x42, 0x4e) });
                    if ui.add_enabled(is_rec, save_btn).clicked() {
                        self.send_daemon_action(IpcRequest::SaveClip { seconds: None }, false);
                    }

                    ui.separator();

                    // Oyun filtresi
                    let games = group_game_counts(&self.clips);
                    let cur_game = self
                        .filter
                        .selected_game
                        .clone()
                        .unwrap_or_else(|| "Tüm Oyunlar".to_string());
                    egui::ComboBox::from_id_salt("game_dd")
                        .width(140.0)
                        .selected_text(cur_game)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(self.filter.selected_game.is_none(), "Tüm Oyunlar")
                                .clicked()
                            {
                                self.filter.selected_game = None;
                                self.refilter();
                            }
                            for (g, cnt) in games {
                                let sel = self.filter.selected_game.as_deref() == Some(g.as_str());
                                if ui.selectable_label(sel, format!("{g} ({cnt})")).clicked() {
                                    self.filter.selected_game = Some(g);
                                    self.refilter();
                                }
                            }
                        });

                    // Arama
                    let search_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.filter.query)
                            .hint_text("Oyun, klip veya etiket ara…")
                            .desired_width(190.0),
                    );
                    if search_resp.changed() {
                        self.refilter();
                    }

                    // Sıralama
                    egui::ComboBox::from_id_salt("sort_dd")
                        .width(105.0)
                        .selected_text(self.filter.sort.label())
                        .show_ui(ui, |ui| {
                            for s in [
                                SortOrder::Newest,
                                SortOrder::Oldest,
                                SortOrder::Largest,
                                SortOrder::Longest,
                            ] {
                                if ui.selectable_label(self.filter.sort == s, s.label()).clicked() {
                                    self.filter.sort = s;
                                    self.refilter();
                                }
                            }
                        });

                    if ui
                        .selectable_label(self.filter.favorites_only, "★ Favoriler")
                        .clicked()
                    {
                        self.filter.favorites_only = !self.filter.favorites_only;
                        self.refilter();
                    }

                    if ui.selectable_label(self.selection_mode, "Seç").clicked() {
                        self.selection_mode = !self.selection_mode;
                        if !self.selection_mode {
                            self.selected_ids.clear();
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Ayarlar").clicked() {
                            self.prefs = Some(PreferencesModal::new(self.config.clone()));
                        }
                        let total = total_library_size_bytes(&self.clips);
                        ui.label(
                            RichText::new(format!(
                                "{} klip · {}",
                                self.clips.len(),
                                format_size(total)
                            ))
                            .size(11.5)
                            .color(TEXT_MUTED),
                        );
                    });
                });
            });

        // Toplu seçim çubuğu
        if !self.selected_ids.is_empty() {
            egui::TopBottomPanel::top("bulk_bar")
                .frame(
                    egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(0x2d, 0xd4, 0xbf, 0x20))
                        .inner_margin(egui::Margin::symmetric(14, 6))
                        .stroke(Stroke::new(1.0_f32, ACCENT_TEAL)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("{} klip seçildi", self.selected_ids.len())).strong());
                        if ui.button("Tümünü Seç").clicked() {
                            for c in &self.visible_clips {
                                self.selected_ids.insert(c.id.clone());
                            }
                        }
                        if ui.button("Favorile").clicked() {
                            let targets: Vec<ClipMetadata> = self
                                .clips
                                .iter()
                                .filter(|c| self.selected_ids.contains(&c.id))
                                .cloned()
                                .collect();
                            for mut c in targets {
                                c.favorite = true;
                                let _ = update_clip_metadata(&c, &self.config);
                            }
                            self.trigger_scan();
                        }
                        if ui
                            .button(RichText::new("Seçilenleri Sil").color(ACCENT_RED))
                            .clicked()
                        {
                            let targets: Vec<ClipMetadata> = self
                                .clips
                                .iter()
                                .filter(|c| self.selected_ids.contains(&c.id))
                                .cloned()
                                .collect();
                            self.confirm_bulk_delete = Some(targets);
                        }
                        if ui.button("Vazgeç").clicked() {
                            self.selected_ids.clear();
                            self.selection_mode = false;
                        }
                    });
                });
        }

        // Ana 4 sütunlu galeri
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(BG_STAGE)
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ctx, |ui| {
                if let Some(ev) = show_gallery(
                    ui,
                    ctx,
                    &self.visible_clips,
                    &self.config,
                    self.filter.sort,
                    self.selection_mode,
                    &self.selected_ids,
                    &mut self.focused_index,
                    &mut self.gallery_cache,
                ) {
                    match ev {
                        GalleryEvent::OpenClip(clip) => {
                            self.editor = Some(EditorView::new(clip, self.config.clone()));
                        }
                        GalleryEvent::ToggleFavorite(mut clip) => {
                            clip.favorite = !clip.favorite;
                            if update_clip_metadata(&clip, &self.config).is_ok() {
                                self.trigger_scan();
                            }
                        }
                        GalleryEvent::ToggleSelect(id) => {
                            if !self.selected_ids.remove(&id) {
                                self.selected_ids.insert(id);
                            }
                        }
                        GalleryEvent::DeleteClips(targets) => {
                            self.confirm_bulk_delete = Some(targets);
                        }
                    }
                }
            });

        // Ayarlar penceresi
        if let Some(prefs) = self.prefs.as_mut() {
            match prefs.show(ctx, &self.config_path) {
                PrefsOutcome::Saved(cfg) => {
                    self.config = cfg;
                    self.prefs = None;
                    self.send_daemon_action(IpcRequest::ReloadConfig, false);
                    self.set_toast("Ayarlar kaydedildi");
                    self.trigger_scan();
                }
                PrefsOutcome::Cancelled => self.prefs = None,
                PrefsOutcome::None => {}
            }
        }

        // Toplu silme onayı
        if let Some(targets) = self.confirm_bulk_delete.clone() {
            egui::Window::new(format!("{} klip silinsin mi?", targets.len()))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.label("Seçilen klipler diskten kalıcı olarak silinecek.");
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Vazgeç").clicked() {
                            self.confirm_bulk_delete = None;
                        }
                        if ui
                            .button(RichText::new("Sil").color(ACCENT_RED).strong())
                            .clicked()
                        {
                            for c in &targets {
                                let _ = fs::remove_file(&c.file_path);
                                delete_clip_caches(&self.config, &c.id);
                                self.gallery_cache.evict_clip(&c.id);
                            }
                            self.selected_ids.clear();
                            self.selection_mode = false;
                            self.confirm_bulk_delete = None;
                            self.set_toast(format!("{} klip silindi", targets.len()));
                            self.trigger_scan();
                        }
                    });
                });
        }

        self.render_toast(ctx);
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

impl RustRecWinApp {
    fn render_toast(&mut self, ctx: &egui::Context) {
        if let Some((msg, at)) = &self.toast {
            if at.elapsed() > Duration::from_secs(3) {
                self.toast = None;
                return;
            }
            egui::Area::new(egui::Id::new("toast"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -24.0))
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(0x1f, 0x24, 0x30))
                        .stroke(Stroke::new(1.0_f32, ACCENT_TEAL))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(14, 8))
                        .show(ui, |ui| {
                            ui.label(RichText::new(msg).color(Color32::WHITE));
                        });
                });
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
}
