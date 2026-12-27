use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke};
use rustrec_core::updater::{
    is_newer_version, should_auto_check, UpdateManifest, RELEASES_PAGE_URL,
};
use rustrec_core::{
    configure_background_command, default_socket_path, resolve_bundled_binary, AppConfig,
    ClipMetadata, IpcData, IpcRequest, IpcResponse, RecorderState,
};
use rustrec_daemon::client;
use rustrec_media::{
    compute_clips_dir_fingerprint, delete_clip_caches, scan_library, update_clip_metadata,
    ClipsDirFingerprint,
};

use crate::editor::{EditorOutcome, EditorView};
use crate::gallery::{show_gallery, GalleryCache, GalleryEvent};
use crate::preferences::{PreferencesModal, PrefsAction, PrefsOutcome};
use crate::theme::{
    apply_dark_theme, filter_and_sort_clips, format_size, group_game_counts,
    total_library_size_bytes, FilterState, SortOrder, ACCENT_PRIMARY, ACCENT_RED, ACCENT_STAR,
    ACCENT_TEAL, BG_CARD, BG_CARD_HOVER, BG_DECK, BG_DISABLED, BG_STAGE, BORDER_STRONG,
    BORDER_SUBTLE, TEXT_MUTED, TEXT_ON_ACCENT, TEXT_ON_PRIMARY, TEXT_PRIMARY,
};
use crate::updater::{
    fetch_manifest, install_update_and_relaunch, open_url_in_browser, UpdateInstallStage,
    UpdateUiState,
};

#[derive(Clone, PartialEq, Eq)]
struct DaemonStatusInfo {
    state: RecorderState,
    replay_seconds: u32,
    manual_recording: bool,
    manual_started_at: Option<chrono::DateTime<Utc>>,
}

enum BgMsg {
    Status(Option<DaemonStatusInfo>),
    Library(Vec<ClipMetadata>),
    Toast(String),
    UpdateCheckDone {
        result: Result<UpdateManifest, String>,
        manual: bool,
    },
    UpdateProgress {
        done: u64,
        total: u64,
        stage_text: String,
    },
    UpdateInstallResult(Result<(), String>),
}

enum PollerCmd {
    SetPaused(bool),
    SetConfig(AppConfig),
    ForceScan,
    Stop,
}

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const PAUSED_WAIT: Duration = Duration::from_secs(60);

fn spawn_poller(
    ctx: egui::Context,
    socket_path: PathBuf,
    initial_config: AppConfig,
    bg_tx: mpsc::Sender<BgMsg>,
) -> mpsc::Sender<PollerCmd> {
    let (cmd_tx, cmd_rx) = mpsc::channel::<PollerCmd>();
    let _ = thread::Builder::new()
        .name("win-library-poller".to_string())
        .spawn(move || {
            let mut config = initial_config;
            let mut paused = false;
            let mut force_scan = true;
            let mut last_status: Option<Option<DaemonStatusInfo>> = None;
            let mut last_fp: Option<ClipsDirFingerprint> = None;

            loop {
                if !paused {
                    let status = match client::send_request(
                        &socket_path,
                        &IpcRequest::GetStatus,
                        Duration::from_millis(600),
                    ) {
                        Ok(IpcResponse::Ok {
                            data:
                                IpcData::Status {
                                    state,
                                    replay_seconds,
                                    manual_recording,
                                    manual_started_at,
                                    ..
                                },
                        }) => Some(DaemonStatusInfo {
                            state,
                            replay_seconds,
                            manual_recording,
                            manual_started_at,
                        }),
                        _ => None,
                    };
                    if last_status.as_ref() != Some(&status) {
                        last_status = Some(status.clone());
                        if bg_tx.send(BgMsg::Status(status)).is_err() {
                            break;
                        }
                        ctx.request_repaint();
                    }

                    let fp = compute_clips_dir_fingerprint(&config.general.clips_dir);
                    if force_scan || last_fp.as_ref() != Some(&fp) {
                        force_scan = false;
                        if let Ok(clips) = scan_library(&config) {
                            last_fp = Some(fp);
                            if bg_tx.send(BgMsg::Library(clips)).is_err() {
                                break;
                            }
                            ctx.request_repaint();
                        }
                    }
                }

                let wait = if paused { PAUSED_WAIT } else { POLL_INTERVAL };
                let mut should_stop = false;
                let mut wake_now = false;
                match cmd_rx.recv_timeout(wait) {
                    Ok(cmd) => {
                        let mut apply = |c: PollerCmd| match c {
                            PollerCmd::SetPaused(p) => {
                                if paused && !p {
                                    wake_now = true;
                                }
                                paused = p;
                            }
                            PollerCmd::SetConfig(cfg) => {
                                config = cfg;
                                last_fp = None;
                                wake_now = true;
                            }
                            PollerCmd::ForceScan => {
                                force_scan = true;
                                wake_now = true;
                            }
                            PollerCmd::Stop => {
                                should_stop = true;
                            }
                        };
                        apply(cmd);
                        while let Ok(next) = cmd_rx.try_recv() {
                            apply(next);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                if should_stop {
                    break;
                }
                if wake_now {
                    continue;
                }
            }
        });
    cmd_tx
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
    pinned_unfavorited_ids: HashSet<String>,
    focused_index: Option<usize>,
    daemon_state: Option<DaemonStatusInfo>,
    gallery_cache: GalleryCache,
    editor: Option<EditorView>,
    prefs: Option<PreferencesModal>,
    confirm_bulk_delete: Option<Vec<ClipMetadata>>,
    update_state: UpdateUiState,
    update_banner_dismissed: bool,
    toast: Option<(String, Instant)>,
    egui_ctx: egui::Context,
    bg_rx: mpsc::Receiver<BgMsg>,
    bg_tx: mpsc::Sender<BgMsg>,
    poller_tx: mpsc::Sender<PollerCmd>,
    poller_paused: bool,
    pending_scan_after_editor: bool,
}

impl Drop for RustRecWinApp {
    fn drop(&mut self) {
        let _ = self.poller_tx.send(PollerCmd::Stop);
        #[cfg(windows)]
        rustrec_daemon::hud_windows::shutdown();
    }
}

impl RustRecWinApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_dark_theme(&cc.egui_ctx);

        let config_path = AppConfig::default_path()
            .unwrap_or_else(|_| PathBuf::from("rustrec-config.toml"));
        let config = AppConfig::load_or_create(&config_path).unwrap_or_default();
        let socket_path = default_socket_path();
        let (bg_tx, bg_rx) = mpsc::channel();
        let poller_tx = spawn_poller(
            cc.egui_ctx.clone(),
            socket_path.clone(),
            config.clone(),
            bg_tx.clone(),
        );

        let mut app = Self {
            config_path,
            socket_path,
            config,
            clips: Vec::new(),
            visible_clips: Vec::new(),
            filter: FilterState::default(),
            selection_mode: false,
            selected_ids: HashSet::new(),
            pinned_unfavorited_ids: HashSet::new(),
            focused_index: None,
            daemon_state: None,
            gallery_cache: GalleryCache::default(),
            editor: None,
            prefs: None,
            confirm_bulk_delete: None,
            update_state: UpdateUiState::default(),
            update_banner_dismissed: false,
            toast: None,
            egui_ctx: cc.egui_ctx.clone(),
            bg_rx,
            bg_tx,
            poller_tx,
            poller_paused: false,
            pending_scan_after_editor: false,
        };
        if should_auto_check(&app.config.updates, Utc::now().timestamp()) {
            app.start_update_check(false);
        }
        app
    }

    fn start_update_check(&mut self, manual: bool) {
        if self.update_state.checking || self.update_state.downloading {
            return;
        }
        self.update_state.checking = true;
        self.update_state.error = None;
        self.update_state.up_to_date = false;
        let tx = self.bg_tx.clone();
        let ctx = self.egui_ctx.clone();
        thread::spawn(move || {
            let result = fetch_manifest();
            let _ = tx.send(BgMsg::UpdateCheckDone { result, manual });
            ctx.request_repaint();
        });
    }

    fn start_update_install(&mut self) {
        let Some(manifest) = self.update_state.available.clone() else {
            return;
        };
        if self.update_state.downloading {
            return;
        }
        self.update_state.downloading = true;
        self.update_state.error = None;
        self.update_state.progress = Some((0, 0));
        self.update_state.stage_text = "İndirme başlatılıyor…".to_string();
        let sock = self.socket_path.clone();
        let tx = self.bg_tx.clone();
        let ctx = self.egui_ctx.clone();
        thread::spawn(move || {
            let res = install_update_and_relaunch(&manifest, &sock, |stage| {
                let (done, total, stage_text) = match stage {
                    UpdateInstallStage::Downloading(d, t) => {
                        let txt = if t > 0 {
                            format!(
                                "İndiriliyor… {:.1} / {:.1} MB",
                                d as f64 / (1024.0 * 1024.0),
                                t as f64 / (1024.0 * 1024.0)
                            )
                        } else {
                            format!("İndiriliyor… {:.1} MB", d as f64 / (1024.0 * 1024.0))
                        };
                        (d, t, txt)
                    }
                    UpdateInstallStage::Verifying => (1, 1, "SHA-256 doğrulanıyor…".to_string()),
                    UpdateInstallStage::Extracting => {
                        (1, 1, "Güncelleme dosyaları çıkarılıyor…".to_string())
                    }
                    UpdateInstallStage::StoppingDaemon => {
                        (1, 1, "Arka plan servisi kapatılıyor…".to_string())
                    }
                    UpdateInstallStage::Replacing => {
                        (1, 1, "Dosyalar güncelleniyor ve yeniden başlatılıyor…".to_string())
                    }
                };
                let _ = tx.send(BgMsg::UpdateProgress {
                    done,
                    total,
                    stage_text,
                });
                ctx.request_repaint();
            });
            let _ = tx.send(BgMsg::UpdateInstallResult(res));
            ctx.request_repaint();
        });
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
        self.egui_ctx.request_repaint();
    }

    fn sync_poller_paused(&mut self, paused: bool) {
        if self.poller_paused != paused {
            self.poller_paused = paused;
            let _ = self.poller_tx.send(PollerCmd::SetPaused(paused));
        }
    }

    fn request_scan(&mut self) {
        if self.editor.is_some() {
            self.pending_scan_after_editor = true;
        } else {
            let _ = self.poller_tx.send(PollerCmd::ForceScan);
        }
    }

    fn refilter(&mut self) {
        if self.filter.favorites_only && !self.pinned_unfavorited_ids.is_empty() {
            let eligible: Vec<ClipMetadata> = self
                .clips
                .iter()
                .filter(|c| c.favorite || self.pinned_unfavorited_ids.contains(&c.id))
                .cloned()
                .collect();
            let relaxed = FilterState {
                favorites_only: false,
                ..self.filter.clone()
            };
            self.visible_clips = filter_and_sort_clips(&eligible, &relaxed);
        } else {
            self.visible_clips = filter_and_sort_clips(&self.clips, &self.filter);
        }
    }

    fn send_toggle_manual_record(&self, was_recording: bool) {
        let sock = self.socket_path.clone();
        let tx = self.bg_tx.clone();
        let ctx = self.egui_ctx.clone();
        let poller_tx = self.poller_tx.clone();
        thread::spawn(move || {
            if !was_recording {
                let alive =
                    client::send_request(&sock, &IpcRequest::Ping, Duration::from_millis(300))
                        .is_ok();
                if !alive {
                    let bin = resolve_bundled_binary("rustrec");
                    let mut cmd = Command::new(&bin);
                    configure_background_command(&mut cmd);
                    if let Err(e) = cmd.arg("daemon").spawn() {
                        let _ = tx.send(BgMsg::Toast(format!("Servis başlatılamadı: {e}")));
                        ctx.request_repaint();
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
            match client::toggle_manual_record(&sock, Duration::from_secs(20)) {
                Ok(IpcResponse::Ok { .. }) => {
                    let _ = poller_tx.send(PollerCmd::ForceScan);
                    let msg = if was_recording {
                        "Uzun kayıt durduruldu"
                    } else {
                        "Uzun kayıt başlatıldı"
                    };
                    let _ = tx.send(BgMsg::Toast(msg.into()));
                    ctx.request_repaint();
                }
                Ok(IpcResponse::Error { message }) => {
                    let _ = tx.send(BgMsg::Toast(format!("Hata: {message}")));
                    ctx.request_repaint();
                }
                Err(e) => {
                    let _ = tx.send(BgMsg::Toast(format!("Servis hatası: {e}")));
                    ctx.request_repaint();
                }
            }
        });
    }

    fn send_daemon_action(&self, req: IpcRequest, spawn_if_offline: bool) {
        let sock = self.socket_path.clone();
        let tx = self.bg_tx.clone();
        let ctx = self.egui_ctx.clone();
        let poller_tx = self.poller_tx.clone();
        thread::spawn(move || {
            if spawn_if_offline {
                let alive =
                    client::send_request(&sock, &IpcRequest::Ping, Duration::from_millis(300))
                        .is_ok();
                if !alive {
                    let bin = resolve_bundled_binary("rustrec");
                    let mut cmd = Command::new(&bin);
                    configure_background_command(&mut cmd);
                    if let Err(e) = cmd.arg("daemon").spawn() {
                        let _ = tx.send(BgMsg::Toast(format!("Servis başlatılamadı: {e}")));
                        ctx.request_repaint();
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
                    let _ = poller_tx.send(PollerCmd::ForceScan);
                    let _ = tx.send(BgMsg::Toast("Klip kaydedildi".into()));
                    ctx.request_repaint();
                }
                Ok(IpcResponse::Error { message }) => {
                    let _ = tx.send(BgMsg::Toast(format!("Hata: {message}")));
                    ctx.request_repaint();
                }
                Err(e) => {
                    let _ = tx.send(BgMsg::Toast(format!("Servis hatası: {e}")));
                    ctx.request_repaint();
                }
                _ => {
                    let _ = poller_tx.send(PollerCmd::ForceScan);
                }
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
                    self.pinned_unfavorited_ids.retain(|id| ids.contains(id));
                    self.clips = clips;
                    self.refilter();
                }
                BgMsg::Toast(t) => {
                    self.set_toast(t);
                    self.request_scan();
                }
                BgMsg::UpdateCheckDone { result, manual } => {
                    self.update_state.checking = false;
                    match result {
                        Ok(manifest) => {
                            self.config.updates.last_checked_epoch_secs =
                                Some(Utc::now().timestamp());
                            let _ = self.config.save_to(&self.config_path);
                            if is_newer_version(env!("CARGO_PKG_VERSION"), &manifest.version) {
                                let ver_clean = manifest.version.trim_start_matches('v').to_string();
                                let skipped = self
                                    .config
                                    .updates
                                    .skipped_version
                                    .as_deref()
                                    .is_some_and(|s| s.trim_start_matches('v') == ver_clean);
                                self.update_state.available = Some(manifest);
                                self.update_state.up_to_date = false;
                                self.update_state.error = None;
                                if manual || !skipped {
                                    self.update_banner_dismissed = false;
                                } else {
                                    self.update_banner_dismissed = true;
                                }
                            } else {
                                self.update_state.available = None;
                                self.update_state.up_to_date = true;
                                self.update_state.error = None;
                                if manual {
                                    self.set_toast("Güncel sürümü kullanıyorsunuz");
                                }
                            }
                        }
                        Err(err) => {
                            self.update_state.error = Some(err.clone());
                            if manual {
                                self.set_toast(format!("Güncelleme denetimi başarısız: {err}"));
                            }
                        }
                    }
                }
                BgMsg::UpdateProgress {
                    done,
                    total,
                    stage_text,
                } => {
                    self.update_state.progress = Some((done, total));
                    self.update_state.stage_text = stage_text;
                }
                BgMsg::UpdateInstallResult(res) => {
                    self.update_state.downloading = false;
                    self.update_state.progress = None;
                    match res {
                        Ok(()) => {
                            std::process::exit(0);
                        }
                        Err(err) => {
                            self.update_state.error = Some(err.clone());
                            self.set_toast(format!("Güncelleme başarısız: {err}"));
                        }
                    }
                }
            }
        }
    }
}

impl eframe::App for RustRecWinApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_bg();
        self.sync_poller_paused(self.editor.is_some());

        // Düzenleyici aktifse tüm ekranı düzenleyiciye ver (sıfır arka plan yoklama)
        if let Some(editor) = self.editor.as_mut() {
            match editor.show(ctx) {
                EditorOutcome::Close => {
                    self.editor = None;
                    let force = std::mem::take(&mut self.pending_scan_after_editor);
                    self.sync_poller_paused(false);
                    if force {
                        let _ = self.poller_tx.send(PollerCmd::ForceScan);
                    }
                }
                EditorOutcome::ClipUpdated => {
                    self.set_toast("Klip bilgileri güncellendi");
                    self.pending_scan_after_editor = true;
                }
                EditorOutcome::ClipExported(msg) => {
                    self.set_toast(msg);
                    self.pending_scan_after_editor = true;
                }
                EditorOutcome::ClipDeleted(id) => {
                    self.gallery_cache.evict_clip(&id);
                    self.selected_ids.remove(&id);
                    self.editor = None;
                    self.pending_scan_after_editor = false;
                    self.sync_poller_paused(false);
                    let _ = self.poller_tx.send(PollerCmd::ForceScan);
                    self.set_toast("Klip silindi");
                }
                EditorOutcome::Toast(msg) => {
                    self.set_toast(msg);
                }
                EditorOutcome::None => {}
            }
            self.render_toast(ctx);
            return;
        }

        let (dot_color, status_text, is_rec, daemon_error, is_manual, manual_started_at) =
            match &self.daemon_state {
                Some(info) => {
                    let (dc, st, rec, err) = match &info.state {
                        RecorderState::Recording { .. } => (
                            ACCENT_RED,
                            format!("Kayıt · {} sn", info.replay_seconds),
                            true,
                            None,
                        ),
                        RecorderState::Starting => {
                            (ACCENT_STAR, "Başlatılıyor…".to_string(), false, None)
                        }
                        RecorderState::Error { message } => (
                            ACCENT_RED,
                            "Hata".to_string(),
                            false,
                            Some(message.clone()),
                        ),
                        RecorderState::Stopped => {
                            (ACCENT_TEAL, "Hazır".to_string(), false, None)
                        }
                    };
                    (dc, st, rec, err, info.manual_recording, info.manual_started_at)
                }
                None => (TEXT_MUTED, "Servis kapalı".to_string(), false, None, false, None),
            };
        if is_manual {
            ctx.request_repaint_after(Duration::from_secs(1));
        }

        // Üst kompakt araç çubuğu (sol yan çubuk yok)
        egui::TopBottomPanel::top("top_bar")
            .frame(
                egui::Frame::NONE
                    .fill(BG_DECK)
                    .inner_margin(Margin::symmetric(12, 10))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    // Marka
                    let (logo_rect, _) =
                        ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter()
                        .circle_filled(logo_rect.center(), 4.5, ACCENT_TEAL);
                    ui.label(
                        RichText::new("RustRec")
                            .size(15.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );

                    ui.add_space(4.0);

                    // Durum rozeti (kısa, araç çubuğunu taşırmaz)
                    let pill_bg = if is_rec {
                        Color32::from_rgba_unmultiplied(0xef, 0x44, 0x44, 0x26)
                    } else if daemon_error.is_some() {
                        Color32::from_rgba_unmultiplied(0xef, 0x44, 0x44, 0x22)
                    } else {
                        BG_CARD
                    };
                    let pill_border = if is_rec || daemon_error.is_some() {
                        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(0xef, 0x44, 0x44, 0x90))
                    } else {
                        Stroke::new(1.0_f32, BORDER_SUBTLE)
                    };
                    egui::Frame::NONE
                        .fill(pill_bg)
                        .stroke(pill_border)
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(Margin::symmetric(10, 4))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let (dot_rect, _) = ui
                                    .allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                                ui.painter().circle_filled(dot_rect.center(), 3.5, dot_color);
                                ui.label(
                                    RichText::new(&status_text)
                                        .size(12.0)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                            });
                        });

                    ui.add_space(4.0);

                    let toggle_btn = egui::Button::new(
                        RichText::new(if is_rec { "Durdur" } else { "Başlat" })
                            .color(TEXT_PRIMARY)
                            .strong(),
                    )
                    .fill(if is_rec { BG_CARD_HOVER } else { BG_CARD })
                    .stroke(Stroke::new(1.0_f32, BORDER_STRONG));
                    if ui.add(toggle_btn).clicked() {
                        if is_rec {
                            self.send_daemon_action(IpcRequest::StopReplay, false);
                        } else {
                            self.send_daemon_action(IpcRequest::StartReplay, true);
                        }
                    }

                    let save_btn = egui::Button::new(
                        RichText::new("Klip Al")
                            .strong()
                            .color(if is_rec { TEXT_ON_ACCENT } else { TEXT_MUTED }),
                    )
                    .fill(if is_rec { ACCENT_TEAL } else { BG_DISABLED })
                    .stroke(if is_rec {
                        Stroke::NONE
                    } else {
                        Stroke::new(1.0_f32, BORDER_SUBTLE)
                    });
                    if ui.add_enabled(is_rec, save_btn).clicked() {
                        self.send_daemon_action(IpcRequest::SaveClip { seconds: None }, false);
                    }

                    let manual_btn_label = if is_manual {
                        let elapsed_secs = manual_started_at
                            .map(|st| (Utc::now() - st).num_seconds().max(0) as u64)
                            .unwrap_or(0);
                        let mm = elapsed_secs / 60;
                        let ss = elapsed_secs % 60;
                        format!("   Kaydı Bitir · {mm:02}:{ss:02}")
                    } else {
                        "Uzun Kayıt".to_string()
                    };
                    let manual_btn = egui::Button::new(
                        RichText::new(&manual_btn_label)
                            .strong()
                            .color(TEXT_PRIMARY),
                    )
                    .fill(if is_manual {
                        Color32::from_rgba_unmultiplied(0xe0, 0x4f, 0x4f, 0x26)
                    } else {
                        BG_CARD
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if is_manual {
                            ACCENT_RED
                        } else {
                            BORDER_STRONG
                        },
                    ));
                    if is_manual {
                        let resp = ui.add(manual_btn);
                        let dot_pos = egui::pos2(resp.rect.left() + 13.0, resp.rect.center().y);
                        if resp.rect.width() > 30.0 {
                            ui.painter().circle_filled(dot_pos, 3.0, ACCENT_RED);
                        }
                        if resp.on_hover_text("Uzun kaydı durdur ve kütüphaneye kaydet").clicked() {
                            self.send_toggle_manual_record(true);
                        }
                    } else if ui
                        .add(manual_btn)
                        .on_hover_text("Tam oturum (uzun) video kaydını başlat")
                        .clicked()
                    {
                        self.send_toggle_manual_record(false);
                    }

                    ui.separator();

                    // Oyun / Favori filtresi
                    let games = group_game_counts(&self.clips);
                    let fav_count = self.clips.iter().filter(|c| c.favorite).count();
                    let total_count = self.clips.len();
                    let cur_game = if self.filter.favorites_only {
                        format!("★ Favoriler ({fav_count})")
                    } else if let Some(ref g) = self.filter.selected_game {
                        g.clone()
                    } else {
                        format!("Tüm Oyunlar ({total_count})")
                    };
                    egui::ComboBox::from_id_salt("game_dd")
                        .width(126.0)
                        .selected_text(cur_game)
                        .show_ui(ui, |ui| {
                            let all_sel =
                                self.filter.selected_game.is_none() && !self.filter.favorites_only;
                            if ui
                                .selectable_label(all_sel, format!("Tüm Oyunlar ({total_count})"))
                                .clicked()
                            {
                                self.filter.selected_game = None;
                                self.filter.favorites_only = false;
                                self.pinned_unfavorited_ids.clear();
                                self.refilter();
                            }
                            let fav_sel =
                                self.filter.selected_game.is_none() && self.filter.favorites_only;
                            if ui
                                .selectable_label(fav_sel, format!("★ Favoriler ({fav_count})"))
                                .clicked()
                            {
                                self.filter.selected_game = None;
                                self.filter.favorites_only = true;
                                self.refilter();
                            }
                            for (g, cnt) in games {
                                let sel = !self.filter.favorites_only
                                    && self.filter.selected_game.as_deref() == Some(g.as_str());
                                if ui.selectable_label(sel, format!("{g} ({cnt})")).clicked() {
                                    self.filter.selected_game = Some(g);
                                    self.filter.favorites_only = false;
                                    self.pinned_unfavorited_ids.clear();
                                    self.refilter();
                                }
                            }
                        });

                    // Arama (dar pencerelerde sağdaki kontrollerle çakışmaması için esnek genişlik)
                    let search_w = (ui.available_width() - 230.0).clamp(76.0, 170.0);
                    let search_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.filter.query)
                            .hint_text(RichText::new("Oyun, klip veya etiket ara…").color(TEXT_MUTED))
                            .desired_width(search_w),
                    );
                    if search_resp.changed() {
                        self.refilter();
                    }

                    // Sıralama
                    egui::ComboBox::from_id_salt("sort_dd")
                        .width(84.0)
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

                    let sel_active = self.selection_mode;
                    let sel_btn = egui::Button::new(
                        RichText::new("Seç").color(if sel_active {
                            ACCENT_TEAL
                        } else {
                            TEXT_PRIMARY
                        }),
                    )
                    .fill(if sel_active {
                        Color32::from_rgba_unmultiplied(0x2d, 0xd4, 0xbf, 0x22)
                    } else {
                        BG_CARD
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if sel_active { ACCENT_TEAL } else { BORDER_SUBTLE },
                    ));
                    if ui.add(sel_btn).clicked() {
                        self.selection_mode = !self.selection_mode;
                        if !self.selection_mode {
                            self.selected_ids.clear();
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let prefs_btn = egui::Button::new(
                            RichText::new("Ayarlar").color(TEXT_PRIMARY).strong(),
                        )
                        .fill(BG_CARD)
                        .stroke(Stroke::new(1.0_f32, BORDER_STRONG));
                        if ui.add(prefs_btn).clicked() {
                            self.prefs = Some(PreferencesModal::new(self.config.clone()));
                        }
                        if ui.available_width() >= 145.0 {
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
                        }
                    });
                });
            });

        // Hata bandı (uzun daemon hataları araç çubuğunu bozmadan aşağıda sarılır)
        if let Some(err_msg) = daemon_error {
            egui::TopBottomPanel::top("error_banner")
                .frame(
                    egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(0xef, 0x44, 0x44, 0x24))
                        .inner_margin(Margin::symmetric(16, 8))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(0xef, 0x44, 0x44, 0x80))),
                )
                .show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Kayıt hatası:")
                                .strong()
                                .color(Color32::from_rgb(0xfc, 0xa5, 0xa5)),
                        );
                        ui.label(
                            RichText::new(err_msg)
                                .size(12.0)
                                .color(TEXT_PRIMARY),
                        );
                    });
                });
        }

        // Güncelleme bildirimi şeridi
        let show_update_banner = self.update_state.available.is_some()
            && !self.update_banner_dismissed;
        if show_update_banner {
            if let Some(manifest) = self.update_state.available.clone() {
                let ver = manifest.version.trim_start_matches('v').to_string();
                let mut trigger_install = false;
                let mut trigger_skip = false;
                let mut trigger_dismiss = false;
                let mut trigger_open = false;

                egui::TopBottomPanel::top("update_banner")
                    .frame(
                        egui::Frame::NONE
                            .fill(Color32::from_rgba_unmultiplied(0x35, 0x84, 0xe4, 0x22))
                            .inner_margin(Margin::symmetric(16, 8))
                            .stroke(Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(0x35, 0x84, 0xe4, 0x88),
                            )),
                    )
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("Yeni sürüm hazır: v{ver}"))
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            if self.update_state.downloading {
                                let frac = match self.update_state.progress {
                                    Some((d, t)) if t > 0 => (d as f32 / t as f32).clamp(0.0, 1.0),
                                    _ => 0.0,
                                };
                                ui.add(
                                    egui::ProgressBar::new(frac)
                                        .desired_width(220.0)
                                        .text(&self.update_state.stage_text),
                                );
                            } else {
                                if manifest.windows_x64.is_some() {
                                    let btn = egui::Button::new(
                                        RichText::new("İndir ve Güncelle")
                                            .strong()
                                            .color(TEXT_ON_PRIMARY),
                                    )
                                    .fill(ACCENT_PRIMARY)
                                    .stroke(Stroke::NONE);
                                    if ui.add(btn).clicked() {
                                        trigger_install = true;
                                    }
                                } else if ui.button("GitHub'da Gör").clicked() {
                                    trigger_open = true;
                                }
                                if ui.button("Bu Sürümü Atla").clicked() {
                                    trigger_skip = true;
                                }
                                if ui.button("Sonra").clicked() {
                                    trigger_dismiss = true;
                                }
                            }
                        });
                    });

                if trigger_install {
                    self.start_update_install();
                } else if trigger_open {
                    open_url_in_browser(
                        manifest.release_url.as_deref().unwrap_or(RELEASES_PAGE_URL),
                    );
                } else if trigger_skip {
                    self.config.updates.skipped_version = Some(ver);
                    let _ = self.config.save_to(&self.config_path);
                    self.update_banner_dismissed = true;
                } else if trigger_dismiss {
                    self.update_banner_dismissed = true;
                }
            }
        }

        // Toplu seçim çubuğu
        if !self.selected_ids.is_empty() {
            egui::TopBottomPanel::top("bulk_bar")
                .frame(
                    egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(0x2d, 0xd4, 0xbf, 0x1e))
                        .inner_margin(Margin::symmetric(16, 7))
                        .stroke(Stroke::new(1.0_f32, ACCENT_TEAL)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("{} klip seçildi", self.selected_ids.len()))
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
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
                            self.request_scan();
                        }
                        if ui
                            .button(RichText::new("Seçilenleri Sil").color(ACCENT_RED).strong())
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
                    .inner_margin(Margin::symmetric(18, 14)),
            )
            .show(ctx, |ui| {
                if let Some(ev) = show_gallery(
                    ui,
                    ctx,
                    &self.visible_clips,
                    &self.config,
                    self.filter.sort,
                    is_rec,
                    self.selection_mode,
                    &self.selected_ids,
                    &mut self.focused_index,
                    &mut self.gallery_cache,
                ) {
                    match ev {
                        GalleryEvent::OpenClip(clip) => {
                            self.editor = Some(EditorView::new(clip, self.config.clone()));
                            self.sync_poller_paused(true);
                        }
                        GalleryEvent::ToggleFavorite(mut clip) => {
                            clip.favorite = !clip.favorite;
                            if update_clip_metadata(&clip, &self.config).is_ok() {
                                if let Some(item) =
                                    self.clips.iter_mut().find(|c| c.id == clip.id)
                                {
                                    item.favorite = clip.favorite;
                                }
                                if let Some(item) =
                                    self.visible_clips.iter_mut().find(|c| c.id == clip.id)
                                {
                                    item.favorite = clip.favorite;
                                }
                                if self.filter.favorites_only {
                                    if clip.favorite {
                                        self.pinned_unfavorited_ids.remove(&clip.id);
                                    } else {
                                        self.pinned_unfavorited_ids.insert(clip.id);
                                    }
                                }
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
                        GalleryEvent::StartReplay => {
                            self.send_daemon_action(IpcRequest::StartReplay, true);
                        }
                    }
                }
            });

        // Ayarlar penceresi
        if let Some(prefs) = self.prefs.as_mut() {
            let (outcome, action) = prefs.show(ctx, &self.config_path, &self.update_state);
            match action {
                PrefsAction::CheckUpdates => self.start_update_check(true),
                PrefsAction::InstallUpdate => self.start_update_install(),
                PrefsAction::OpenReleases => {
                    let url = self
                        .update_state
                        .available
                        .as_ref()
                        .and_then(|m| m.release_url.as_deref())
                        .unwrap_or(RELEASES_PAGE_URL);
                    open_url_in_browser(url);
                }
                PrefsAction::None => {}
            }
            match outcome {
                PrefsOutcome::Saved(mut cfg) => {
                    if let Some(ts) = self.config.updates.last_checked_epoch_secs {
                        cfg.updates.last_checked_epoch_secs = Some(ts);
                    }
                    match cfg.save_to(&self.config_path) {
                        Ok(()) => {
                            self.config = cfg.clone();
                            let _ = self.poller_tx.send(PollerCmd::SetConfig(cfg));
                            self.prefs = None;
                            self.send_daemon_action(IpcRequest::ReloadConfig, false);
                            self.set_toast("Ayarlar kaydedildi");
                            self.request_scan();
                        }
                        Err(err) => {
                            self.set_toast(format!("Ayarlar kaydedilemedi: {err}"));
                        }
                    }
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
                    ui.label(
                        RichText::new("Seçilen klipler diskten kalıcı olarak silinecek.")
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Vazgeç").clicked() {
                            self.confirm_bulk_delete = None;
                        }
                        let del_btn = egui::Button::new(
                            RichText::new("Sil").color(Color32::WHITE).strong(),
                        )
                        .fill(ACCENT_RED);
                        if ui.add(del_btn).clicked() {
                            let mut deleted = 0usize;
                            let mut failed = 0usize;
                            for c in &targets {
                                let removed = match fs::remove_file(&c.file_path) {
                                    Ok(()) => true,
                                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                                    Err(_) => false,
                                };
                                if removed {
                                    delete_clip_caches(&self.config, &c.id);
                                    self.gallery_cache.evict_clip(&c.id);
                                    self.pinned_unfavorited_ids.remove(&c.id);
                                    deleted += 1;
                                } else {
                                    failed += 1;
                                }
                            }
                            self.selected_ids.clear();
                            self.selection_mode = false;
                            self.confirm_bulk_delete = None;
                            if failed == 0 {
                                self.set_toast(format!("{deleted} klip silindi"));
                            } else {
                                self.set_toast(format!(
                                    "{deleted} klip silindi, {failed} klip silinemedi (dosya kullanımda olabilir)"
                                ));
                            }
                            self.request_scan();
                        }
                    });
                });
        }

        self.render_toast(ctx);
    }
}

impl RustRecWinApp {
    fn render_toast(&mut self, ctx: &egui::Context) {
        if let Some((msg, at)) = &self.toast {
            let elapsed = at.elapsed();
            if elapsed > Duration::from_secs(3) {
                self.toast = None;
                return;
            }
            egui::Area::new(egui::Id::new("toast"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -24.0))
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(BG_CARD_HOVER)
                        .stroke(Stroke::new(1.0_f32, ACCENT_TEAL))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(16, 10))
                        .show(ui, |ui| {
                            ui.label(RichText::new(msg).color(TEXT_PRIMARY).strong());
                        });
                });
            let remaining = Duration::from_secs(3).saturating_sub(elapsed);
            ctx.request_repaint_after(remaining.max(Duration::from_millis(16)));
        }
    }
}
