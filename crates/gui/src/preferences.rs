use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use rustrec_core::{
    AppConfig, CaptureTarget, HudPosition, QualityPreset, ReplayStorage, Resolution, VideoCodec,
};
use rustrec_recorder::discover::{self, AudioDeviceInfo, MonitorInfo, SystemCapabilities};

use crate::ipc_client;
use crate::keybind::build_keybind_row;

struct DiscoveryPayload {
    caps: Option<SystemCapabilities>,
    monitors: Vec<MonitorInfo>,
    audio_devices: Vec<AudioDeviceInfo>,
}

const FPS_OPTIONS: [u32; 3] = [30, 60, 120];
const RESOLUTIONS: [(u32, u32, &str); 4] = [
    (0, 0, "Ekran Çözünürlüğü (Otomatik)"),
    (1920, 1080, "1920×1080"),
    (2560, 1440, "2560×1440"),
    (1280, 720, "1280×720"),
];
const CODECS: [VideoCodec; 4] = [
    VideoCodec::Auto,
    VideoCodec::H264,
    VideoCodec::Hevc,
    VideoCodec::Av1,
];
const QUALITIES: [(QualityPreset, &str); 4] = [
    (QualityPreset::Medium, "Orta"),
    (QualityPreset::High, "Yüksek"),
    (QualityPreset::VeryHigh, "Çok Yüksek"),
    (QualityPreset::Ultra, "Ultra"),
];
const AUDIO_BITRATES: [u32; 4] = [96, 128, 160, 192];
const AUDIO_CODECS: [&str; 2] = ["opus", "aac"];

fn format_sound_subtitle(path: Option<&Path>) -> String {
    match path {
        Some(p) => p
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| p.to_string_lossy().into_owned()),
        None => "Varsayılan / Sessiz".to_string(),
    }
}

pub fn show_preferences_dialog(
    parent: &adw::ApplicationWindow,
    config_path: PathBuf,
    socket_path: PathBuf,
    on_saved: Rc<dyn Fn(AppConfig)>,
) {
    let initial = AppConfig::load_or_create(&config_path).unwrap_or_default();
    let clips_dir_state = Rc::new(RefCell::new(initial.general.clips_dir.clone()));
    let sound_path_state = Rc::new(RefCell::new(initial.general.notification_sound_path.clone()));

    let dialog = adw::PreferencesDialog::builder()
        .title("Ayarlar")
        .content_width(600)
        .content_height(640)
        .build();

    // --- Sekme 1: Kayıt ---
    let rec_page = adw::PreferencesPage::builder()
        .title("Kayıt")
        .icon_name("camera-video-symbolic")
        .build();

    let rec_group = adw::PreferencesGroup::builder()
        .title("Anlık Tekrar Tamponu")
        .description("Arka planda sürekli tutulan anlık tekrar kaydının görüntü ve tampon ayarları.")
        .build();

    let replay_adj = gtk4::Adjustment::new(
        f64::from(initial.recorder.replay_seconds),
        5.0,
        3600.0,
        15.0,
        60.0,
        0.0,
    );
    let replay_row = adw::SpinRow::builder()
        .title("Tampon süresi (saniye)")
        .adjustment(&replay_adj)
        .build();
    rec_group.add(&replay_row);

    let fps_model = gtk4::StringList::new(&["30 FPS", "60 FPS", "120 FPS"]);
    let fps_row = adw::ComboRow::builder()
        .title("Kare hızı")
        .model(&fps_model)
        .selected(
            FPS_OPTIONS
                .iter()
                .position(|&f| f == initial.recorder.fps)
                .unwrap_or(1) as u32,
        )
        .build();
    rec_group.add(&fps_row);

    let res_labels: Vec<&str> = RESOLUTIONS.iter().map(|(_, _, l)| *l).collect();
    let res_model = gtk4::StringList::new(&res_labels);
    let res_row = adw::ComboRow::builder()
        .title("Çözünürlük")
        .model(&res_model)
        .selected(
            RESOLUTIONS
                .iter()
                .position(|(w, h, _)| {
                    *w == initial.recorder.resolution.width
                        && *h == initial.recorder.resolution.height
                })
                .unwrap_or(0) as u32,
        )
        .build();
    rec_group.add(&res_row);

    let codec_model = gtk4::StringList::new(&["Otomatik", "H.264", "HEVC", "AV1"]);
    let codec_row = adw::ComboRow::builder()
        .title("Video kodlayıcı")
        .model(&codec_model)
        .selected(
            CODECS
                .iter()
                .position(|&c| c == initial.recorder.codec)
                .unwrap_or(0) as u32,
        )
        .build();
    rec_group.add(&codec_row);

    let quality_labels: Vec<&str> = QUALITIES.iter().map(|(_, l)| *l).collect();
    let quality_model = gtk4::StringList::new(&quality_labels);
    let quality_row = adw::ComboRow::builder()
        .title("Kalite")
        .model(&quality_model)
        .selected(
            QUALITIES
                .iter()
                .position(|(q, _)| *q == initial.recorder.quality)
                .unwrap_or(2) as u32,
        )
        .build();
    rec_group.add(&quality_row);

    let storage_model = gtk4::StringList::new(&["RAM (Önerilen)", "Disk"]);
    let storage_row = adw::ComboRow::builder()
        .title("Tampon depolama")
        .model(&storage_model)
        .selected(match initial.recorder.replay_storage {
            ReplayStorage::Ram => 0,
            ReplayStorage::Disk => 1,
        })
        .build();
    rec_group.add(&storage_row);

    let target_values = Rc::new(RefCell::new(vec![
        CaptureTarget::Screen,
        CaptureTarget::Portal,
    ]));
    let target_model = gtk4::StringList::new(&["Varsayılan Ekran", "Wayland Portalı"]);
    let target_row = adw::ComboRow::builder()
        .title("Yakalama kaynağı")
        .model(&target_model)
        .selected(match initial.recorder.capture_target {
            CaptureTarget::Portal => 1,
            _ => 0,
        })
        .build();
    rec_group.add(&target_row);

    let cursor_row = adw::SwitchRow::builder()
        .title("İmleci kaydet")
        .active(initial.recorder.record_cursor)
        .build();
    rec_group.add(&cursor_row);

    let restart_row = adw::SwitchRow::builder()
        .title("Kayıt sonrası tamponu temizle")
        .subtitle("Klip kaydedildikten sonra tamponu sıfırlar.")
        .active(initial.recorder.restart_replay_on_save)
        .build();
    rec_group.add(&restart_row);

    let rec_save_btn = gtk4::Button::builder()
        .label("Kaydet")
        .halign(gtk4::Align::End)
        .css_classes(["suggested-action"])
        .margin_top(12)
        .build();
    rec_group.add(&rec_save_btn);

    rec_page.add(&rec_group);
    dialog.add(&rec_page);

    // --- Sekme 2: Ses ---
    let audio_page = adw::PreferencesPage::builder()
        .title("Ses")
        .icon_name("audio-speakers-symbolic")
        .build();

    let desktop_group = adw::PreferencesGroup::builder()
        .title("Kanal 1 — Oyun / Masaüstü")
        .build();
    let desktop_enabled = adw::SwitchRow::builder()
        .title("Etkin")
        .active(initial.audio.desktop.enabled)
        .build();
    let desktop_ids = Rc::new(RefCell::new(vec!["default_output".to_string()]));
    let desktop_model = gtk4::StringList::new(&["Varsayılan Çıkış"]);
    if initial.audio.desktop.source != "default_output"
        && !initial.audio.desktop.source.trim().is_empty()
    {
        desktop_ids
            .borrow_mut()
            .push(initial.audio.desktop.source.clone());
        desktop_model.append(&initial.audio.desktop.source);
    }
    let desktop_row = adw::ComboRow::builder()
        .title("Ses kaynağı")
        .model(&desktop_model)
        .selected(if desktop_ids.borrow().len() > 1 { 1 } else { 0 })
        .build();
    desktop_group.add(&desktop_enabled);
    desktop_group.add(&desktop_row);
    audio_page.add(&desktop_group);

    let mic_group = adw::PreferencesGroup::builder()
        .title("Kanal 2 — Mikrofon")
        .build();
    let mic_enabled = adw::SwitchRow::builder()
        .title("Etkin")
        .active(initial.audio.microphone.enabled)
        .build();
    let mic_ids = Rc::new(RefCell::new(vec!["default_input".to_string()]));
    let mic_model = gtk4::StringList::new(&["Varsayılan Giriş"]);
    if initial.audio.microphone.source != "default_input"
        && !initial.audio.microphone.source.trim().is_empty()
    {
        mic_ids
            .borrow_mut()
            .push(initial.audio.microphone.source.clone());
        mic_model.append(&initial.audio.microphone.source);
    }
    let mic_row = adw::ComboRow::builder()
        .title("Mikrofon kaynağı")
        .model(&mic_model)
        .selected(if mic_ids.borrow().len() > 1 { 1 } else { 0 })
        .build();
    mic_group.add(&mic_enabled);
    mic_group.add(&mic_row);
    audio_page.add(&mic_group);

    let enc_group = adw::PreferencesGroup::builder()
        .title("Ses Kodlama")
        .build();
    let audio_codec_model = gtk4::StringList::new(&["Opus", "AAC"]);
    let audio_codec_row = adw::ComboRow::builder()
        .title("Ses kodlayıcı")
        .model(&audio_codec_model)
        .selected(if initial.audio.audio_codec.eq_ignore_ascii_case("aac") {
            1
        } else {
            0
        })
        .build();
    let bitrate_model = gtk4::StringList::new(&["96 kbps", "128 kbps", "160 kbps", "192 kbps"]);
    let bitrate_row = adw::ComboRow::builder()
        .title("Ses bit hızı")
        .model(&bitrate_model)
        .selected(
            AUDIO_BITRATES
                .iter()
                .position(|&b| b == initial.audio.audio_bitrate_kbps)
                .unwrap_or(1) as u32,
        )
        .build();
    let audio_save_btn = gtk4::Button::builder()
        .label("Kaydet")
        .halign(gtk4::Align::End)
        .css_classes(["suggested-action"])
        .margin_top(12)
        .build();
    enc_group.add(&audio_codec_row);
    enc_group.add(&bitrate_row);
    enc_group.add(&audio_save_btn);
    audio_page.add(&enc_group);
    dialog.add(&audio_page);

    // --- Sekme 3: Genel ---
    let general_page = adw::PreferencesPage::builder()
        .title("Genel")
        .icon_name("preferences-system-symbolic")
        .build();

    let storage_group = adw::PreferencesGroup::builder()
        .title("Kütüphane")
        .build();

    let folder_row = adw::ActionRow::builder()
        .title("Klip klasörü")
        .subtitle(initial.general.clips_dir.to_string_lossy().as_ref())
        .build();
    let pick_btn = gtk4::Button::builder()
        .label("Seç")
        .valign(gtk4::Align::Center)
        .build();
    {
        let parent_clone = parent.clone();
        let clips_dir_state = Rc::clone(&clips_dir_state);
        let folder_row_clone = folder_row.clone();
        pick_btn.connect_clicked(move |_| {
            let file_dialog = gtk4::FileDialog::builder()
                .title("Klip Klasörü Seç")
                .build();
            let clips_dir_state = Rc::clone(&clips_dir_state);
            let folder_row_clone = folder_row_clone.clone();
            file_dialog.select_folder(Some(&parent_clone), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(path) = file.path() {
                        folder_row_clone.set_subtitle(&path.to_string_lossy());
                        *clips_dir_state.borrow_mut() = path;
                    }
                }
            });
        });
    }
    folder_row.add_suffix(&pick_btn);
    storage_group.add(&folder_row);

    let sep_model = gtk4::StringList::new(&["Tire (-)", "Nokta (.)"]);
    let sep_is_dot = initial.naming.date_separator == ".";
    let sep_row = adw::ComboRow::builder()
        .title("Dosya adı tarih ayırıcısı")
        .subtitle(if sep_is_dot {
            "Örnek: Oyun-21.12.26-23:04.mp4"
        } else {
            "Örnek: Oyun-21-12-26-23:04.mp4"
        })
        .model(&sep_model)
        .selected(if sep_is_dot { 1 } else { 0 })
        .build();
    sep_row.connect_selected_notify(|row| {
        row.set_subtitle(if row.selected() == 1 {
            "Örnek: Oyun-21.12.26-23:04.mp4"
        } else {
            "Örnek: Oyun-21-12-26-23:04.mp4"
        });
    });
    storage_group.add(&sep_row);
    general_page.add(&storage_group);

    let save_hotkey_state = Rc::new(RefCell::new(initial.hotkeys.save_clip.clone()));
    let toggle_hotkey_state = Rc::new(RefCell::new(initial.hotkeys.toggle_replay.clone()));

    let hotkey_group = adw::PreferencesGroup::builder()
        .title("Kısayollar")
        .description(
            "Wayland kısayol yöneticisine \"rustrec save\" komutunu da bağlayabilirsiniz.",
        )
        .build();
    let save_hotkey_row =
        build_keybind_row("Klip kaydet", &initial.hotkeys.save_clip, Rc::clone(&save_hotkey_state));
    let toggle_hotkey_row = build_keybind_row(
        "Kaydı başlat / durdur",
        &initial.hotkeys.toggle_replay,
        Rc::clone(&toggle_hotkey_state),
    );
    let hypr_hint = adw::ActionRow::builder()
        .title("Hyprland örneği")
        .subtitle("bind = ALT, F10, exec, rustrec save")
        .build();
    hotkey_group.add(&save_hotkey_row);
    hotkey_group.add(&toggle_hotkey_row);
    hotkey_group.add(&hypr_hint);
    general_page.add(&hotkey_group);

    // --- Bildirimler (R4: Özel bildirim sesi) ---
    let notify_group = adw::PreferencesGroup::builder()
        .title("Bildirimler")
        .build();
    let notify_row = adw::SwitchRow::builder()
        .title("Masaüstü bildirimleri")
        .subtitle("Yalnızca klip kaydedildiğinde masaüstü bildirimi gösterir.")
        .active(initial.general.notifications_enabled)
        .build();
    notify_group.add(&notify_row);

    let has_initial_sound = initial.general.notification_sound_path.is_some();
    let sound_row = adw::ActionRow::builder()
        .title("Bildirim sesi")
        .subtitle(format_sound_subtitle(
            initial.general.notification_sound_path.as_deref(),
        ))
        .build();
    if let Some(ref p) = initial.general.notification_sound_path {
        sound_row.set_tooltip_text(Some(&p.to_string_lossy()));
    }

    let sound_pick_btn = gtk4::Button::builder()
        .label("Seç")
        .tooltip_text("Özel bildirim ses dosyası seç")
        .valign(gtk4::Align::Center)
        .build();
    let sound_test_btn = gtk4::Button::builder()
        .label("Test Et")
        .tooltip_text("Seçili bildirim sesini çal")
        .valign(gtk4::Align::Center)
        .sensitive(has_initial_sound)
        .build();
    let sound_clear_btn = gtk4::Button::builder()
        .label("Temizle")
        .tooltip_text("Özel bildirim sesini kaldır")
        .valign(gtk4::Align::Center)
        .sensitive(has_initial_sound)
        .build();

    let sound_actions = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .valign(gtk4::Align::Center)
        .build();
    sound_actions.append(&sound_pick_btn);
    sound_actions.append(&sound_test_btn);
    sound_actions.append(&sound_clear_btn);
    sound_row.add_suffix(&sound_actions);
    notify_group.add(&sound_row);

    {
        let parent_clone = parent.clone();
        let sound_path_state = Rc::clone(&sound_path_state);
        let sound_row = sound_row.clone();
        let sound_test_btn = sound_test_btn.clone();
        let sound_clear_btn = sound_clear_btn.clone();
        sound_pick_btn.connect_clicked(move |_| {
            let audio_filter = gtk4::FileFilter::new();
            audio_filter.set_name(Some("Ses Dosyaları (*.wav, *.ogg, *.mp3, *.flac)"));
            for ext in ["wav", "ogg", "mp3", "flac"] {
                audio_filter.add_suffix(ext);
            }
            let all_filter = gtk4::FileFilter::new();
            all_filter.set_name(Some("Tüm Dosyalar"));
            all_filter.add_pattern("*");

            let filters = gio::ListStore::new::<gtk4::FileFilter>();
            filters.append(&audio_filter);
            filters.append(&all_filter);

            let file_dialog = gtk4::FileDialog::builder()
                .title("Bildirim Sesi Seç")
                .filters(&filters)
                .default_filter(&audio_filter)
                .build();

            let sound_path_state = Rc::clone(&sound_path_state);
            let sound_row = sound_row.clone();
            let sound_test_btn = sound_test_btn.clone();
            let sound_clear_btn = sound_clear_btn.clone();
            file_dialog.open(Some(&parent_clone), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(path) = file.path() {
                        sound_row.set_subtitle(&format_sound_subtitle(Some(&path)));
                        sound_row.set_tooltip_text(Some(&path.to_string_lossy()));
                        sound_test_btn.set_sensitive(true);
                        sound_clear_btn.set_sensitive(true);
                        *sound_path_state.borrow_mut() = Some(path);
                    }
                }
            });
        });
    }

    {
        let sound_path_state = Rc::clone(&sound_path_state);
        let dialog_weak = dialog.downgrade();
        sound_test_btn.connect_clicked(move |_| {
            let Some(path) = sound_path_state.borrow().clone() else {
                return;
            };
            let (tx, rx) = mpsc::channel::<Result<(), String>>();
            thread::spawn(move || {
                let res = rustrec_daemon::notify::play_notification_sound(&path);
                let _ = tx.send(res);
            });
            let dialog_weak = dialog_weak.clone();
            glib::timeout_add_local(Duration::from_millis(60), move || {
                let Some(dlg) = dialog_weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                match rx.try_recv() {
                    Ok(Ok(())) => glib::ControlFlow::Break,
                    Ok(Err(err)) => {
                        dlg.add_toast(adw::Toast::new(&format!("Ses çalınamadı: {err}")));
                        glib::ControlFlow::Break
                    }
                    Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
                }
            });
        });
    }

    {
        let sound_path_state = Rc::clone(&sound_path_state);
        let sound_row = sound_row.clone();
        let sound_test_btn = sound_test_btn.clone();
        let sound_clear_btn_clone = sound_clear_btn.clone();
        sound_clear_btn.connect_clicked(move |_| {
            *sound_path_state.borrow_mut() = None;
            sound_row.set_subtitle(&format_sound_subtitle(None));
            sound_row.set_tooltip_text(None);
            sound_test_btn.set_sensitive(false);
            sound_clear_btn_clone.set_sensitive(false);
        });
    }

    general_page.add(&notify_group);

    let hud_group = adw::PreferencesGroup::builder()
        .title("Oyun İçi Gösterge (HUD)")
        .description("Wayland üzerinde oyun tıklamalarını engellemeyen şeffaf durum göstergesi.")
        .build();
    let hud_enabled_row = adw::SwitchRow::builder()
        .title("Şeffaf oyun içi göstergeyi aç")
        .subtitle("Klip kaydedildiğinde köşede kısa süreli bildirim gösterir.")
        .active(initial.general.hud_overlay_enabled)
        .build();
    let hud_pos_model = gtk4::StringList::new(&["Sağ Üst", "Sol Üst", "Sağ Alt", "Sol Alt"]);
    let hud_pos_row = adw::ComboRow::builder()
        .title("Gösterge konumu")
        .model(&hud_pos_model)
        .selected(match initial.general.hud_position {
            HudPosition::TopRight => 0,
            HudPosition::TopLeft => 1,
            HudPosition::BottomRight => 2,
            HudPosition::BottomLeft => 3,
        })
        .build();
    hud_group.add(&hud_enabled_row);
    hud_group.add(&hud_pos_row);
    general_page.add(&hud_group);

    let behavior_group = adw::PreferencesGroup::builder()
        .title("Servis ve Başlangıç")
        .build();
    let autostart_row = adw::SwitchRow::builder()
        .title("Servis açılışında kaydı otomatik başlat")
        .subtitle("Arka plan servisi başladığında anlık tekrar kaydını otomatik açar.")
        .active(initial.general.autostart_replay)
        .build();
    let general_save_btn = gtk4::Button::builder()
        .label("Kaydet")
        .halign(gtk4::Align::End)
        .css_classes(["suggested-action"])
        .margin_top(12)
        .build();
    behavior_group.add(&autostart_row);
    behavior_group.add(&general_save_btn);
    general_page.add(&behavior_group);

    dialog.add(&general_page);

    // Arka planda monitör, ses cihazı ve kodlayıcı keşfi (UI iş parçacığı bloklanmaz)
    let (tx, rx) = mpsc::channel::<DiscoveryPayload>();
    let info_cache = initial
        .general
        .thumbnail_cache_dir
        .parent()
        .map(|p| p.join("gsr-info.json"));
    thread::spawn(move || {
        let caps = info_cache
            .as_deref()
            .and_then(|p| discover::query_system_info_cached(p).ok());
        let monitors = discover::list_monitors().unwrap_or_default();
        let audio_devices = discover::list_audio_devices().unwrap_or_default();
        let _ = tx.send(DiscoveryPayload {
            caps,
            monitors,
            audio_devices,
        });
    });

    {
        let dialog_weak = dialog.downgrade();
        let codec_model = codec_model.clone();
        let target_model = target_model.clone();
        let target_values = Rc::clone(&target_values);
        let target_row = target_row.clone();
        let desktop_ids = Rc::clone(&desktop_ids);
        let desktop_model = desktop_model.clone();
        let desktop_row = desktop_row.clone();
        let mic_ids = Rc::clone(&mic_ids);
        let mic_model = mic_model.clone();
        let mic_row = mic_row.clone();
        let init_target = initial.recorder.capture_target.clone();
        let init_desktop = initial.audio.desktop.source.clone();
        let init_mic = initial.audio.microphone.source.clone();

        glib::timeout_add_local(Duration::from_millis(80), move || {
            if dialog_weak.upgrade().is_none() {
                return glib::ControlFlow::Break;
            }
            match rx.try_recv() {
            Ok(payload) => {
                if let Some(caps) = payload.caps {
                    let labels = ["Otomatik", "H.264", "HEVC", "AV1"];
                    let updated: Vec<String> = CODECS
                        .iter()
                        .zip(labels.iter())
                        .map(|(&c, &label)| {
                            if c == VideoCodec::Auto || caps.supports_codec(c) {
                                label.to_string()
                            } else {
                                format!("{label} (Desteklenmiyor)")
                            }
                        })
                        .collect();
                    for (idx, text) in updated.iter().enumerate() {
                        codec_model.splice(idx as u32, 1, &[text.as_str()]);
                    }
                }

                // Monitörleri ekle
                for mon in payload.monitors {
                    let target = CaptureTarget::Monitor(mon.name.clone());
                    let label = format!("{} ({}×{})", mon.name, mon.width, mon.height);
                    target_values.borrow_mut().push(target);
                    target_model.append(&label);
                }
                if let Some(pos) = target_values
                    .borrow()
                    .iter()
                    .position(|t| t == &init_target)
                {
                    target_row.set_selected(pos as u32);
                }

                // Ses cihazlarını doldur
                for dev in payload.audio_devices {
                    if dev.is_default {
                        continue;
                    }
                    if dev.is_input {
                        if !mic_ids.borrow().contains(&dev.id) {
                            mic_ids.borrow_mut().push(dev.id);
                            mic_model.append(&dev.description);
                        }
                    } else if !desktop_ids.borrow().contains(&dev.id) {
                        desktop_ids.borrow_mut().push(dev.id);
                        desktop_model.append(&dev.description);
                    }
                }
                if let Some(pos) = desktop_ids.borrow().iter().position(|id| id == &init_desktop) {
                    desktop_row.set_selected(pos as u32);
                }
                if let Some(pos) = mic_ids.borrow().iter().position(|id| id == &init_mic) {
                    mic_row.set_selected(pos as u32);
                }

                glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    // Ortak kaydetme aksiyonu (her sekmedeki Kaydet düğmesi aynı işlemi çağırır)
    let dialog_clone = dialog.clone();
    let do_save: Rc<dyn Fn()> = Rc::new(move || {
        let mut cfg = AppConfig::load_or_create(&config_path).unwrap_or_default();
        cfg.recorder.replay_seconds = replay_row.value().round() as u32;
        cfg.recorder.fps = FPS_OPTIONS
            .get(fps_row.selected() as usize)
            .copied()
            .unwrap_or(60);
        let (w, h, _) = RESOLUTIONS
            .get(res_row.selected() as usize)
            .copied()
            .unwrap_or((0, 0, ""));
        cfg.recorder.resolution = Resolution {
            width: w,
            height: h,
        };
        cfg.recorder.codec = CODECS
            .get(codec_row.selected() as usize)
            .copied()
            .unwrap_or(VideoCodec::Auto);
        cfg.recorder.quality = QUALITIES
            .get(quality_row.selected() as usize)
            .map(|(q, _)| *q)
            .unwrap_or(QualityPreset::VeryHigh);
        cfg.recorder.replay_storage = if storage_row.selected() == 1 {
            ReplayStorage::Disk
        } else {
            ReplayStorage::Ram
        };
        cfg.recorder.capture_target = target_values
            .borrow()
            .get(target_row.selected() as usize)
            .cloned()
            .unwrap_or(CaptureTarget::Screen);
        cfg.recorder.record_cursor = cursor_row.is_active();
        cfg.recorder.restart_replay_on_save = restart_row.is_active();

        cfg.audio.desktop.enabled = desktop_enabled.is_active();
        if let Some(src) = desktop_ids.borrow().get(desktop_row.selected() as usize) {
            cfg.audio.desktop.source = src.clone();
        }
        cfg.audio.microphone.enabled = mic_enabled.is_active();
        if let Some(src) = mic_ids.borrow().get(mic_row.selected() as usize) {
            cfg.audio.microphone.source = src.clone();
        }
        cfg.audio.audio_codec = AUDIO_CODECS
            .get(audio_codec_row.selected() as usize)
            .copied()
            .unwrap_or("opus")
            .to_string();
        cfg.audio.audio_bitrate_kbps = AUDIO_BITRATES
            .get(bitrate_row.selected() as usize)
            .copied()
            .unwrap_or(128);

        cfg.general.clips_dir = clips_dir_state.borrow().clone();
        cfg.naming.date_separator = if sep_row.selected() == 1 {
            ".".to_string()
        } else {
            "-".to_string()
        };
        cfg.hotkeys.save_clip = save_hotkey_state.borrow().trim().to_string();
        cfg.hotkeys.toggle_replay = toggle_hotkey_state.borrow().trim().to_string();
        cfg.general.notifications_enabled = notify_row.is_active();
        cfg.general.notification_sound_path = sound_path_state.borrow().clone();
        cfg.general.hud_overlay_enabled = hud_enabled_row.is_active();
        cfg.general.hud_position = match hud_pos_row.selected() {
            1 => HudPosition::TopLeft,
            2 => HudPosition::BottomRight,
            3 => HudPosition::BottomLeft,
            _ => HudPosition::TopRight,
        };
        cfg.general.autostart_replay = autostart_row.is_active();

        if let Err(err) = cfg.save_to(&config_path) {
            let toast = adw::Toast::new(&format!("Ayarlar kaydedilemedi: {err}"));
            dialog_clone.add_toast(toast);
            return;
        }

        let sock = socket_path.clone();
        thread::spawn(move || {
            let _ = ipc_client::reload_config(&sock);
        });

        on_saved(cfg);
        dialog_clone.close();
    });

    for btn in [&rec_save_btn, &audio_save_btn, &general_save_btn] {
        let do_save = Rc::clone(&do_save);
        btn.connect_clicked(move |_| {
            do_save();
        });
    }

    dialog.present(Some(parent));
}
