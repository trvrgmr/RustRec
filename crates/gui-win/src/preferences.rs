use std::path::Path;
use std::thread;
use std::time::Duration;

use eframe::egui::{self, Color32, CornerRadius, Margin, Pos2, Rect, RichText, Stroke, Vec2};
use rustrec_core::updater::RELEASES_PAGE_URL;
use rustrec_core::{
    normalize_app_match_key, parse_app_list, AppConfig, CaptureTarget, ContainerFormat,
    DesktopAudioMode, GameAliasRule, HudPosition, HudSize, QualityPreset, ReplayStorage,
    Resolution, VideoCodec,
};
use rustrec_daemon::notify;
use rustrec_recorder::discover::{self, AudioDeviceInfo, MonitorInfo};
use rustrec_recorder::MicLevelMonitor;

use crate::startup;
use crate::theme::{
    keycap_badge, segmented_pill_row, setting_row, settings_card, settings_section_label,
    settings_tab_banner, tab_pill_button, toggle_switch, ACCENT_PRIMARY, ACCENT_RED, ACCENT_STAR,
    ACCENT_TEAL, BG_CARD_HOVER, BG_INPUT, BG_PANEL, BORDER_STRONG, BORDER_SUBTLE, TEXT_MUTED,
    TEXT_ON_PRIMARY, TEXT_PRIMARY,
};
use crate::updater::UpdateUiState;

pub enum PrefsOutcome {
    None,
    Saved(AppConfig),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefsAction {
    None,
    CheckUpdates,
    InstallUpdate,
    OpenReleases,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrefsTab {
    Recording,
    Audio,
    Hotkeys,
    NotifyExport,
    StorageAdvanced,
    Updates,
}

impl PrefsTab {
    const ALL: [Self; 6] = [
        Self::Recording,
        Self::Audio,
        Self::Hotkeys,
        Self::NotifyExport,
        Self::StorageAdvanced,
        Self::Updates,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Recording => "Kayıt",
            Self::Audio => "Ses",
            Self::Hotkeys => "Kısayollar",
            Self::NotifyExport => "Bildirim ve Dışa Aktarım",
            Self::StorageAdvanced => "Depolama ve Gelişmiş",
            Self::Updates => "Güncelleme",
        }
    }
}

pub struct PreferencesModal {
    draft: AppConfig,
    active_tab: PrefsTab,
    monitors: Vec<MonitorInfo>,
    audio_devices: Vec<AudioDeviceInfo>,
    audio_apps: Vec<String>,
    desktop_apps_text: String,
    app_track_apps_text: String,
    capturing_save_key: bool,
    capturing_toggle_key: bool,
    capturing_mic_mute_key: bool,
    capturing_manual_key: bool,
    capturing_ptt_key: bool,
    mic_monitor: Option<MicLevelMonitor>,
    mic_monitor_source: Option<String>,
    new_alias_pattern: String,
    new_alias_display_name: String,
    windows_startup: bool,
    error: Option<String>,
}

impl Drop for PreferencesModal {
    fn drop(&mut self) {
        self.stop_mic_monitor();
    }
}

impl PreferencesModal {
    pub fn new(current: AppConfig) -> Self {
        let monitors = discover::list_monitors().unwrap_or_default();
        let audio_devices = discover::list_audio_devices().unwrap_or_default();
        let audio_apps = discover::list_application_audio().unwrap_or_default();
        let desktop_apps_text = current.audio.desktop_apps.join(", ");
        let app_track_apps_text = current.audio.app_track.apps.join(", ");
        Self {
            draft: current,
            active_tab: PrefsTab::Recording,
            monitors,
            audio_devices,
            audio_apps,
            desktop_apps_text,
            app_track_apps_text,
            capturing_save_key: false,
            capturing_toggle_key: false,
            capturing_mic_mute_key: false,
            capturing_manual_key: false,
            capturing_ptt_key: false,
            mic_monitor: None,
            mic_monitor_source: None,
            new_alias_pattern: String::new(),
            new_alias_display_name: String::new(),
            windows_startup: startup::is_windows_startup_enabled(),
            error: None,
        }
    }

    fn stop_mic_monitor(&mut self) {
        if let Some(mut mon) = self.mic_monitor.take() {
            mon.stop();
        }
        self.mic_monitor_source = None;
    }

    fn clear_key_captures(&mut self) {
        self.capturing_save_key = false;
        self.capturing_toggle_key = false;
        self.capturing_mic_mute_key = false;
        self.capturing_manual_key = false;
        self.capturing_ptt_key = false;
    }

    fn toggle_app_in_text(text: &mut String, app_name: &str) {
        let mut list = parse_app_list(text);
        let key = normalize_app_match_key(app_name);
        if let Some(pos) = list.iter().position(|x| normalize_app_match_key(x) == key) {
            list.remove(pos);
        } else {
            list.push(app_name.to_string());
        }
        *text = list.join(", ");
    }

    fn app_chip_button(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
        let btn = egui::Button::new(
            RichText::new(label)
                .size(11.5)
                .strong()
                .color(if selected {
                    TEXT_ON_PRIMARY
                } else {
                    TEXT_PRIMARY
                }),
        )
        .fill(if selected {
            ACCENT_PRIMARY
        } else {
            BG_INPUT
        })
        .stroke(Stroke::new(
            1.0_f32,
            if selected {
                ACCENT_PRIMARY
            } else {
                BORDER_STRONG
            },
        ))
        .corner_radius(CornerRadius::same(14));
        ui.add(btn)
    }

    fn audio_device_label(&self, source_id: &str, is_input: bool) -> String {
        if let Some(dev) = self
            .audio_devices
            .iter()
            .find(|d| d.is_input == is_input && d.id == source_id)
        {
            return dev.description.clone();
        }
        if source_id.trim().is_empty()
            || source_id == "default_output"
            || source_id == "default_input"
        {
            return if is_input {
                "Varsayılan Mikrofon".to_string()
            } else {
                "Varsayılan Masaüstü / Oyun Sesi (Loopback)".to_string()
            };
        }
        source_id.to_string()
    }

    fn capture_hotkey(ctx: &egui::Context) -> Option<Result<String, ()>> {
        let mut out = None;
        ctx.input(|i| {
            if i.key_pressed(egui::Key::Escape) {
                out = Some(Err(()));
                return;
            }
            for ev in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = ev
                {
                    let key_name = match key {
                        egui::Key::F1 => "F1",
                        egui::Key::F2 => "F2",
                        egui::Key::F3 => "F3",
                        egui::Key::F4 => "F4",
                        egui::Key::F5 => "F5",
                        egui::Key::F6 => "F6",
                        egui::Key::F7 => "F7",
                        egui::Key::F8 => "F8",
                        egui::Key::F9 => "F9",
                        egui::Key::F10 => "F10",
                        egui::Key::F11 => "F11",
                        egui::Key::F12 => "F12",
                        egui::Key::Insert => "Insert",
                        egui::Key::Delete => "Delete",
                        egui::Key::Home => "Home",
                        egui::Key::End => "End",
                        egui::Key::PageUp => "Page_Up",
                        egui::Key::PageDown => "Page_Down",
                        other => {
                            let name = other.name();
                            if name.len() == 1
                                && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
                            {
                                name
                            } else {
                                continue;
                            }
                        }
                    };
                    let mut parts = Vec::new();
                    if modifiers.ctrl {
                        parts.push("Ctrl");
                    }
                    if modifiers.alt {
                        parts.push("Alt");
                    }
                    if modifiers.shift {
                        parts.push("Shift");
                    }
                    if modifiers.mac_cmd {
                        parts.push("Super");
                    }
                    parts.push(key_name);
                    out = Some(Ok(parts.join("+")));
                    break;
                }
            }
        });
        out
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        config_path: &Path,
        update_state: &UpdateUiState,
    ) -> (PrefsOutcome, PrefsAction) {
        let mut outcome = PrefsOutcome::None;
        let mut action = PrefsAction::None;

        if self.capturing_save_key {
            if let Some(res) = Self::capture_hotkey(ctx) {
                self.capturing_save_key = false;
                if let Ok(k) = res {
                    self.draft.hotkeys.save_clip = k;
                }
            }
        } else if self.capturing_toggle_key {
            if let Some(res) = Self::capture_hotkey(ctx) {
                self.capturing_toggle_key = false;
                if let Ok(k) = res {
                    self.draft.hotkeys.toggle_replay = k;
                }
            }
        } else if self.capturing_mic_mute_key {
            if let Some(res) = Self::capture_hotkey(ctx) {
                self.capturing_mic_mute_key = false;
                if let Ok(k) = res {
                    self.draft.hotkeys.toggle_mic_mute = k;
                }
            }
        } else if self.capturing_manual_key {
            if let Some(res) = Self::capture_hotkey(ctx) {
                self.capturing_manual_key = false;
                if let Ok(k) = res {
                    self.draft.hotkeys.toggle_manual_record = k;
                }
            }
        } else if self.capturing_ptt_key {
            if let Some(res) = Self::capture_hotkey(ctx) {
                self.capturing_ptt_key = false;
                if let Ok(k) = res {
                    self.draft.audio.mic_ptt_hotkey = k;
                }
            }
        } else if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.stop_mic_monitor();
            return (PrefsOutcome::Cancelled, PrefsAction::None);
        }

        // Arka plan karartması
        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("prefs_backdrop"))
            .order(egui::Order::Middle)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
                ui.painter()
                    .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(165));
                if resp.clicked() {
                    outcome = PrefsOutcome::Cancelled;
                }
            });

        let max_w = (screen.width() - 48.0).clamp(760.0, 940.0);
        let max_h = (screen.height() - 48.0).clamp(480.0, 680.0);

        egui::Window::new("prefs_window")
            .title_bar(false)
            .order(egui::Order::Foreground)
            .collapsible(false)
            .resizable(false)
            .fixed_size(Vec2::new(max_w, max_h))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .frame(
                egui::Frame::NONE
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(Margin::same(0)),
            )
            .show(ctx, |ui| {
                // Üst başlık
                egui::Frame::NONE
                    .inner_margin(Margin::symmetric(22, 16))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new("Ayarlar")
                                        .size(20.0)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                ui.label(
                                    RichText::new(
                                        "Kayıt kalitesi, klip süresi, ses kanalları ve kısayol ayarlarını buradan yönetin.",
                                    )
                                    .size(12.0)
                                    .color(TEXT_MUTED),
                                );
                            });

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let save_btn = egui::Button::new(
                                        RichText::new("Kaydet ve Uygula")
                                            .size(12.5)
                                            .strong()
                                            .color(TEXT_ON_PRIMARY),
                                    )
                                    .fill(ACCENT_PRIMARY)
                                    .stroke(Stroke::NONE)
                                    .corner_radius(CornerRadius::same(18))
                                    .min_size(Vec2::new(138.0, 34.0));
                                    if ui.add(save_btn).clicked() {
                                        self.draft.audio.desktop_apps =
                                            parse_app_list(&self.desktop_apps_text);
                                        self.draft.audio.app_track.apps =
                                            parse_app_list(&self.app_track_apps_text);
                                        match self.draft.save_to(config_path) {
                                            Ok(()) => {
                                                let sc_res = if self.draft.general.start_menu_shortcut {
                                                    startup::install_start_menu_shortcut().map(|_| ())
                                                } else {
                                                    startup::remove_start_menu_shortcut()
                                                };
                                                let reg_res = startup::set_windows_startup_enabled(
                                                    self.windows_startup,
                                                );
                                                if let Err(e) = sc_res.and(reg_res) {
                                                    self.error = Some(e);
                                                } else {
                                                    self.error = None;
                                                    self.stop_mic_monitor();
                                                    outcome =
                                                        PrefsOutcome::Saved(self.draft.clone());
                                                }
                                            }
                                            Err(e) => {
                                                self.error = Some(format!("Kaydedilemedi: {e}"));
                                            }
                                        }
                                    }

                                    let cancel_btn = egui::Button::new(
                                        RichText::new("Vazgeç").size(12.5).color(TEXT_PRIMARY),
                                    )
                                    .fill(BG_CARD_HOVER)
                                    .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                                    .corner_radius(CornerRadius::same(18))
                                    .min_size(Vec2::new(82.0, 34.0));
                                    if ui.add(cancel_btn).clicked() {
                                        self.stop_mic_monitor();
                                        outcome = PrefsOutcome::Cancelled;
                                    }
                                },
                            );
                        });
                    });

                // Yatay kategori hap sekmeleri
                egui::Frame::NONE
                    .inner_margin(Margin {
                        left: 22,
                        right: 22,
                        top: 0,
                        bottom: 14,
                    })
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                            for tab in PrefsTab::ALL {
                                if tab_pill_button(ui, tab.label(), self.active_tab == tab)
                                    .clicked()
                                {
                                    if self.active_tab == PrefsTab::Audio && tab != PrefsTab::Audio
                                    {
                                        self.stop_mic_monitor();
                                    }
                                    self.active_tab = tab;
                                    self.clear_key_captures();
                                }
                            }
                        });
                    });

                let (sep, _) = ui
                    .allocate_exact_size(Vec2::new(ui.available_width(), 1.0), egui::Sense::hover());
                ui.painter().rect_filled(sep, CornerRadius::ZERO, BORDER_SUBTLE);

                // Hata şeridi
                if let Some(err) = &self.error {
                    egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(0xef, 0x44, 0x44, 0x24))
                        .inner_margin(Margin::symmetric(22, 8))
                        .show(ui, |ui| {
                            ui.label(RichText::new(err).color(Color32::from_rgb(0xfc, 0xa5, 0xa5)));
                        });
                }

                // Kaydırılabilir içerik
                let scroll_h = (ui.available_height() - 4.0).max(200.0);
                egui::ScrollArea::vertical()
                    .max_height(scroll_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::NONE
                            .inner_margin(Margin::symmetric(22, 16))
                            .show(ui, |ui| {
                                match self.active_tab {
                                    PrefsTab::Recording => self.show_recording_tab(ui),
                                    PrefsTab::Audio => self.show_audio_tab(ui),
                                    PrefsTab::Hotkeys => self.show_hotkeys_tab(ui),
                                    PrefsTab::NotifyExport => self.show_notify_export_tab(ui),
                                    PrefsTab::StorageAdvanced => {
                                        self.show_storage_tab(ui, config_path)
                                    }
                                    PrefsTab::Updates => {
                                        let a = self.show_updates_tab(ui, update_state);
                                        if a != PrefsAction::None {
                                            action = a;
                                        }
                                    }
                                }
                            });
                    });
            });

        if matches!(outcome, PrefsOutcome::Cancelled | PrefsOutcome::Saved(_)) {
            self.stop_mic_monitor();
        }

        (outcome, action)
    }

    fn show_recording_tab(&mut self, ui: &mut egui::Ui) {
        settings_tab_banner(
            ui,
            "Kayıt ve Görüntü",
            "Anlık klip süresini, görüntü kalitesini, donanım kodlayıcısını ve hangi ekranın kaydedileceğini buradan yönetebilirsiniz.",
        );
        ui.add_space(12.0);
        settings_section_label(ui, "Görüntü ve Kalite");
        ui.add_space(4.0);
        settings_card(ui, |ui| {
                setting_row(
                    ui,
                    "Klip Süresi",
                    "Kısayola bastığınızda geriye dönük kaydedilecek maksimum süre (10–600 sn).",
                    true,
                    |ui| {
                        ui.add(
                            egui::DragValue::new(&mut self.draft.recorder.replay_seconds)
                                .range(10..=600)
                                .suffix(" sn"),
                        );
                        segmented_pill_row(
                            ui,
                            &mut self.draft.recorder.replay_seconds,
                            &[(30, "30 sn"), (60, "60 sn"), (120, "120 sn"), (300, "300 sn")],
                        );
                    },
                );

                setting_row(
                    ui,
                    "Kare Hızı (FPS)",
                    "Yüksek FPS daha akıcı görüntü verir ancak kodlayıcı yükünü artırır.",
                    false,
                    |ui| {
                        segmented_pill_row(
                            ui,
                            &mut self.draft.recorder.fps,
                            &[(30, "30 FPS"), (60, "60 FPS"), (120, "120 FPS")],
                        );
                    },
                );

                setting_row(
                    ui,
                    "Çözünürlük",
                    "Otomatik seçildiğinde seçili ekranın gerçek fiziksel çözünürlüğü kullanılır.",
                    false,
                    |ui| {
                        let cur_res = match (
                            self.draft.recorder.resolution.width,
                            self.draft.recorder.resolution.height,
                        ) {
                            (0, 0) => "Ekran Çözünürlüğü",
                            (1280, 720) => "1280×720 (HD)",
                            (1920, 1080) => "1920×1080 (FHD)",
                            (2560, 1440) => "2560×1440 (2K)",
                            (3840, 2160) => "3840×2160 (4K)",
                            _ => "Özel Çözünürlük",
                        };
                        egui::ComboBox::from_id_salt("p_res")
                            .width(210.0)
                            .selected_text(cur_res)
                            .show_ui(ui, |ui| {
                                for (w, h, lbl) in [
                                    (0, 0, "Ekran Çözünürlüğü"),
                                    (1280, 720, "1280×720 (HD)"),
                                    (1920, 1080, "1920×1080 (FHD)"),
                                    (2560, 1440, "2560×1440 (2K)"),
                                    (3840, 2160, "3840×2160 (4K)"),
                                ] {
                                    ui.selectable_value(
                                        &mut self.draft.recorder.resolution,
                                        Resolution { width: w, height: h },
                                        lbl,
                                    );
                                }
                            });
                    },
                );

                setting_row(
                    ui,
                    "Görüntü Kodlayıcı",
                    "Otomatik mod uygun ekran kartı kodlayıcısını (NVENC → AMF → QSV → x264) seçer.",
                    false,
                    |ui| {
                        segmented_pill_row(
                            ui,
                            &mut self.draft.recorder.codec,
                            &[
                                (VideoCodec::Auto, "Otomatik"),
                                (VideoCodec::H264, "H.264"),
                                (VideoCodec::Hevc, "HEVC"),
                                (VideoCodec::Av1, "AV1"),
                            ],
                        );
                    },
                );

                setting_row(
                    ui,
                    "Kayıt Kalitesi",
                    "Değişken bit hızlı sabit kalite hedefi. Daha yüksek kalite daha büyük dosya boyutu üretir.",
                    false,
                    |ui| {
                        segmented_pill_row(
                            ui,
                            &mut self.draft.recorder.quality,
                            &[
                                (QualityPreset::Medium, "Orta"),
                                (QualityPreset::High, "Yüksek"),
                                (QualityPreset::VeryHigh, "Çok Yüksek"),
                                (QualityPreset::Ultra, "Ultra"),
                            ],
                        );
                    },
                );

                setting_row(
                    ui,
                    "Dosya Biçimi",
                    "Kaydedilen kliplerin dosya biçimi.",
                    false,
                    |ui| {
                        segmented_pill_row(
                            ui,
                            &mut self.draft.recorder.container,
                            &[(ContainerFormat::Mp4, "MP4"), (ContainerFormat::Mkv, "MKV")],
                        );
                    },
                );
        });

        ui.add_space(14.0);
        settings_section_label(ui, "Ekran ve Kayıt Davranışı");
        ui.add_space(4.0);

        settings_card(ui, |ui| {
                setting_row(
                    ui,
                    "Kaydedilecek Ekran",
                    "Kayıt için hedef monitörü seçin.",
                    true,
                    |ui| {
                        let cur_mon = match &self.draft.recorder.capture_target {
                            CaptureTarget::Screen => "Birincil Ekran".to_string(),
                            CaptureTarget::Monitor(m) => self
                                .monitors
                                .iter()
                                .find(|info| &info.name == m)
                                .map(|info| format!("{} ({}×{})", info.name, info.width, info.height))
                                .unwrap_or_else(|| m.clone()),
                            _ => "Birincil Ekran".to_string(),
                        };
                        egui::ComboBox::from_id_salt("p_mon")
                            .width(230.0)
                            .selected_text(cur_mon)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.draft.recorder.capture_target,
                                    CaptureTarget::Screen,
                                    "Birincil Ekran",
                                );
                                for m in &self.monitors {
                                    ui.selectable_value(
                                        &mut self.draft.recorder.capture_target,
                                        CaptureTarget::Monitor(m.name.clone()),
                                        format!("{} ({}×{})", m.name, m.width, m.height),
                                    );
                                }
                            });
                    },
                );

                setting_row(
                    ui,
                    "Geçici Kayıt Alanı",
                    "Bellek (RAM) disk yazma yükünü azaltır; Disk seçeneği ise bellek kullanımını düşük tutar.",
                    false,
                    |ui| {
                        segmented_pill_row(
                            ui,
                            &mut self.draft.recorder.replay_storage,
                            &[
                                (ReplayStorage::Ram, "Bellek (RAM)"),
                                (ReplayStorage::Disk, "Disk"),
                            ],
                        );
                    },
                );

                setting_row(
                    ui,
                    "Fare İmleci",
                    "Kayıt sırasında fare imlecini videoya dahil et.",
                    false,
                    |ui| {
                        toggle_switch(ui, &mut self.draft.recorder.record_cursor);
                    },
                );

                setting_row(
                    ui,
                    "Klip Aldıktan Sonra Kaydı Sıfırla",
                    "Bir klip kaydedildikten sonra geçici kaydı temizleyip yeniden başlatır.",
                    false,
                    |ui| {
                        toggle_switch(ui, &mut self.draft.recorder.restart_replay_on_save);
                    },
                );
        });
    }

    fn show_audio_tab(&mut self, ui: &mut egui::Ui) {
        settings_tab_banner(
            ui,
            "Ses Kanalları ve Kalite",
            "Oyun sesi ve mikrofon ayrı izlere kaydedilir; düzenleyicide her birinin sesini bağımsız ayarlayabilirsiniz.",
        );
        ui.add_space(12.0);
        settings_section_label(ui, "Ses Kaynakları");
        ui.add_space(4.0);
        settings_card(ui, |ui| {
                setting_row(
                    ui,
                    "Oyun ve Sistem Sesi",
                    "Bilgisayar çıkış sesini 1. ses kanalı olarak kaydet.",
                    true,
                    |ui| {
                        toggle_switch(ui, &mut self.draft.audio.desktop.enabled);
                    },
                );

                setting_row(
                    ui,
                    "Masaüstü Ses Cihazı",
                    "Oyun ve uygulama seslerinin alınacağı çıkış cihazı.",
                    false,
                    |ui| {
                        let desktop_label =
                            self.audio_device_label(&self.draft.audio.desktop.source, false);
                        egui::ComboBox::from_id_salt("p_desktop_dev")
                            .width(340.0)
                            .selected_text(desktop_label)
                            .show_ui(ui, |ui| {
                                for d in self.audio_devices.iter().filter(|d| !d.is_input) {
                                    ui.selectable_value(
                                        &mut self.draft.audio.desktop.source,
                                        d.id.clone(),
                                        &d.description,
                                    );
                                }
                            });
                    },
                );

                setting_row(
                    ui,
                    "Mikrofon",
                    "Mikrofon sesini ayrı 2. kanal olarak kaydet.",
                    false,
                    |ui| {
                        toggle_switch(ui, &mut self.draft.audio.microphone.enabled);
                    },
                );

                setting_row(
                    ui,
                    "Mikrofon Cihazı",
                    "Sesli yorumlarınız için kullanılacak giriş cihazı.",
                    false,
                    |ui| {
                        let mic_label =
                            self.audio_device_label(&self.draft.audio.microphone.source, true);
                        egui::ComboBox::from_id_salt("p_mic_dev")
                            .width(340.0)
                            .selected_text(mic_label)
                            .show_ui(ui, |ui| {
                                for d in self.audio_devices.iter().filter(|d| d.is_input) {
                                    ui.selectable_value(
                                        &mut self.draft.audio.microphone.source,
                                        d.id.clone(),
                                        &d.description,
                                    );
                                }
                            });
                    },
                );

                setting_row(
                    ui,
                    "Mikrofon Gürültü Azaltma",
                    "Kayıt sırasında klavye, fan ve arka plan gürültüsünü filtreler.",
                    false,
                    |ui| {
                        toggle_switch(ui, &mut self.draft.audio.mic_noise_suppression);
                    },
                );
        });

        ui.add_space(14.0);
        settings_section_label(ui, "Mikrofon İşleme ve Test");
        ui.add_space(4.0);
        settings_card(ui, |ui| {
            // Seçili mikrofon değiştiyse aktif testi yeni cihaza taşı
            if self.mic_monitor.is_some()
                && self.mic_monitor_source.as_deref()
                    != Some(self.draft.audio.microphone.source.as_str())
            {
                let src = self.draft.audio.microphone.source.clone();
                self.stop_mic_monitor();
                self.mic_monitor = Some(MicLevelMonitor::start(src.clone()));
                self.mic_monitor_source = Some(src);
            }

            let is_testing = self.mic_monitor.is_some();
            let (_peak, dbfs) = if let Some(mon) = &self.mic_monitor {
                ui.ctx().request_repaint_after(Duration::from_millis(50));
                mon.level()
            } else {
                (0.0, -60.0)
            };

            setting_row(
                ui,
                "Canlı Mikrofon Testi",
                "Mikrofon seviyesini anlık olarak ölçer. Sekmeden çıkınca veya pencere kapanınca otomatik durur.",
                true,
                |ui| {
                    let test_lbl = if is_testing {
                        "Testi Durdur"
                    } else {
                        "Testi Başlat"
                    };
                    let test_btn = egui::Button::new(
                        RichText::new(test_lbl).size(12.0).color(if is_testing {
                            ACCENT_RED
                        } else {
                            TEXT_PRIMARY
                        }),
                    )
                    .fill(if is_testing {
                        Color32::from_rgba_unmultiplied(0xe0, 0x4f, 0x4f, 0x24)
                    } else {
                        BG_CARD_HOVER
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if is_testing { ACCENT_RED } else { BORDER_STRONG },
                    ));
                    if ui.add(test_btn).clicked() {
                        if is_testing {
                            self.stop_mic_monitor();
                        } else {
                            let src = self.draft.audio.microphone.source.clone();
                            self.mic_monitor = Some(MicLevelMonitor::start(src.clone()));
                            self.mic_monitor_source = Some(src);
                        }
                    }

                    let db_text = if !is_testing || dbfs <= -59.5 {
                        "-∞ dBFS".to_string()
                    } else {
                        format!("{dbfs:.1} dBFS")
                    };
                    ui.label(
                        RichText::new(db_text)
                            .monospace()
                            .size(11.5)
                            .color(if is_testing { TEXT_PRIMARY } else { TEXT_MUTED }),
                    );
                },
            );

            egui::Frame::NONE
                .inner_margin(Margin {
                    left: 18,
                    right: 18,
                    top: 0,
                    bottom: 10,
                })
                .show(ui, |ui| {
                    let bar_w = ui.available_width().max(120.0);
                    let (bar_rect, _) =
                        ui.allocate_exact_size(Vec2::new(bar_w, 12.0), egui::Sense::hover());
                    let painter = ui.painter();
                    painter.rect_filled(bar_rect, CornerRadius::same(6), BG_INPUT);
                    painter.rect_stroke(
                        bar_rect,
                        CornerRadius::same(6),
                        Stroke::new(1.0_f32, BORDER_SUBTLE),
                        egui::StrokeKind::Inside,
                    );

                    if is_testing {
                        let norm = ((dbfs + 60.0) / 60.0).clamp(0.0, 1.0);
                        if norm > 0.005 {
                            let fill_w = (bar_rect.width() * norm).max(2.0);
                            let fill_rect = Rect::from_min_max(
                                bar_rect.min,
                                Pos2::new(bar_rect.left() + fill_w, bar_rect.bottom()),
                            );
                            let fill_color = if dbfs >= -3.0 {
                                ACCENT_RED
                            } else if dbfs >= -12.0 {
                                ACCENT_STAR
                            } else {
                                ACCENT_TEAL
                            };
                            painter.rect_filled(fill_rect, CornerRadius::same(6), fill_color);
                        }
                    }

                    if self.draft.audio.mic_noise_gate_enabled {
                        let gate_norm =
                            ((self.draft.audio.mic_noise_gate_db + 60.0) / 60.0).clamp(0.0, 1.0);
                        let gx = bar_rect.left() + bar_rect.width() * gate_norm;
                        painter.line_segment(
                            [
                                Pos2::new(gx, bar_rect.top() - 2.0),
                                Pos2::new(gx, bar_rect.bottom() + 2.0),
                            ],
                            Stroke::new(2.0_f32, Color32::WHITE),
                        );
                    }
                });

            setting_row(
                ui,
                "Mikrofon Kazancı",
                "Kayıt sırasında mikrofon ses seviyesini artırır veya azaltır (-12 ile +18 dB).",
                false,
                |ui| {
                    if (self.draft.audio.mic_gain_db).abs() > 0.05
                        && ui.button("0 dB").clicked()
                    {
                        self.draft.audio.mic_gain_db = 0.0;
                    }
                    ui.add(
                        egui::Slider::new(&mut self.draft.audio.mic_gain_db, -12.0..=18.0)
                            .fixed_decimals(1)
                            .suffix(" dB"),
                    );
                },
            );

            setting_row(
                ui,
                "Gürültü Eşiği",
                "Belirlenen seviyenin altındaki dip gürültüyü otomatik keser.",
                false,
                |ui| {
                    toggle_switch(ui, &mut self.draft.audio.mic_noise_gate_enabled);
                },
            );

            if self.draft.audio.mic_noise_gate_enabled {
                setting_row(
                    ui,
                    "Gürültü Eşiği Seviyesi",
                    "Bu değerin altındaki sesler susturulur; üstündekiler kayda alınır.",
                    false,
                    |ui| {
                        ui.add(
                            egui::Slider::new(&mut self.draft.audio.mic_noise_gate_db, -60.0..=-10.0)
                                .fixed_decimals(0)
                                .suffix(" dB"),
                        );
                    },
                );
            }

            setting_row(
                ui,
                "Bas-Konuş (Push-to-Talk)",
                "Açıkken mikrofon yalnızca atanan tuş basılı tutulduğunda kaydedilir.",
                false,
                |ui| {
                    toggle_switch(ui, &mut self.draft.audio.mic_ptt_enabled);
                },
            );

            if self.draft.audio.mic_ptt_enabled {
                setting_row(
                    ui,
                    "Bas-Konuş Tuşu",
                    "Mikrofonu açık tutmak için basılı tutulacak tuş.",
                    false,
                    |ui| {
                        let lbl = if self.capturing_ptt_key {
                            "Tuşlara basın… (Esc)"
                        } else {
                            "Tuşu Değiştir"
                        };
                        let btn = egui::Button::new(
                            RichText::new(lbl).size(12.0).color(if self.capturing_ptt_key {
                                ACCENT_PRIMARY
                            } else {
                                TEXT_PRIMARY
                            }),
                        )
                        .fill(BG_CARD_HOVER)
                        .stroke(Stroke::new(
                            1.0_f32,
                            if self.capturing_ptt_key {
                                ACCENT_PRIMARY
                            } else {
                                BORDER_STRONG
                            },
                        ));
                        if ui.add(btn).clicked() {
                            let next = !self.capturing_ptt_key;
                            self.clear_key_captures();
                            self.capturing_ptt_key = next;
                        }
                        if !self.draft.audio.mic_ptt_hotkey.trim().is_empty()
                            && ui.button("Temizle").clicked()
                        {
                            self.draft.audio.mic_ptt_hotkey.clear();
                            self.capturing_ptt_key = false;
                        }
                        keycap_badge(ui, &self.draft.audio.mic_ptt_hotkey);
                    },
                );
            }
        });

        ui.add_space(14.0);
        settings_section_label(ui, "Uygulama Bazlı Ses Ayrıştırma");
        ui.add_space(4.0);
        settings_card(ui, |ui| {
            setting_row(
                ui,
                "Masaüstü Ses Kapsamı",
                "Müzik veya sohbet uygulamalarını masaüstü kanalından ayırmak için mod seçin.",
                true,
                |ui| {
                    segmented_pill_row(
                        ui,
                        &mut self.draft.audio.desktop_mode,
                        &[
                            (DesktopAudioMode::AllDesktop, "Tüm Masaüstü"),
                            (DesktopAudioMode::ExcludeApps, "Uygulama Hariç Tut"),
                            (DesktopAudioMode::IncludeApps, "Yalnızca Seçili"),
                        ],
                    );
                },
            );

            if self.draft.audio.desktop_mode != DesktopAudioMode::AllDesktop {
                let row_desc = match self.draft.audio.desktop_mode {
                    DesktopAudioMode::ExcludeApps => {
                        "Masaüstü sesinden hariç tutulacak uygulama adları (virgülle ayırın)."
                    }
                    _ => "Masaüstü kanalında yalnızca bu uygulamaların sesi kaydedilir.",
                };
                setting_row(ui, "Hedef Uygulamalar", row_desc, false, |ui| {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.desktop_apps_text)
                                .hint_text("örn. Spotify, Chrome")
                                .desired_width(210.0),
                        );
                        if ui.button("Yenile").clicked() {
                            self.audio_apps = discover::list_application_audio().unwrap_or_default();
                        }
                    });
                });

                let mut desktop_chip_candidates = vec![
                    "Spotify".to_string(),
                    "Discord".to_string(),
                    "Chrome".to_string(),
                ];
                for detected in &self.audio_apps {
                    let key = normalize_app_match_key(detected);
                    if !desktop_chip_candidates
                        .iter()
                        .any(|c| normalize_app_match_key(c) == key)
                    {
                        desktop_chip_candidates.push(detected.clone());
                    }
                }
                let selected_desktop: Vec<String> = parse_app_list(&self.desktop_apps_text)
                    .into_iter()
                    .map(|s| normalize_app_match_key(&s))
                    .collect();
                egui::Frame::NONE
                    .inner_margin(Margin {
                        left: 18,
                        right: 18,
                        top: 2,
                        bottom: 10,
                    })
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                            for app in &desktop_chip_candidates {
                                let is_sel =
                                    selected_desktop.contains(&normalize_app_match_key(app));
                                if Self::app_chip_button(ui, app, is_sel).clicked() {
                                    Self::toggle_app_in_text(&mut self.desktop_apps_text, app);
                                }
                            }
                        });
                        if self.draft.audio.desktop_mode == DesktopAudioMode::ExcludeApps {
                            let mut excl = parse_app_list(&self.desktop_apps_text);
                            if self.draft.audio.app_track.enabled
                                && self.draft.audio.app_track.exclude_from_desktop
                            {
                                excl.extend(parse_app_list(&self.app_track_apps_text));
                            }
                            let unique_excl = rustrec_core::sanitize_app_list(&excl);
                            if unique_excl.len() > 1 {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(
                                        "Not: Windows tek bir kanalda yalnızca bir uygulamayı hariç tutabilir; birden fazla uygulama için \"Yalnızca Seçili\" modunu öneririz.",
                                    )
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                            }
                        }
                    });
            }

            setting_row(
                ui,
                "Ayrı Uygulama Kanalı",
                "Discord veya sohbet uygulamasını düzenleyicide bağımsız ses kanalı olarak kaydet.",
                false,
                |ui| {
                    toggle_switch(ui, &mut self.draft.audio.app_track.enabled);
                },
            );

            if self.draft.audio.app_track.enabled {
                setting_row(
                    ui,
                    "Ayrı Kanal Uygulamaları",
                    "Bu kanalda toplanacak uygulama adları (virgülle ayırın).",
                    false,
                    |ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.app_track_apps_text)
                                    .hint_text("örn. Discord, Vesktop")
                                    .desired_width(210.0),
                            );
                            if ui.button("Yenile").clicked() {
                                self.audio_apps =
                                    discover::list_application_audio().unwrap_or_default();
                            }
                        });
                    },
                );

                let mut app_chip_candidates = vec![
                    "Discord".to_string(),
                    "Vesktop".to_string(),
                    "TeamSpeak".to_string(),
                ];
                for detected in &self.audio_apps {
                    let key = normalize_app_match_key(detected);
                    if !app_chip_candidates
                        .iter()
                        .any(|c| normalize_app_match_key(c) == key)
                    {
                        app_chip_candidates.push(detected.clone());
                    }
                }
                let selected_apps: Vec<String> = parse_app_list(&self.app_track_apps_text)
                    .into_iter()
                    .map(|s| normalize_app_match_key(&s))
                    .collect();
                egui::Frame::NONE
                    .inner_margin(Margin {
                        left: 18,
                        right: 18,
                        top: 2,
                        bottom: 10,
                    })
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                            for app in &app_chip_candidates {
                                let is_sel = selected_apps.contains(&normalize_app_match_key(app));
                                if Self::app_chip_button(ui, app, is_sel).clicked() {
                                    Self::toggle_app_in_text(&mut self.app_track_apps_text, app);
                                }
                            }
                        });
                    });

                setting_row(
                    ui,
                    "Kanal Adı",
                    "Düzenleyici ses mikserinde gösterilecek ad.",
                    false,
                    |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.audio.app_track.label)
                                .desired_width(210.0),
                        );
                    },
                );

                setting_row(
                    ui,
                    "Masaüstü Kanalından Hariç Tut",
                    "Çift ses oluşmaması için seçili uygulamaları oyun/masaüstü kanalından çıkarır.",
                    false,
                    |ui| {
                        toggle_switch(ui, &mut self.draft.audio.app_track.exclude_from_desktop);
                    },
                );
            }
        });

        ui.add_space(14.0);
        settings_section_label(ui, "Ses Kalitesi");
        ui.add_space(4.0);

        settings_card(ui, |ui| {
                setting_row(
                    ui,
                    "Ses Bit Hızı",
                    "Her ses kanalı için hedef bit hızı.",
                    true,
                    |ui| {
                        segmented_pill_row(
                            ui,
                            &mut self.draft.audio.audio_bitrate_kbps,
                            &[
                                (96, "96 kbps"),
                                (128, "128 kbps"),
                                (160, "160 kbps"),
                                (192, "192 kbps"),
                            ],
                        );
                    },
                );

                setting_row(
                    ui,
                    "Ses Biçimi",
                    "Windows sürümü kayıt sırasında AAC kullanır; bu tercih ayar dosyasında saklanır.",
                    false,
                    |ui| {
                        let mut is_aac = self.draft.audio.audio_codec.eq_ignore_ascii_case("aac");
                        segmented_pill_row(ui, &mut is_aac, &[(false, "Opus"), (true, "AAC")]);
                        self.draft.audio.audio_codec =
                            if is_aac { "aac" } else { "opus" }.to_string();
                    },
                );
        });
    }

    fn show_hotkeys_tab(&mut self, ui: &mut egui::Ui) {
        settings_tab_banner(
            ui,
            "Genel Kısayollar",
            "Oyun içindeyken veya masaüstündeyken tek tuşla klip almak ve kaydı açıp kapatmak için kısayollarınızı belirleyin.",
        );
        ui.add_space(12.0);
        settings_section_label(ui, "Tuş Atamaları");
        ui.add_space(4.0);
        settings_card(ui, |ui| {
                setting_row(
                    ui,
                    "Klip Al",
                    "Son anları klip kütüphanesine kaydeder.",
                    true,
                    |ui| {
                        let lbl = if self.capturing_save_key {
                            "Tuşlara basın… (Esc)"
                        } else {
                            "Tuşu Değiştir"
                        };
                        let btn = egui::Button::new(
                            RichText::new(lbl).size(12.0).color(if self.capturing_save_key {
                                ACCENT_PRIMARY
                            } else {
                                TEXT_PRIMARY
                            }),
                        )
                        .fill(BG_CARD_HOVER)
                        .stroke(Stroke::new(
                            1.0_f32,
                            if self.capturing_save_key {
                                ACCENT_PRIMARY
                            } else {
                                BORDER_STRONG
                            },
                        ));
                        if ui.add(btn).clicked() {
                            let next = !self.capturing_save_key;
                            self.clear_key_captures();
                            self.capturing_save_key = next;
                        }
                        keycap_badge(ui, &self.draft.hotkeys.save_clip);
                    },
                );

                setting_row(
                    ui,
                    "Kaydı Başlat / Durdur",
                    "Arka plandaki anlık klip kaydını açar veya kapatır.",
                    false,
                    |ui| {
                        let lbl = if self.capturing_toggle_key {
                            "Tuşlara basın… (Esc)"
                        } else {
                            "Tuşu Değiştir"
                        };
                        let btn = egui::Button::new(
                            RichText::new(lbl).size(12.0).color(if self.capturing_toggle_key {
                                ACCENT_PRIMARY
                            } else {
                                TEXT_PRIMARY
                            }),
                        )
                        .fill(BG_CARD_HOVER)
                        .stroke(Stroke::new(
                            1.0_f32,
                            if self.capturing_toggle_key {
                                ACCENT_PRIMARY
                            } else {
                                BORDER_STRONG
                            },
                        ));
                        if ui.add(btn).clicked() {
                            let next = !self.capturing_toggle_key;
                            self.clear_key_captures();
                            self.capturing_toggle_key = next;
                        }
                        keycap_badge(ui, &self.draft.hotkeys.toggle_replay);
                    },
                );

                setting_row(
                    ui,
                    "Mikrofonu Sustur / Aç",
                    "Kayıt sırasında mikrofonu anlık olarak susturur veya açar.",
                    false,
                    |ui| {
                        let lbl = if self.capturing_mic_mute_key {
                            "Tuşlara basın… (Esc)"
                        } else {
                            "Tuşu Değiştir"
                        };
                        let btn = egui::Button::new(
                            RichText::new(lbl).size(12.0).color(if self.capturing_mic_mute_key {
                                ACCENT_PRIMARY
                            } else {
                                TEXT_PRIMARY
                            }),
                        )
                        .fill(BG_CARD_HOVER)
                        .stroke(Stroke::new(
                            1.0_f32,
                            if self.capturing_mic_mute_key {
                                ACCENT_PRIMARY
                            } else {
                                BORDER_STRONG
                            },
                        ));
                        if ui.add(btn).clicked() {
                            let next = !self.capturing_mic_mute_key;
                            self.clear_key_captures();
                            self.capturing_mic_mute_key = next;
                        }
                        if !self.draft.hotkeys.toggle_mic_mute.trim().is_empty()
                            && ui.button("Temizle").clicked()
                        {
                            self.draft.hotkeys.toggle_mic_mute.clear();
                            self.capturing_mic_mute_key = false;
                        }
                        keycap_badge(ui, &self.draft.hotkeys.toggle_mic_mute);
                    },
                );

                setting_row(
                    ui,
                    "Uzun Kaydı Başlat / Durdur",
                    "Tam oturum (uzun) video kaydını başlatır veya durdurup kütüphaneye kaydeder.",
                    false,
                    |ui| {
                        let lbl = if self.capturing_manual_key {
                            "Tuşlara basın… (Esc)"
                        } else {
                            "Tuşu Değiştir"
                        };
                        let btn = egui::Button::new(
                            RichText::new(lbl).size(12.0).color(if self.capturing_manual_key {
                                ACCENT_PRIMARY
                            } else {
                                TEXT_PRIMARY
                            }),
                        )
                        .fill(BG_CARD_HOVER)
                        .stroke(Stroke::new(
                            1.0_f32,
                            if self.capturing_manual_key {
                                ACCENT_PRIMARY
                            } else {
                                BORDER_STRONG
                            },
                        ));
                        if ui.add(btn).clicked() {
                            let next = !self.capturing_manual_key;
                            self.clear_key_captures();
                            self.capturing_manual_key = next;
                        }
                        if !self.draft.hotkeys.toggle_manual_record.trim().is_empty()
                            && ui.button("Temizle").clicked()
                        {
                            self.draft.hotkeys.toggle_manual_record.clear();
                            self.capturing_manual_key = false;
                        }
                        keycap_badge(ui, &self.draft.hotkeys.toggle_manual_record);
                    },
                );

                setting_row(
                    ui,
                    "Varsayılan Kısayollar",
                    "Alt+F10 klibi kaydeder, Alt+F9 kaydı başlatır/durdurur.",
                    false,
                    |ui| {
                        if ui.button("Varsayılana Sıfırla").clicked() {
                            let def = AppConfig::default();
                            self.draft.hotkeys = def.hotkeys;
                            self.clear_key_captures();
                        }
                    },
                );
        });
    }

    fn show_notify_export_tab(&mut self, ui: &mut egui::Ui) {
        settings_tab_banner(
            ui,
            "Bildirimler ve Discord Paylaşımı",
            "Klip kaydedildiğinde üstüne tıklansa bile oyunu etkilemeyen şeffaf ekran bildirimini ve Discord (< 10 MB) hedeflerini ayarlayın.",
        );
        ui.add_space(12.0);
        settings_section_label(ui, "Şeffaf Ekran Bildirimi");
        ui.add_space(4.0);
        settings_card(ui, |ui| {
            setting_row(
                ui,
                "Klip Kaydedildi Bildirimi",
                "Klip kaydedildiğinde veya mikrofon susturulduğunda tıklamaları oyuna geçiren şeffaf bildirim gösterir.",
                true,
                |ui| {
                    toggle_switch(ui, &mut self.draft.general.hud_overlay_enabled);
                    let preview_btn = egui::Button::new(
                        RichText::new("Önizle").size(12.0).color(TEXT_PRIMARY),
                    )
                    .fill(BG_CARD_HOVER)
                    .stroke(Stroke::new(1.0_f32, BORDER_STRONG));
                    if ui.add(preview_btn).clicked() {
                        #[cfg(windows)]
                        {
                            let style = rustrec_daemon::hud_windows::HudStyle::from_config(
                                &self.draft.general,
                            );
                            let sample_sub = style
                                .show_details
                                .then_some("Oyun Adı — Oyun-26-12-26-14-30.mp4");
                            rustrec_daemon::hud_windows::show_toast(
                                rustrec_daemon::hud_windows::HudKind::ClipSaved,
                                "Klip Kaydedildi",
                                sample_sub,
                                style,
                            );
                        }
                    }
                },
            );

            setting_row(
                ui,
                "Bildirim Konumu",
                "Şeffaf bildirimin ekranda görüneceği köşe (varsayılan: Sağ Üst).",
                false,
                |ui| {
                    segmented_pill_row(
                        ui,
                        &mut self.draft.general.hud_position,
                        &[
                            (HudPosition::TopLeft, "Sol Üst"),
                            (HudPosition::TopRight, "Sağ Üst"),
                            (HudPosition::BottomLeft, "Sol Alt"),
                            (HudPosition::BottomRight, "Sağ Alt"),
                        ],
                    );
                },
            );

            setting_row(
                ui,
                "Bildirim Opaklığı",
                "Bildirim arka planının opaklık düzeyi; düşük değer daha şeffaf görünüm verir.",
                false,
                |ui| {
                    ui.add(
                        egui::Slider::new(&mut self.draft.general.hud_opacity, 25..=100)
                            .suffix("%"),
                    );
                },
            );

            setting_row(
                ui,
                "Görünme Süresi",
                "Bildirimin kendiliğinden kaybolmadan önce ekranda kalma süresi.",
                false,
                |ui| {
                    let mut secs = f64::from(self.draft.general.hud_duration_ms) / 1000.0;
                    if ui
                        .add(
                            egui::DragValue::new(&mut secs)
                                .range(1.0..=10.0)
                                .speed(0.1)
                                .fixed_decimals(1)
                                .suffix(" sn"),
                        )
                        .changed()
                    {
                        self.draft.general.hud_duration_ms =
                            (secs * 1000.0).round().clamp(1000.0, 10_000.0) as u32;
                    }
                    segmented_pill_row(
                        ui,
                        &mut self.draft.general.hud_duration_ms,
                        &[
                            (1500, "1.5 sn"),
                            (2500, "2.5 sn"),
                            (4000, "4 sn"),
                            (6000, "6 sn"),
                        ],
                    );
                },
            );

            setting_row(
                ui,
                "Bildirim Boyutu",
                "Şeffaf bildirim kartının ve yazılarının ekrandaki boyutu.",
                false,
                |ui| {
                    segmented_pill_row(
                        ui,
                        &mut self.draft.general.hud_size,
                        &[
                            (HudSize::Compact, "Küçük"),
                            (HudSize::Normal, "Orta"),
                            (HudSize::Large, "Büyük"),
                        ],
                    );
                },
            );

            setting_row(
                ui,
                "Klip Ayrıntısını Göster",
                "Oyun adı ve dosya adını bildirimin alt satırında gösterir.",
                false,
                |ui| {
                    toggle_switch(ui, &mut self.draft.general.hud_show_details);
                },
            );

            let cur_sound = self
                .draft
                .general
                .notification_sound_path
                .as_deref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("Sessiz (özel ses seçilmedi)")
                .to_string();
            setting_row(ui, "Özel Bildirim Sesi", &cur_sound, false, |ui| {
                if let Some(snd) = self.draft.general.notification_sound_path.clone() {
                    if ui.button("Temizle").clicked() {
                        self.draft.general.notification_sound_path = None;
                    }
                    if ui.button("Test Et").clicked() {
                        thread::spawn(move || {
                            let _ = notify::play_notification_sound(&snd);
                        });
                    }
                }
                if ui.button("Seç…").clicked() {
                    if let Some(f) = rfd::FileDialog::new()
                        .add_filter("Ses", &["wav", "mp3", "ogg", "m4a"])
                        .pick_file()
                    {
                        self.draft.general.notification_sound_path = Some(f);
                    }
                }
            });

            setting_row(
                ui,
                "Windows Tepsi Bildirimi (Yedek)",
                "Şeffaf ekran bildirimi kapalıyken standart Windows sistem tepsisi bildirimini kullanır.",
                false,
                |ui| {
                    toggle_switch(ui, &mut self.draft.general.notifications_enabled);
                },
            );
        });

        ui.add_space(14.0);
        settings_section_label(ui, "Discord Dışa Aktarım (< 10 MB)");
        ui.add_space(4.0);

        settings_card(ui, |ui| {
                setting_row(
                    ui,
                    "Hedef Dosya Boyutu",
                    "Discord yükleme sınırının altında kalacak şekilde otomatik iki aşamalı sıkıştırma hedefi.",
                    true,
                    |ui| {
                        ui.add(
                            egui::DragValue::new(&mut self.draft.export.discord_target_mb)
                                .range(1.0..=10.0)
                                .speed(0.1)
                                .fixed_decimals(1)
                                .suffix(" MB"),
                        );
                        let preset_idx = if (self.draft.export.discord_target_mb - 7.5).abs() < 0.05
                        {
                            0u8
                        } else if (self.draft.export.discord_target_mb - 8.5).abs() < 0.05 {
                            1
                        } else if (self.draft.export.discord_target_mb - 9.5).abs() < 0.05 {
                            2
                        } else {
                            9
                        };
                        let mut selected = preset_idx;
                        segmented_pill_row(
                            ui,
                            &mut selected,
                            &[(0, "7.5 MB"), (1, "8.5 MB"), (2, "9.5 MB")],
                        );
                        if selected != preset_idx {
                            self.draft.export.discord_target_mb = match selected {
                                0 => 7.5,
                                1 => 8.5,
                                _ => 9.5,
                            };
                        }
                    },
                );

                setting_row(
                    ui,
                    "Discord Ses Bit Hızı",
                    "Düşük ses bit hızı görüntü kalitesine daha fazla alan bırakır.",
                    false,
                    |ui| {
                        segmented_pill_row(
                            ui,
                            &mut self.draft.export.discord_audio_kbps,
                            &[(64, "64 kbps"), (96, "96 kbps"), (128, "128 kbps")],
                        );
                    },
                );
        });
    }

    fn show_storage_tab(&mut self, ui: &mut egui::Ui, config_path: &Path) {
        settings_tab_banner(
            ui,
            "Depolama ve Genel",
            "Kliplerin kaydedileceği klasörleri, dosya adlandırma biçimini ve uygulama açılış davranışını düzenleyin.",
        );
        ui.add_space(12.0);
        settings_section_label(ui, "Klasörler ve Adlandırma");
        ui.add_space(4.0);
        settings_card(ui, |ui| {
                let clips_str = self.draft.general.clips_dir.display().to_string();
                setting_row(ui, "Klip Klasörü", &clips_str, true, |ui| {
                    if ui.button("Gözat…").clicked() {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            self.draft.general.clips_dir = dir;
                        }
                    }
                });

                let tmp_str = self.draft.general.temp_dir.display().to_string();
                setting_row(ui, "Geçici Kayıt Klasörü", &tmp_str, false, |ui| {
                    if ui.button("Gözat…").clicked() {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            self.draft.general.temp_dir = dir;
                        }
                    }
                });

                let is_dot = self.draft.naming.date_separator == ".";
                let example = if is_dot {
                    "Örnek: Oyun-23.12.26-14.30.mp4"
                } else {
                    "Örnek: Oyun-23-12-26-14-30.mp4"
                };
                setting_row(ui, "Tarih Ayırıcısı", example, false, |ui| {
                    let mut dot_flag = is_dot;
                    segmented_pill_row(
                        ui,
                        &mut dot_flag,
                        &[(false, "Tire (-)"), (true, "Nokta (.)")],
                    );
                    self.draft.naming.date_separator =
                        if dot_flag { "." } else { "-" }.to_string();
                });
        });

        ui.add_space(14.0);
        settings_section_label(ui, "Özel Oyun Adı Eşlemeleri");
        ui.add_space(4.0);
        settings_card(ui, |ui| {
            setting_row(
                ui,
                "Yeni Eşleme",
                "Pencere başlığı veya işlem adına göre özel oyun adı belirleyin.",
                true,
                |ui| {
                    let can_add = !self.new_alias_pattern.trim().is_empty()
                        && !self.new_alias_display_name.trim().is_empty();
                    let add_btn = egui::Button::new(
                        RichText::new("Ekle").size(12.0).strong().color(if can_add {
                            TEXT_ON_PRIMARY
                        } else {
                            TEXT_MUTED
                        }),
                    )
                    .fill(if can_add {
                        ACCENT_PRIMARY
                    } else {
                        BG_CARD_HOVER
                    });
                    if ui.add_enabled(can_add, add_btn).clicked() {
                        self.draft.naming.custom_game_aliases.push(GameAliasRule {
                            pattern: self.new_alias_pattern.trim().to_string(),
                            display_name: self.new_alias_display_name.trim().to_string(),
                        });
                        self.new_alias_pattern.clear();
                        self.new_alias_display_name.clear();
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_alias_display_name)
                            .hint_text("Görünecek ad")
                            .desired_width(135.0),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_alias_pattern)
                            .hint_text("Aranacak metin")
                            .desired_width(135.0),
                    );
                },
            );

            let mut remove_idx: Option<usize> = None;
            for (idx, rule) in self.draft.naming.custom_game_aliases.iter().enumerate() {
                setting_row(ui, &rule.display_name, "", false, |ui| {
                    if ui.button("Kaldır").clicked() {
                        remove_idx = Some(idx);
                    }
                    keycap_badge(ui, &rule.pattern);
                });
            }
            if let Some(idx) = remove_idx {
                self.draft.naming.custom_game_aliases.remove(idx);
            }
        });

        ui.add_space(14.0);
        settings_section_label(ui, "Genel ve Ayarlar");
        ui.add_space(4.0);

        settings_card(ui, |ui| {
                setting_row(
                    ui,
                    "Açılışta Kaydı Otomatik Başlat",
                    "Arka plan servisi başladığında anlık klip kaydını otomatik açar.",
                    true,
                    |ui| {
                        toggle_switch(ui, &mut self.draft.general.autostart_replay);
                    },
                );

                setting_row(
                    ui,
                    "Başlat Menüsünde Göster",
                    "Windows Başlat menüsü ve arama çubuğunda RustRec kısayolu oluşturur.",
                    false,
                    |ui| {
                        toggle_switch(ui, &mut self.draft.general.start_menu_shortcut);
                    },
                );

                setting_row(
                    ui,
                    "Windows ile Birlikte Başlat",
                    "Bilgisayar açıldığında RustRec'i sistem tepsisinde arka planda başlatır.",
                    false,
                    |ui| {
                        toggle_switch(ui, &mut self.windows_startup);
                    },
                );

                let cfg_str = config_path.display().to_string();
                setting_row(ui, "Ayar Dosyası", &cfg_str, false, |ui| {
                    egui::Frame::NONE
                        .fill(BG_INPUT)
                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("config.toml")
                                    .monospace()
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        });
                });

                setting_row(
                    ui,
                    "Tüm Ayarları Sıfırla",
                    "Değişiklikleri varsayılan fabrika değerlerine döndürür (Kaydet ve Uygula'ya basana kadar diske yazılmaz).",
                    false,
                    |ui| {
                        let reset_btn = egui::Button::new(
                            RichText::new("Varsayılana Sıfırla")
                                .size(12.0)
                                .color(ACCENT_RED),
                        )
                        .fill(Color32::from_rgba_unmultiplied(0xe0, 0x4f, 0x4f, 0x16))
                        .stroke(Stroke::new(1.0_f32, ACCENT_RED));
                        if ui.add(reset_btn).clicked() {
                            self.draft = AppConfig::default();
                            self.error = None;
                        }
                    },
                );
        });
    }

    fn show_updates_tab(&mut self, ui: &mut egui::Ui, state: &UpdateUiState) -> PrefsAction {
        let mut action = PrefsAction::None;
        let current_ver = concat!("v", env!("CARGO_PKG_VERSION"));

        settings_tab_banner(
            ui,
            "Uygulama Güncellemeleri",
            "Mevcut sürümü görüntüleyin, yeni sürümleri elle denetleyin ve otomatik kontrol tercihini yönetin.",
        );
        ui.add_space(12.0);
        settings_section_label(ui, "Sürüm ve Denetim");
        ui.add_space(4.0);
        settings_card(ui, |ui| {
            let status_desc = if state.downloading {
                if state.stage_text.is_empty() {
                    "Güncelleme indiriliyor ve hazırlanıyor…".to_string()
                } else {
                    state.stage_text.clone()
                }
            } else if state.checking {
                "Güncellemeler denetleniyor…".to_string()
            } else if let Some(ref m) = state.available {
                format!("Yeni sürüm mevcut: v{}", m.version.trim_start_matches('v'))
            } else if state.up_to_date {
                "Güncel sürümü kullanıyorsunuz.".to_string()
            } else {
                "Yeni sürümleri GitHub Releases üzerinden denetler.".to_string()
            };

            setting_row(ui, "Mevcut Sürüm", &status_desc, true, |ui| {
                let busy = state.checking || state.downloading;
                let check_btn = egui::Button::new(
                    RichText::new(if state.checking {
                        "Denetleniyor…"
                    } else {
                        "Güncellemeleri Denetle"
                    })
                    .size(12.0)
                    .color(if busy { TEXT_MUTED } else { TEXT_PRIMARY }),
                )
                .fill(BG_CARD_HOVER)
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG));
                if ui.add_enabled(!busy, check_btn).clicked() {
                    action = PrefsAction::CheckUpdates;
                }
                keycap_badge(ui, current_ver);
            });

            if let Some(ref manifest) = state.available {
                let ver = manifest.version.trim_start_matches('v');
                let size_mb = manifest
                    .windows_x64
                    .as_ref()
                    .map(|a| format!(" · {:.1} MB", a.size_bytes as f64 / (1024.0 * 1024.0)))
                    .unwrap_or_default();
                let notes = if manifest.notes.trim().is_empty() {
                    format!("RustRec v{ver} yayında{size_mb}.")
                } else {
                    format!("{}{size_mb}", manifest.notes.trim())
                };

                setting_row(
                    ui,
                    &format!("Yeni Sürüm: v{ver}"),
                    &notes,
                    false,
                    |ui| {
                        let gh_btn = egui::Button::new(
                            RichText::new("GitHub'da Gör").size(12.0).color(TEXT_PRIMARY),
                        )
                        .fill(BG_CARD_HOVER)
                        .stroke(Stroke::new(1.0_f32, BORDER_STRONG));
                        if ui.add(gh_btn).clicked() {
                            action = PrefsAction::OpenReleases;
                        }
                        if manifest.windows_x64.is_some() {
                            let install_btn = egui::Button::new(
                                RichText::new(if state.downloading {
                                    "İndiriliyor…"
                                } else {
                                    "İndir ve Güncelle"
                                })
                                .size(12.0)
                                .strong()
                                .color(TEXT_ON_PRIMARY),
                            )
                            .fill(ACCENT_PRIMARY)
                            .stroke(Stroke::NONE);
                            if ui.add_enabled(!state.downloading, install_btn).clicked() {
                                action = PrefsAction::InstallUpdate;
                            }
                        }
                    },
                );

                if state.downloading {
                    egui::Frame::NONE
                        .inner_margin(Margin {
                            left: 18,
                            right: 18,
                            top: 0,
                            bottom: 12,
                        })
                        .show(ui, |ui| {
                            let frac = match state.progress {
                                Some((done, total)) if total > 0 => {
                                    (done as f32 / total as f32).clamp(0.0, 1.0)
                                }
                                _ => 0.0,
                            };
                            let text = if state.stage_text.is_empty() {
                                "Hazırlanıyor…".to_string()
                            } else {
                                state.stage_text.clone()
                            };
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .desired_width(ui.available_width())
                                    .text(text),
                            );
                        });
                }
            } else if let Some(ref err) = state.error {
                setting_row(ui, "Denetim Hatası", err, false, |ui| {
                    let gh_btn = egui::Button::new(
                        RichText::new("GitHub Sayfasını Aç")
                            .size(12.0)
                            .color(TEXT_PRIMARY),
                    )
                    .fill(BG_CARD_HOVER)
                    .stroke(Stroke::new(1.0_f32, BORDER_STRONG));
                    if ui.add(gh_btn).clicked() {
                        action = PrefsAction::OpenReleases;
                    }
                });
            }
        });

        ui.add_space(14.0);
        settings_section_label(ui, "Otomatik Denetim");
        ui.add_space(4.0);
        settings_card(ui, |ui| {
            setting_row(
                ui,
                "Açılışta Güncelleme Denetle",
                "Uygulama açıldığında günde en fazla bir kez yeni sürüm olup olmadığını kontrol eder.",
                true,
                |ui| {
                    toggle_switch(ui, &mut self.draft.updates.auto_check);
                },
            );

            if let Some(skipped) = self.draft.updates.skipped_version.clone() {
                setting_row(
                    ui,
                    "Atlanan Sürüm",
                    &format!("v{} sürümü için açılış uyarısı gizleniyor.", skipped.trim_start_matches('v')),
                    false,
                    |ui| {
                        if ui.button("Sıfırla").clicked() {
                            self.draft.updates.skipped_version = None;
                        }
                    },
                );
            }

            setting_row(
                ui,
                "Sürüm Sayfası",
                RELEASES_PAGE_URL,
                false,
                |ui| {
                    if ui.button("Tarayıcıda Aç").clicked() {
                        action = PrefsAction::OpenReleases;
                    }
                },
            );
        });

        action
    }
}
