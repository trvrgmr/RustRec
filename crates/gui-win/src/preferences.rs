use std::path::PathBuf;
use std::thread;

use eframe::egui::{self, Color32, RichText, Stroke};
use rustrec_core::{
    AppConfig, CaptureTarget, QualityPreset, ReplayStorage, Resolution, VideoCodec,
};
use rustrec_daemon::notify;
use rustrec_recorder::discover::{self, AudioDeviceInfo, MonitorInfo};

use crate::theme::{
    section_card_frame, ACCENT_TEAL, BG_CARD_HOVER, BORDER_STRONG, TEXT_MUTED, TEXT_ON_ACCENT,
    TEXT_PRIMARY,
};

pub enum PrefsOutcome {
    None,
    Saved(AppConfig),
    Cancelled,
}

pub struct PreferencesModal {
    draft: AppConfig,
    monitors: Vec<MonitorInfo>,
    audio_devices: Vec<AudioDeviceInfo>,
    capturing_save_key: bool,
    capturing_toggle_key: bool,
    error: Option<String>,
}

impl PreferencesModal {
    pub fn new(current: AppConfig) -> Self {
        let monitors = discover::list_monitors().unwrap_or_default();
        let audio_devices = discover::list_audio_devices().unwrap_or_default();
        Self {
            draft: current,
            monitors,
            audio_devices,
            capturing_save_key: false,
            capturing_toggle_key: false,
            error: None,
        }
    }

    fn audio_device_label(&self, source_id: &str, is_input: bool) -> String {
        if let Some(dev) = self
            .audio_devices
            .iter()
            .find(|d| d.is_input == is_input && d.id == source_id)
        {
            return dev.description.clone();
        }
        if source_id.trim().is_empty() || source_id == "default_output" || source_id == "default_input" {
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

    pub fn show(&mut self, ctx: &egui::Context, config_path: &PathBuf) -> PrefsOutcome {
        let mut outcome = PrefsOutcome::None;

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
        }

        // Modal arka plan karartması
        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("prefs_backdrop"))
            .order(egui::Order::Middle)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
                ui.painter()
                    .rect_filled(rect, egui::CornerRadius::ZERO, Color32::from_black_alpha(150));
                if resp.clicked() {
                    outcome = PrefsOutcome::Cancelled;
                }
            });

        let mut open = true;
        egui::Window::new("Ayarlar")
            .open(&mut open)
            .order(egui::Order::Foreground)
            .collapsible(false)
            .resizable(true)
            .default_width(600.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(520.0)
                    .show(ui, |ui| {
                        // KAYIT
                        section_card_frame().show(ui, |ui| {
                            ui.label(
                                RichText::new("KAYIT")
                                    .size(11.5)
                                    .strong()
                                    .color(ACCENT_TEAL),
                            );
                            ui.add_space(6.0);

                            egui::Grid::new("prefs_rec")
                                .num_columns(2)
                                .spacing([18.0, 8.0])
                                .show(ui, |ui| {
                                    ui.label(RichText::new("Tekrar süresi:").color(TEXT_MUTED));
                                    ui.add(
                                        egui::Slider::new(
                                            &mut self.draft.recorder.replay_seconds,
                                            10..=600,
                                        )
                                        .suffix(" sn"),
                                    );
                                    ui.end_row();

                                    ui.label(RichText::new("FPS:").color(TEXT_MUTED));
                                    egui::ComboBox::from_id_salt("p_fps")
                                        .width(180.0)
                                        .selected_text(format!("{} FPS", self.draft.recorder.fps))
                                        .show_ui(ui, |ui| {
                                            for fps in [30u32, 60, 120] {
                                                ui.selectable_value(
                                                    &mut self.draft.recorder.fps,
                                                    fps,
                                                    format!("{fps} FPS"),
                                                );
                                            }
                                        });
                                    ui.end_row();

                                    ui.label(RichText::new("Çözünürlük:").color(TEXT_MUTED));
                                    let cur_res = if self.draft.recorder.resolution.width == 0 {
                                        "Ekran Çözünürlüğü".to_string()
                                    } else {
                                        format!(
                                            "{}×{}",
                                            self.draft.recorder.resolution.width,
                                            self.draft.recorder.resolution.height
                                        )
                                    };
                                    egui::ComboBox::from_id_salt("p_res")
                                        .width(180.0)
                                        .selected_text(cur_res)
                                        .show_ui(ui, |ui| {
                                            for (w, h, lbl) in [
                                                (0, 0, "Ekran Çözünürlüğü"),
                                                (1920, 1080, "1920×1080"),
                                                (1280, 720, "1280×720"),
                                                (2560, 1440, "2560×1440"),
                                            ] {
                                                ui.selectable_value(
                                                    &mut self.draft.recorder.resolution,
                                                    Resolution { width: w, height: h },
                                                    lbl,
                                                );
                                            }
                                        });
                                    ui.end_row();

                                    ui.label(RichText::new("Kodek:").color(TEXT_MUTED));
                                    let cur_codec = match self.draft.recorder.codec {
                                        VideoCodec::Auto => "Otomatik (NVENC/AMF/QSV)",
                                        VideoCodec::H264 => "H.264",
                                        VideoCodec::Hevc => "HEVC (H.265)",
                                        VideoCodec::Av1 => "AV1",
                                    };
                                    egui::ComboBox::from_id_salt("p_codec")
                                        .width(220.0)
                                        .selected_text(cur_codec)
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut self.draft.recorder.codec,
                                                VideoCodec::Auto,
                                                "Otomatik (NVENC/AMF/QSV)",
                                            );
                                            ui.selectable_value(
                                                &mut self.draft.recorder.codec,
                                                VideoCodec::H264,
                                                "H.264",
                                            );
                                            ui.selectable_value(
                                                &mut self.draft.recorder.codec,
                                                VideoCodec::Hevc,
                                                "HEVC (H.265)",
                                            );
                                            ui.selectable_value(
                                                &mut self.draft.recorder.codec,
                                                VideoCodec::Av1,
                                                "AV1",
                                            );
                                        });
                                    ui.end_row();

                                    ui.label(RichText::new("Kalite:").color(TEXT_MUTED));
                                    let cur_q = match self.draft.recorder.quality {
                                        QualityPreset::Medium => "Orta",
                                        QualityPreset::High => "Yüksek",
                                        QualityPreset::VeryHigh => "Çok Yüksek",
                                        QualityPreset::Ultra => "Ultra",
                                    };
                                    egui::ComboBox::from_id_salt("p_qual")
                                        .width(180.0)
                                        .selected_text(cur_q)
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut self.draft.recorder.quality,
                                                QualityPreset::Medium,
                                                "Orta",
                                            );
                                            ui.selectable_value(
                                                &mut self.draft.recorder.quality,
                                                QualityPreset::High,
                                                "Yüksek",
                                            );
                                            ui.selectable_value(
                                                &mut self.draft.recorder.quality,
                                                QualityPreset::VeryHigh,
                                                "Çok Yüksek",
                                            );
                                            ui.selectable_value(
                                                &mut self.draft.recorder.quality,
                                                QualityPreset::Ultra,
                                                "Ultra",
                                            );
                                        });
                                    ui.end_row();

                                    ui.label(RichText::new("Ekran:").color(TEXT_MUTED));
                                    let cur_mon = match &self.draft.recorder.capture_target {
                                        CaptureTarget::Screen => "Birincil Ekran".to_string(),
                                        CaptureTarget::Monitor(m) => m.clone(),
                                        _ => "Birincil Ekran".to_string(),
                                    };
                                    egui::ComboBox::from_id_salt("p_mon")
                                        .width(220.0)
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
                                    ui.end_row();
                                });

                            ui.add_space(4.0);
                            ui.checkbox(
                                &mut self.draft.recorder.record_cursor,
                                "Fare imlecini kaydet",
                            );
                            let _ = ReplayStorage::Disk;
                        });

                        ui.add_space(10.0);

                        // SES (WASAPI)
                        section_card_frame().show(ui, |ui| {
                            ui.label(
                                RichText::new("SES (WASAPI)")
                                    .size(11.5)
                                    .strong()
                                    .color(ACCENT_TEAL),
                            );
                            ui.add_space(6.0);
                            ui.checkbox(
                                &mut self.draft.audio.desktop.enabled,
                                "Oyun / masaüstü sesini kaydet (Loopback)",
                            );
                            let desktop_label = self
                                .audio_device_label(&self.draft.audio.desktop.source, false);
                            egui::ComboBox::from_id_salt("p_desktop_dev")
                                .width(ui.available_width().min(480.0))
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

                            ui.add_space(6.0);
                            ui.checkbox(
                                &mut self.draft.audio.microphone.enabled,
                                "Mikrofonu ayrı kanalda kaydet",
                            );
                            let mic_label = self
                                .audio_device_label(&self.draft.audio.microphone.source, true);
                            egui::ComboBox::from_id_salt("p_mic_dev")
                                .width(ui.available_width().min(480.0))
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
                        });

                        ui.add_space(10.0);

                        // KISAYOLLAR
                        section_card_frame().show(ui, |ui| {
                            ui.label(
                                RichText::new("KISAYOLLAR")
                                    .size(11.5)
                                    .strong()
                                    .color(ACCENT_TEAL),
                            );
                            ui.add_space(6.0);
                            egui::Grid::new("prefs_keys")
                                .num_columns(2)
                                .spacing([18.0, 8.0])
                                .show(ui, |ui| {
                                    ui.label(RichText::new("Klip kaydet:").color(TEXT_MUTED));
                                    let lbl = if self.capturing_save_key {
                                        "Tuşlara basın… (Esc: iptal)".to_string()
                                    } else {
                                        self.draft.hotkeys.save_clip.clone()
                                    };
                                    let btn = egui::Button::new(
                                        RichText::new(lbl).monospace().color(
                                            if self.capturing_save_key {
                                                ACCENT_TEAL
                                            } else {
                                                TEXT_PRIMARY
                                            },
                                        ),
                                    )
                                    .fill(BG_CARD_HOVER)
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        if self.capturing_save_key {
                                            ACCENT_TEAL
                                        } else {
                                            BORDER_STRONG
                                        },
                                    ));
                                    if ui.add(btn).clicked() {
                                        self.capturing_save_key = !self.capturing_save_key;
                                        self.capturing_toggle_key = false;
                                    }
                                    ui.end_row();

                                    ui.label(
                                        RichText::new("Replay başlat / durdur:").color(TEXT_MUTED),
                                    );
                                    let lbl = if self.capturing_toggle_key {
                                        "Tuşlara basın… (Esc: iptal)".to_string()
                                    } else {
                                        self.draft.hotkeys.toggle_replay.clone()
                                    };
                                    let btn = egui::Button::new(
                                        RichText::new(lbl).monospace().color(
                                            if self.capturing_toggle_key {
                                                ACCENT_TEAL
                                            } else {
                                                TEXT_PRIMARY
                                            },
                                        ),
                                    )
                                    .fill(BG_CARD_HOVER)
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        if self.capturing_toggle_key {
                                            ACCENT_TEAL
                                        } else {
                                            BORDER_STRONG
                                        },
                                    ));
                                    if ui.add(btn).clicked() {
                                        self.capturing_toggle_key = !self.capturing_toggle_key;
                                        self.capturing_save_key = false;
                                    }
                                    ui.end_row();
                                });
                        });

                        ui.add_space(10.0);

                        // GENEL VE BİLDİRİMLER
                        section_card_frame().show(ui, |ui| {
                            ui.label(
                                RichText::new("GENEL VE BİLDİRİMLER")
                                    .size(11.5)
                                    .strong()
                                    .color(ACCENT_TEAL),
                            );
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new("Kayıt klasörü:").color(TEXT_MUTED));
                                ui.label(
                                    RichText::new(
                                        self.draft.general.clips_dir.display().to_string(),
                                    )
                                    .color(TEXT_PRIMARY),
                                );
                                if ui.button("Seç…").clicked() {
                                    if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                        self.draft.general.clips_dir = dir;
                                    }
                                }
                            });
                            ui.checkbox(
                                &mut self.draft.general.notifications_enabled,
                                "Klip kaydedildiğinde bildirim göster",
                            );
                            ui.horizontal_wrapped(|ui| {
                                let cur_sound = self
                                    .draft
                                    .general
                                    .notification_sound_path
                                    .as_deref()
                                    .and_then(|p| p.file_name())
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("Varsayılan sistem sesi");
                                ui.label(RichText::new("Bildirim sesi:").color(TEXT_MUTED));
                                ui.label(RichText::new(cur_sound).color(TEXT_PRIMARY));
                                if ui.button("Ses Seç…").clicked() {
                                    if let Some(f) = rfd::FileDialog::new()
                                        .add_filter("Ses", &["wav", "mp3", "ogg", "m4a"])
                                        .pick_file()
                                    {
                                        self.draft.general.notification_sound_path = Some(f);
                                    }
                                }
                                if let Some(snd) =
                                    self.draft.general.notification_sound_path.clone()
                                {
                                    if ui.button("Test Et").clicked() {
                                        thread::spawn(move || {
                                            let _ = notify::play_notification_sound(&snd);
                                        });
                                    }
                                    if ui.button("Temizle").clicked() {
                                        self.draft.general.notification_sound_path = None;
                                    }
                                }
                            });
                            ui.checkbox(
                                &mut self.draft.general.autostart_replay,
                                "Servis açılışında kaydı otomatik başlat",
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("Tamamen yerel, çevrimdışı ve telemetrisiz.")
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        });

                        if let Some(err) = &self.error {
                            ui.add_space(6.0);
                            ui.label(RichText::new(err).color(Color32::from_rgb(0xfc, 0xa5, 0xa5)));
                        }
                    });

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let cancel_btn = egui::Button::new("Vazgeç")
                        .fill(BG_CARD_HOVER)
                        .stroke(Stroke::new(1.0_f32, BORDER_STRONG));
                    if ui.add(cancel_btn).clicked() {
                        outcome = PrefsOutcome::Cancelled;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let save_btn = egui::Button::new(
                            RichText::new("Kaydet").strong().color(TEXT_ON_ACCENT),
                        )
                        .fill(ACCENT_TEAL)
                        .min_size(egui::vec2(104.0, 34.0));
                        if ui.add(save_btn).clicked() {
                            match self.draft.save_to(config_path) {
                                Ok(()) => {
                                    outcome = PrefsOutcome::Saved(self.draft.clone());
                                }
                                Err(e) => {
                                    self.error = Some(format!("Kaydedilemedi: {e}"));
                                }
                            }
                        }
                    });
                });
            });

        if !open && matches!(outcome, PrefsOutcome::None) {
            outcome = PrefsOutcome::Cancelled;
        }
        outcome
    }
}
