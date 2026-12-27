use std::cell::{Cell, RefCell};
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
    normalize_app_match_key, parse_app_list, AppConfig, CaptureTarget, ContainerFormat,
    DesktopAudioMode, HudPosition, QualityPreset, ReplayStorage, Resolution, VideoCodec,
};
use rustrec_recorder::discover::{self, AudioDeviceInfo, MonitorInfo, SystemCapabilities};

use crate::desktop_integration;
use crate::ipc_client;
use crate::keybind::build_keybind_control;

struct DiscoveryPayload {
    caps: Option<SystemCapabilities>,
    monitors: Vec<MonitorInfo>,
    audio_devices: Vec<AudioDeviceInfo>,
    audio_apps: Vec<String>,
}

const FPS_OPTIONS: [u32; 3] = [30, 60, 120];
const RESOLUTIONS: [(u32, u32, &str); 5] = [
    (0, 0, "Ekran Çözünürlüğü (Otomatik)"),
    (1280, 720, "1280×720 (HD)"),
    (1920, 1080, "1920×1080 (FHD)"),
    (2560, 1440, "2560×1440 (2K)"),
    (3840, 2160, "3840×2160 (4K)"),
];
const CODECS: [VideoCodec; 4] = [
    VideoCodec::Auto,
    VideoCodec::H264,
    VideoCodec::Hevc,
    VideoCodec::Av1,
];
const QUALITIES: [QualityPreset; 4] = [
    QualityPreset::Medium,
    QualityPreset::High,
    QualityPreset::VeryHigh,
    QualityPreset::Ultra,
];
const AUDIO_BITRATES: [u32; 4] = [96, 128, 160, 192];
const DISCORD_AUDIO_BITRATES: [u32; 3] = [64, 96, 128];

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

fn format_date_example(dot: bool) -> &'static str {
    if dot {
        "Örnek: Oyun-23.12.26-14:30.mp4"
    } else {
        "Örnek: Oyun-23-12-26-14:30.mp4"
    }
}

fn make_tab_banner(icon_name: &str, title: &str, description: &str) -> gtk4::Box {
    let banner = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(12)
        .css_classes(["settings-tab-banner"])
        .build();

    let icon = gtk4::Image::builder()
        .icon_name(icon_name)
        .pixel_size(18)
        .valign(gtk4::Align::Start)
        .margin_top(2)
        .css_classes(["settings-tab-banner-icon"])
        .build();

    let text_col = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(2)
        .hexpand(true)
        .build();
    text_col.append(
        &gtk4::Label::builder()
            .label(title)
            .xalign(0.0)
            .css_classes(["settings-tab-banner-title"])
            .build(),
    );
    if !description.is_empty() {
        text_col.append(
            &gtk4::Label::builder()
                .label(description)
                .xalign(0.0)
                .wrap(true)
                .css_classes(["settings-tab-banner-desc"])
                .build(),
        );
    }

    banner.append(&icon);
    banner.append(&text_col);
    banner
}

fn make_section_label(text: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .xalign(0.0)
        .css_classes(["settings-section-label"])
        .build()
}

fn make_card() -> gtk4::Box {
    gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .css_classes(["settings-card"])
        .build()
}

fn make_row(title: &str, description: &str, control: &impl IsA<gtk4::Widget>, first: bool) -> (gtk4::Box, gtk4::Label) {
    let mut classes = vec!["settings-row"];
    if !first {
        classes.push("settings-row-sep");
    }
    let row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(16)
        .css_classes(classes)
        .build();

    let text_col = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(2)
        .hexpand(true)
        .valign(gtk4::Align::Center)
        .build();
    text_col.append(
        &gtk4::Label::builder()
            .label(title)
            .xalign(0.0)
            .css_classes(["settings-row-title"])
            .build(),
    );
    let desc_lbl = gtk4::Label::builder()
        .label(description)
        .xalign(0.0)
        .wrap(true)
        .css_classes(["settings-row-desc"])
        .build();
    if !description.is_empty() {
        text_col.append(&desc_lbl);
    }

    row.append(&text_col);
    control.set_valign(gtk4::Align::Center);
    row.append(control);
    (row, desc_lbl)
}

fn make_segmented_pills<T: Copy + PartialEq + 'static>(
    options: &[(T, &str)],
    initial: T,
    on_change: Rc<dyn Fn(T)>,
) -> (gtk4::Box, Vec<(T, gtk4::ToggleButton)>) {
    let seg_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(2)
        .css_classes(["settings-seg-box"])
        .valign(gtk4::Align::Center)
        .build();

    let mut group_head: Option<gtk4::ToggleButton> = None;
    let mut buttons = Vec::with_capacity(options.len());
    for &(val, label) in options {
        let btn = gtk4::ToggleButton::builder()
            .label(label)
            .css_classes(["settings-seg-btn"])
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

fn make_tab_page() -> (gtk4::ScrolledWindow, gtk4::Box) {
    let body = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(10)
        .css_classes(["settings-scroll-body"])
        .build();
    let scroll = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vscrollbar_policy(gtk4::PolicyType::Automatic)
        .vexpand(true)
        .child(&body)
        .build();
    (scroll, body)
}

pub fn show_preferences_dialog(
    parent: &adw::ApplicationWindow,
    config_path: PathBuf,
    socket_path: PathBuf,
    on_saved: Rc<dyn Fn(AppConfig)>,
) {
    let initial = AppConfig::load_or_create(&config_path).unwrap_or_default();

    // Düzenlenebilir durumlar
    let replay_secs_state = Rc::new(Cell::new(initial.recorder.replay_seconds));
    let fps_state = Rc::new(Cell::new(initial.recorder.fps));
    let codec_state = Rc::new(Cell::new(initial.recorder.codec));
    let quality_state = Rc::new(Cell::new(initial.recorder.quality));
    let container_state = Rc::new(Cell::new(initial.recorder.container));
    let storage_state = Rc::new(Cell::new(initial.recorder.replay_storage));
    let audio_codec_state = Rc::new(RefCell::new(if initial.audio.audio_codec.eq_ignore_ascii_case("aac") {
        "aac".to_string()
    } else {
        "opus".to_string()
    }));
    let audio_bitrate_state = Rc::new(Cell::new(initial.audio.audio_bitrate_kbps));
    let desktop_mode_state = Rc::new(Cell::new(initial.audio.desktop_mode));
    let save_hotkey_state = Rc::new(RefCell::new(initial.hotkeys.save_clip.clone()));
    let toggle_hotkey_state = Rc::new(RefCell::new(initial.hotkeys.toggle_replay.clone()));
    let mute_mic_hotkey_state = Rc::new(RefCell::new(initial.hotkeys.toggle_mic_mute.clone()));
    let sound_path_state = Rc::new(RefCell::new(initial.general.notification_sound_path.clone()));
    let hud_pos_state = Rc::new(Cell::new(initial.general.hud_position));
    let discord_mb_state = Rc::new(Cell::new(initial.export.discord_target_mb));
    let discord_kbps_state = Rc::new(Cell::new(initial.export.discord_audio_kbps));
    let clips_dir_state = Rc::new(RefCell::new(initial.general.clips_dir.clone()));
    let temp_dir_state = Rc::new(RefCell::new(initial.general.temp_dir.clone()));
    let date_dot_state = Rc::new(Cell::new(initial.naming.date_separator == "."));

    let dialog = adw::Dialog::builder()
        .title("Ayarlar")
        .content_width(880)
        .content_height(650)
        .build();

    let toast_overlay = adw::ToastOverlay::new();
    let root = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .css_classes(["settings-surface"])
        .build();

    // --- Üst başlık ---
    let header = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(12)
        .css_classes(["settings-header"])
        .build();
    let title_col = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(2)
        .hexpand(true)
        .build();
    title_col.append(
        &gtk4::Label::builder()
            .label("Ayarlar")
            .xalign(0.0)
            .css_classes(["settings-title"])
            .build(),
    );
    title_col.append(
        &gtk4::Label::builder()
            .label("Kayıt kalitesi, klip süresi, ses kanalları ve kısayol ayarlarını buradan yönetin.")
            .xalign(0.0)
            .css_classes(["settings-subtitle"])
            .build(),
    );
    let cancel_btn = gtk4::Button::builder()
        .label("Vazgeç")
        .valign(gtk4::Align::Center)
        .css_classes(["settings-cancel-pill"])
        .build();
    let save_btn = gtk4::Button::builder()
        .label("Kaydet ve Uygula")
        .valign(gtk4::Align::Center)
        .css_classes(["settings-save-pill"])
        .build();
    header.append(&title_col);
    header.append(&cancel_btn);
    header.append(&save_btn);
    root.append(&header);

    // --- Yatay kategori hap çubuğu ---
    let tab_bar = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .css_classes(["settings-tab-bar"])
        .build();
    let stack = gtk4::Stack::builder()
        .transition_type(gtk4::StackTransitionType::Crossfade)
        .transition_duration(120)
        .vexpand(true)
        .build();

    let tabs = [
        ("recording", "Kayıt"),
        ("audio", "Ses"),
        ("hotkeys", "Kısayollar"),
        ("notify_export", "Bildirim ve Dışa Aktarım"),
        ("storage", "Depolama ve Gelişmiş"),
    ];
    let mut tab_group: Option<gtk4::ToggleButton> = None;
    for (idx, (id, label)) in tabs.iter().enumerate() {
        let btn = gtk4::ToggleButton::builder()
            .label(*label)
            .css_classes(["settings-tab-pill"])
            .active(idx == 0)
            .build();
        if let Some(ref head) = tab_group {
            btn.set_group(Some(head));
        } else {
            tab_group = Some(btn.clone());
        }
        let stack_c = stack.clone();
        let page_id = (*id).to_string();
        btn.connect_toggled(move |b| {
            if b.is_active() {
                stack_c.set_visible_child_name(&page_id);
            }
        });
        tab_bar.append(&btn);
    }
    root.append(&tab_bar);
    root.append(&stack);

    // ==================== 1. KAYIT ====================
    let (rec_scroll, rec_body) = make_tab_page();
    rec_body.append(&make_tab_banner(
        "media-record-symbolic",
        "Kayıt ve Görüntü",
        "Anlık klip süresini, görüntü kalitesini, donanım kodlayıcısını ve hangi ekranın kaydedileceğini buradan yönetebilirsiniz.",
    ));
    rec_body.append(&make_section_label("Görüntü ve Kalite"));
    let rec_video_card = make_card();

    let replay_ctrl = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .build();
    let replay_adj = gtk4::Adjustment::new(
        f64::from(initial.recorder.replay_seconds),
        10.0,
        600.0,
        5.0,
        30.0,
        0.0,
    );
    let replay_spin = gtk4::SpinButton::builder()
        .adjustment(&replay_adj)
        .digits(0)
        .width_chars(4)
        .build();
    let replay_state_for_spin = Rc::clone(&replay_secs_state);
    replay_spin.connect_value_changed(move |sp| {
        replay_state_for_spin.set(sp.value().round() as u32);
    });
    let replay_spin_for_seg = replay_spin.clone();
    let replay_state_for_seg = Rc::clone(&replay_secs_state);
    let (replay_seg, _) = make_segmented_pills(
        &[(30u32, "30 sn"), (60, "60 sn"), (120, "120 sn"), (300, "300 sn")],
        initial.recorder.replay_seconds,
        Rc::new(move |val| {
            replay_state_for_seg.set(val);
            replay_spin_for_seg.set_value(f64::from(val));
        }),
    );
    replay_ctrl.append(&replay_spin);
    replay_ctrl.append(&replay_seg);
    let (r_row, _) = make_row(
        "Klip Süresi",
        "Kısayola bastığınızda geriye dönük kaydedilecek süre (10–600 sn).",
        &replay_ctrl,
        true,
    );
    rec_video_card.append(&r_row);

    let fps_state_c = Rc::clone(&fps_state);
    let (fps_seg, _) = make_segmented_pills(
        &[(30u32, "30 FPS"), (60, "60 FPS"), (120, "120 FPS")],
        initial.recorder.fps,
        Rc::new(move |v| fps_state_c.set(v)),
    );
    let (r_row, _) = make_row(
        "Kare Hızı (FPS)",
        "Yüksek FPS daha akıcı görüntü verir ancak kodlayıcı yükünü artırır.",
        &fps_seg,
        false,
    );
    rec_video_card.append(&r_row);

    let res_labels: Vec<&str> = RESOLUTIONS.iter().map(|(_, _, l)| *l).collect();
    let res_model = gtk4::StringList::new(&res_labels);
    let res_dd = gtk4::DropDown::builder()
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
    let (r_row, _) = make_row(
        "Çözünürlük",
        "Otomatik seçildiğinde ekranın gerçek fiziksel çözünürlüğü kullanılır.",
        &res_dd,
        false,
    );
    rec_video_card.append(&r_row);

    let codec_state_c = Rc::clone(&codec_state);
    let (codec_seg, codec_btns) = make_segmented_pills(
        &[
            (VideoCodec::Auto, "Otomatik"),
            (VideoCodec::H264, "H.264"),
            (VideoCodec::Hevc, "HEVC"),
            (VideoCodec::Av1, "AV1"),
        ],
        initial.recorder.codec,
        Rc::new(move |v| codec_state_c.set(v)),
    );
    let (r_row, _) = make_row(
        "Görüntü Kodlayıcı",
        "Ekran kartı kodlayıcısını seçin. Otomatik en uygununu belirler.",
        &codec_seg,
        false,
    );
    rec_video_card.append(&r_row);

    let quality_state_c = Rc::clone(&quality_state);
    let (qual_seg, _) = make_segmented_pills(
        &[
            (QualityPreset::Medium, "Orta"),
            (QualityPreset::High, "Yüksek"),
            (QualityPreset::VeryHigh, "Çok Yüksek"),
            (QualityPreset::Ultra, "Ultra"),
        ],
        initial.recorder.quality,
        Rc::new(move |v| quality_state_c.set(v)),
    );
    let (r_row, _) = make_row(
        "Kayıt Kalitesi",
        "Daha yüksek kalite daha keskin görüntü ve daha büyük dosya boyutu üretir.",
        &qual_seg,
        false,
    );
    rec_video_card.append(&r_row);

    let container_state_c = Rc::clone(&container_state);
    let (container_seg, _) = make_segmented_pills(
        &[(ContainerFormat::Mp4, "MP4"), (ContainerFormat::Mkv, "MKV")],
        initial.recorder.container,
        Rc::new(move |v| container_state_c.set(v)),
    );
    let (r_row, _) = make_row(
        "Dosya Biçimi",
        "Kaydedilen kliplerin dosya biçimi.",
        &container_seg,
        false,
    );
    rec_video_card.append(&r_row);
    rec_body.append(&rec_video_card);

    rec_body.append(&make_section_label("Ekran ve Kayıt Davranışı"));
    let rec_cap_card = make_card();

    let target_values = Rc::new(RefCell::new(vec![
        CaptureTarget::Screen,
        CaptureTarget::Portal,
    ]));
    let target_model = gtk4::StringList::new(&["Varsayılan Ekran", "Wayland Portalı"]);
    let target_dd = gtk4::DropDown::builder()
        .model(&target_model)
        .selected(match initial.recorder.capture_target {
            CaptureTarget::Portal => 1,
            _ => 0,
        })
        .build();
    let (r_row, _) = make_row(
        "Kaydedilecek Ekran",
        "Kaydedilecek ekranı veya Wayland portalını seçin.",
        &target_dd,
        true,
    );
    rec_cap_card.append(&r_row);

    let storage_state_c = Rc::clone(&storage_state);
    let (storage_seg, _) = make_segmented_pills(
        &[(ReplayStorage::Ram, "Bellek (RAM)"), (ReplayStorage::Disk, "Disk")],
        initial.recorder.replay_storage,
        Rc::new(move |v| storage_state_c.set(v)),
    );
    let (r_row, _) = make_row(
        "Geçici Kayıt Alanı",
        "Bellek (RAM) önerilir; SSD yazma yıpranmasını azaltır.",
        &storage_seg,
        false,
    );
    rec_cap_card.append(&r_row);

    let cursor_sw = gtk4::Switch::builder()
        .active(initial.recorder.record_cursor)
        .build();
    let (r_row, _) = make_row(
        "Fare İmleci",
        "Kayıt sırasında fare imlecini videoya dahil et.",
        &cursor_sw,
        false,
    );
    rec_cap_card.append(&r_row);

    let restart_sw = gtk4::Switch::builder()
        .active(initial.recorder.restart_replay_on_save)
        .build();
    let (r_row, _) = make_row(
        "Klip Aldıktan Sonra Kaydı Sıfırla",
        "Klip kaydedildikten sonra geçici kaydı temizleyip yeniden başlatır.",
        &restart_sw,
        false,
    );
    rec_cap_card.append(&r_row);
    rec_body.append(&rec_cap_card);
    stack.add_named(&rec_scroll, Some("recording"));

    // ==================== 2. SES ====================
    let (audio_scroll, audio_body) = make_tab_page();
    audio_body.append(&make_tab_banner(
        "audio-speakers-symbolic",
        "Ses Kanalları ve Kalite",
        "Oyun sesi ve mikrofon ayrı izlere kaydedilir; düzenleyicide her birinin sesini bağımsız ayarlayabilirsiniz.",
    ));
    audio_body.append(&make_section_label("Ses Kaynakları"));
    let audio_ch_card = make_card();

    let desktop_sw = gtk4::Switch::builder()
        .active(initial.audio.desktop.enabled)
        .build();
    let (r_row, _) = make_row(
        "Oyun ve Sistem Sesi",
        "1. ses kanalı olarak sistem sesini kaydet.",
        &desktop_sw,
        true,
    );
    audio_ch_card.append(&r_row);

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
    let desktop_dd = gtk4::DropDown::builder()
        .model(&desktop_model)
        .selected(if desktop_ids.borrow().len() > 1 { 1 } else { 0 })
        .build();
    let (r_row, _) = make_row(
        "Masaüstü Ses Kaynağı",
        "Oyun ve uygulama seslerinin alınacağı PipeWire çıkışı.",
        &desktop_dd,
        false,
    );
    audio_ch_card.append(&r_row);

    let mic_sw = gtk4::Switch::builder()
        .active(initial.audio.microphone.enabled)
        .build();
    let (r_row, _) = make_row(
        "Mikrofon",
        "2. ses kanalı olarak mikrofonu ayrı kaydet.",
        &mic_sw,
        false,
    );
    audio_ch_card.append(&r_row);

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
    let mic_dd = gtk4::DropDown::builder()
        .model(&mic_model)
        .selected(if mic_ids.borrow().len() > 1 { 1 } else { 0 })
        .build();
    let (r_row, _) = make_row(
        "Mikrofon Kaynağı",
        "Sesli yorumlarınız için kullanılacak giriş cihazı.",
        &mic_dd,
        false,
    );
    audio_ch_card.append(&r_row);

    let mic_ns_sw = gtk4::Switch::builder()
        .active(initial.audio.mic_noise_suppression)
        .build();
    let (r_row, _) = make_row(
        "Mikrofon Gürültü Azaltma",
        "Arka plan uğultusunu ve düşük frekanslı dip gürültüsünü azaltır.",
        &mic_ns_sw,
        false,
    );
    audio_ch_card.append(&r_row);
    audio_body.append(&audio_ch_card);

    audio_body.append(&make_section_label("Uygulama Bazlı Ses Ayrıştırma"));
    let app_audio_card = make_card();

    let desktop_apps_entry = gtk4::Entry::builder()
        .text(initial.audio.desktop_apps.join(", "))
        .placeholder_text("örn. spotify, chrome")
        .width_chars(24)
        .valign(gtk4::Align::Center)
        .build();
    let desktop_apps_chips = gtk4::FlowBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .column_spacing(6)
        .row_spacing(6)
        .margin_start(18)
        .margin_end(18)
        .margin_bottom(10)
        .visible(initial.audio.desktop_mode != DesktopAudioMode::AllDesktop)
        .build();
    let (desktop_apps_row, desktop_apps_desc) = make_row(
        "Hedef Uygulamalar",
        if initial.audio.desktop_mode == DesktopAudioMode::IncludeApps {
            "Masaüstü kanalında yalnızca bu uygulamaların sesi kaydedilir."
        } else {
            "Masaüstü sesinden hariç tutulacak uygulama adları (virgülle ayırın)."
        },
        &desktop_apps_entry,
        false,
    );
    desktop_apps_row.set_visible(initial.audio.desktop_mode != DesktopAudioMode::AllDesktop);

    let dm_state_c = Rc::clone(&desktop_mode_state);
    let da_row_c = desktop_apps_row.clone();
    let da_chips_c = desktop_apps_chips.clone();
    let da_desc_c = desktop_apps_desc.clone();
    let (dm_seg, _) = make_segmented_pills(
        &[
            (DesktopAudioMode::AllDesktop, "Tüm Masaüstü"),
            (DesktopAudioMode::ExcludeApps, "Uygulama Hariç Tut"),
            (DesktopAudioMode::IncludeApps, "Yalnızca Seçili"),
        ],
        initial.audio.desktop_mode,
        Rc::new(move |mode| {
            dm_state_c.set(mode);
            let show = mode != DesktopAudioMode::AllDesktop;
            da_row_c.set_visible(show);
            da_chips_c.set_visible(show);
            da_desc_c.set_label(if mode == DesktopAudioMode::IncludeApps {
                "Masaüstü kanalında yalnızca bu uygulamaların sesi kaydedilir."
            } else {
                "Masaüstü sesinden hariç tutulacak uygulama adları (virgülle ayırın)."
            });
        }),
    );
    let (r_row, _) = make_row(
        "Masaüstü Ses Kapsamı",
        "Müzik veya sohbet uygulamalarını masaüstü kanalından ayırmak için mod seçin.",
        &dm_seg,
        true,
    );
    app_audio_card.append(&r_row);
    app_audio_card.append(&desktop_apps_row);
    app_audio_card.append(&desktop_apps_chips);

    let app_track_sw = gtk4::Switch::builder()
        .active(initial.audio.app_track.enabled)
        .build();
    let (r_row, _) = make_row(
        "Ayrı Uygulama Kanalı",
        "Discord veya sohbet uygulamasını düzenleyicide bağımsız ses kanalı olarak kaydet.",
        &app_track_sw,
        false,
    );
    app_audio_card.append(&r_row);

    let app_track_entry = gtk4::Entry::builder()
        .text(initial.audio.app_track.apps.join(", "))
        .placeholder_text("örn. discord, vesktop")
        .width_chars(24)
        .valign(gtk4::Align::Center)
        .build();
    let (app_track_apps_row, _) = make_row(
        "Ayrı Kanal Uygulamaları",
        "Bu kanalda toplanacak uygulama adları (virgülle ayırın).",
        &app_track_entry,
        false,
    );
    let app_track_chips = gtk4::FlowBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .column_spacing(6)
        .row_spacing(6)
        .margin_start(18)
        .margin_end(18)
        .margin_bottom(10)
        .build();
    let app_track_label_entry = gtk4::Entry::builder()
        .text(&initial.audio.app_track.label)
        .width_chars(24)
        .valign(gtk4::Align::Center)
        .build();
    let (app_track_label_row, _) = make_row(
        "Kanal Adı",
        "Düzenleyici ses mikserinde gösterilecek ad.",
        &app_track_label_entry,
        false,
    );
    let app_track_excl_sw = gtk4::Switch::builder()
        .active(initial.audio.app_track.exclude_from_desktop)
        .build();
    let (app_track_excl_row, _) = make_row(
        "Masaüstü Kanalından Hariç Tut",
        "Çift ses oluşmaması için seçili uygulamaları oyun/masaüstü kanalından çıkarır.",
        &app_track_excl_sw,
        false,
    );

    let init_at_en = initial.audio.app_track.enabled;
    app_track_apps_row.set_visible(init_at_en);
    app_track_chips.set_visible(init_at_en);
    app_track_label_row.set_visible(init_at_en);
    app_track_excl_row.set_visible(init_at_en);

    {
        let r1 = app_track_apps_row.clone();
        let r2 = app_track_chips.clone();
        let r3 = app_track_label_row.clone();
        let r4 = app_track_excl_row.clone();
        app_track_sw.connect_state_set(move |_, active| {
            r1.set_visible(active);
            r2.set_visible(active);
            r3.set_visible(active);
            r4.set_visible(active);
            glib::Propagation::Proceed
        });
    }

    let populate_chips = |flow: &gtk4::FlowBox, entry: &gtk4::Entry, apps: &[String]| {
        while let Some(child) = flow.first_child() {
            flow.remove(&child);
        }
        for app in apps {
            let btn = gtk4::Button::builder()
                .label(app)
                .css_classes(["pill", "flat"])
                .build();
            let entry_c = entry.clone();
            let app_name = app.clone();
            btn.connect_clicked(move |_| {
                let mut list = parse_app_list(&entry_c.text());
                let key = normalize_app_match_key(&app_name);
                if let Some(pos) = list.iter().position(|x| normalize_app_match_key(x) == key) {
                    list.remove(pos);
                } else {
                    list.push(app_name.clone());
                }
                entry_c.set_text(&list.join(", "));
            });
            flow.insert(&btn, -1);
        }
    };
    populate_chips(
        &desktop_apps_chips,
        &desktop_apps_entry,
        &["spotify".to_string(), "discord".to_string(), "firefox".to_string()],
    );
    populate_chips(
        &app_track_chips,
        &app_track_entry,
        &["discord".to_string(), "vesktop".to_string(), "teamspeak".to_string()],
    );

    app_audio_card.append(&app_track_apps_row);
    app_audio_card.append(&app_track_chips);
    app_audio_card.append(&app_track_label_row);
    app_audio_card.append(&app_track_excl_row);
    audio_body.append(&app_audio_card);

    audio_body.append(&make_section_label("Ses Kalitesi"));
    let audio_enc_card = make_card();
    let br_state_c = Rc::clone(&audio_bitrate_state);
    let (br_seg, _) = make_segmented_pills(
        &[
            (96u32, "96 kbps"),
            (128, "128 kbps"),
            (160, "160 kbps"),
            (192, "192 kbps"),
        ],
        initial.audio.audio_bitrate_kbps,
        Rc::new(move |v| br_state_c.set(v)),
    );
    let (r_row, _) = make_row(
        "Ses Bit Hızı",
        "Her ses kanalı için hedef bit hızı.",
        &br_seg,
        true,
    );
    audio_enc_card.append(&r_row);

    let ac_state_c = Rc::clone(&audio_codec_state);
    let (ac_seg, _) = make_segmented_pills(
        &[(false, "Opus"), (true, "AAC")],
        initial.audio.audio_codec.eq_ignore_ascii_case("aac"),
        Rc::new(move |is_aac| {
            *ac_state_c.borrow_mut() = if is_aac { "aac" } else { "opus" }.to_string();
        }),
    );
    let (r_row, _) = make_row(
        "Ses Biçimi",
        "Opus daha verimlidir; AAC eski oynatıcılarla daha uyumludur.",
        &ac_seg,
        false,
    );
    audio_enc_card.append(&r_row);
    audio_body.append(&audio_enc_card);
    stack.add_named(&audio_scroll, Some("audio"));

    // ==================== 3. KISAYOLLAR ====================
    let (hk_scroll, hk_body) = make_tab_page();
    hk_body.append(&make_tab_banner(
        "input-keyboard-symbolic",
        "Genel Kısayollar",
        "Oyun içindeyken veya masaüstündeyken tek tuşla klip almak ve kaydı açıp kapatmak için kısayollarınızı belirleyin.",
    ));
    hk_body.append(&make_section_label("Tuş Atamaları"));
    let hk_card = make_card();

    let (save_hk_ctrl, save_hk_keycap) =
        build_keybind_control(&initial.hotkeys.save_clip, Rc::clone(&save_hotkey_state));
    let (r_row, _) = make_row(
        "Klip Al",
        "Son anları klip kütüphanesine kaydeder.",
        &save_hk_ctrl,
        true,
    );
    hk_card.append(&r_row);

    let (toggle_hk_ctrl, toggle_hk_keycap) =
        build_keybind_control(&initial.hotkeys.toggle_replay, Rc::clone(&toggle_hotkey_state));
    let (r_row, _) = make_row(
        "Kaydı Başlat / Durdur",
        "Arka plandaki anlık klip kaydını açar veya kapatır.",
        &toggle_hk_ctrl,
        false,
    );
    hk_card.append(&r_row);

    let (mute_mic_hk_ctrl, mute_mic_hk_keycap) = build_keybind_control(
        &initial.hotkeys.toggle_mic_mute,
        Rc::clone(&mute_mic_hotkey_state),
    );
    let mute_mic_clear_btn = gtk4::Button::builder()
        .label("Temizle")
        .tooltip_text("Mikrofon susturma kısayolunu kaldır")
        .valign(gtk4::Align::Center)
        .build();
    {
        let mute_s = Rc::clone(&mute_mic_hotkey_state);
        let mute_lbl = mute_mic_hk_keycap.clone();
        mute_mic_clear_btn.connect_clicked(move |_| {
            mute_s.borrow_mut().clear();
            mute_lbl.set_label("Atanmadı");
        });
    }
    mute_mic_hk_ctrl.append(&mute_mic_clear_btn);
    let (r_row, _) = make_row(
        "Mikrofonu Sustur / Aç",
        "Kayıt sırasında mikrofon sesini tek tuşla susturur veya açar.",
        &mute_mic_hk_ctrl,
        false,
    );
    hk_card.append(&r_row);

    let reset_hk_btn = gtk4::Button::builder()
        .label("Varsayılana Sıfırla")
        .build();
    {
        let save_s = Rc::clone(&save_hotkey_state);
        let toggle_s = Rc::clone(&toggle_hotkey_state);
        let mute_s = Rc::clone(&mute_mic_hotkey_state);
        let save_lbl = save_hk_keycap.clone();
        let toggle_lbl = toggle_hk_keycap.clone();
        let mute_lbl = mute_mic_hk_keycap.clone();
        reset_hk_btn.connect_clicked(move |_| {
            let def = AppConfig::default();
            *save_s.borrow_mut() = def.hotkeys.save_clip.clone();
            *toggle_s.borrow_mut() = def.hotkeys.toggle_replay.clone();
            *mute_s.borrow_mut() = def.hotkeys.toggle_mic_mute.clone();
            save_lbl.set_label(&def.hotkeys.save_clip.replace('+', " + "));
            toggle_lbl.set_label(&def.hotkeys.toggle_replay.replace('+', " + "));
            if def.hotkeys.toggle_mic_mute.trim().is_empty() {
                mute_lbl.set_label("Atanmadı");
            } else {
                mute_lbl.set_label(&def.hotkeys.toggle_mic_mute.replace('+', " + "));
            }
        });
    }
    let (r_row, _) = make_row(
        "Varsayılan Kısayollar",
        "Alt+F10 klibi kaydeder, Alt+F9 kaydı başlatır/durdurur.",
        &reset_hk_btn,
        false,
    );
    hk_card.append(&r_row);

    let cli_pill = gtk4::Label::builder()
        .label("rustrec save · mute-mic")
        .css_classes(["settings-info-pill"])
        .build();
    let (r_row, _) = make_row(
        "Hyprland / Sway Komutu",
        "Kısayolu masaüstü yöneticinizden doğrudan 'rustrec save' / 'rustrec toggle' / 'rustrec mute-mic' olarak da bağlayabilirsiniz.",
        &cli_pill,
        false,
    );
    hk_card.append(&r_row);
    hk_body.append(&hk_card);
    stack.add_named(&hk_scroll, Some("hotkeys"));

    // ==================== 4. BİLDİRİM VE DIŞA AKTARIM ====================
    let (ne_scroll, ne_body) = make_tab_page();
    ne_body.append(&make_tab_banner(
        "preferences-system-notifications-symbolic",
        "Bildirimler ve Discord Paylaşımı",
        "Klip kaydedildiğinde alacağınız sesli/görsel uyarıları ve Discord (< 10 MB) sıkıştırma hedeflerini ayarlayın.",
    ));
    ne_body.append(&make_section_label("Bildirimler"));
    let notify_card = make_card();

    let notify_sw = gtk4::Switch::builder()
        .active(initial.general.notifications_enabled)
        .build();
    let (r_row, _) = make_row(
        "Klip Kaydedildi Bildirimi",
        "Yalnızca klip kaydedildiğinde masaüstü bildirimi gösterir.",
        &notify_sw,
        true,
    );
    notify_card.append(&r_row);

    let has_initial_sound = initial.general.notification_sound_path.is_some();
    let sound_actions = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .build();
    let sound_pick_btn = gtk4::Button::builder().label("Seç…").build();
    let sound_test_btn = gtk4::Button::builder()
        .label("Test Et")
        .sensitive(has_initial_sound)
        .build();
    let sound_clear_btn = gtk4::Button::builder()
        .label("Temizle")
        .sensitive(has_initial_sound)
        .build();
    sound_actions.append(&sound_pick_btn);
    sound_actions.append(&sound_test_btn);
    sound_actions.append(&sound_clear_btn);
    let (r_row, sound_desc_lbl) = make_row(
        "Özel Bildirim Sesi",
        &format_sound_subtitle(initial.general.notification_sound_path.as_deref()),
        &sound_actions,
        false,
    );
    notify_card.append(&r_row);

    let hud_sw = gtk4::Switch::builder()
        .active(initial.general.hud_overlay_enabled)
        .build();
    let (r_row, _) = make_row(
        "Oyun İçi Kısa Uyarı (HUD)",
        "Klip kaydedildiğinde köşede tıklamaları engellemeyen kısa süreli rozet gösterir.",
        &hud_sw,
        false,
    );
    notify_card.append(&r_row);

    let hud_pos_c = Rc::clone(&hud_pos_state);
    let (hud_pos_seg, _) = make_segmented_pills(
        &[
            (HudPosition::TopRight, "Sağ Üst"),
            (HudPosition::TopLeft, "Sol Üst"),
            (HudPosition::BottomRight, "Sağ Alt"),
            (HudPosition::BottomLeft, "Sol Alt"),
        ],
        initial.general.hud_position,
        Rc::new(move |v| hud_pos_c.set(v)),
    );
    let (r_row, _) = make_row(
        "Uyarı Konumu",
        "Kısa süreli 'Klip Kaydedildi' rozetinin görüneceği köşe.",
        &hud_pos_seg,
        false,
    );
    notify_card.append(&r_row);
    ne_body.append(&notify_card);

    ne_body.append(&make_section_label("Discord Dışa Aktarım (< 10 MB)"));
    let discord_card = make_card();
    let discord_ctrl = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .build();
    let discord_adj = gtk4::Adjustment::new(initial.export.discord_target_mb, 1.0, 10.0, 0.1, 0.5, 0.0);
    let discord_spin = gtk4::SpinButton::builder()
        .adjustment(&discord_adj)
        .digits(1)
        .width_chars(4)
        .build();
    let dm_spin_state = Rc::clone(&discord_mb_state);
    discord_spin.connect_value_changed(move |sp| {
        dm_spin_state.set(sp.value());
    });
    let dm_seg_state = Rc::clone(&discord_mb_state);
    let dm_spin_ref = discord_spin.clone();
    let init_bucket = if (initial.export.discord_target_mb - 7.5).abs() < 0.05 {
        0u8
    } else if (initial.export.discord_target_mb - 8.5).abs() < 0.05 {
        1
    } else {
        2
    };
    let (dm_seg, _) = make_segmented_pills(
        &[(0u8, "7.5 MB"), (1, "8.5 MB"), (2, "9.5 MB")],
        init_bucket,
        Rc::new(move |idx| {
            let val = match idx {
                0 => 7.5,
                1 => 8.5,
                _ => 9.5,
            };
            dm_seg_state.set(val);
            dm_spin_ref.set_value(val);
        }),
    );
    discord_ctrl.append(&discord_spin);
    discord_ctrl.append(&dm_seg);
    let (r_row, _) = make_row(
        "Hedef Dosya Boyutu",
        "Discord yükleme sınırının altında kalacak şekilde otomatik iki aşamalı sıkıştırma.",
        &discord_ctrl,
        true,
    );
    discord_card.append(&r_row);

    let d_kbps_c = Rc::clone(&discord_kbps_state);
    let (d_kbps_seg, _) = make_segmented_pills(
        &[(64u32, "64 kbps"), (96, "96 kbps"), (128, "128 kbps")],
        initial.export.discord_audio_kbps,
        Rc::new(move |v| d_kbps_c.set(v)),
    );
    let (r_row, _) = make_row(
        "Discord Ses Bit Hızı",
        "Daha düşük ses bit hızı görüntü kalitesine daha fazla alan bırakır.",
        &d_kbps_seg,
        false,
    );
    discord_card.append(&r_row);
    ne_body.append(&discord_card);
    stack.add_named(&ne_scroll, Some("notify_export"));

    // Ses dosyası seç / test et / temizle sinyalleri
    {
        let parent_c = parent.clone();
        let sound_s = Rc::clone(&sound_path_state);
        let desc_lbl = sound_desc_lbl.clone();
        let test_btn = sound_test_btn.clone();
        let clear_btn = sound_clear_btn.clone();
        sound_pick_btn.connect_clicked(move |_| {
            let audio_filter = gtk4::FileFilter::new();
            audio_filter.set_name(Some("Ses Dosyaları (*.wav, *.ogg, *.mp3, *.flac)"));
            for ext in ["wav", "ogg", "mp3", "flac"] {
                audio_filter.add_suffix(ext);
            }
            let filters = gio::ListStore::new::<gtk4::FileFilter>();
            filters.append(&audio_filter);
            let file_dialog = gtk4::FileDialog::builder()
                .title("Bildirim Sesi Seç")
                .filters(&filters)
                .default_filter(&audio_filter)
                .build();
            let sound_s = Rc::clone(&sound_s);
            let desc_lbl = desc_lbl.clone();
            let test_btn = test_btn.clone();
            let clear_btn = clear_btn.clone();
            file_dialog.open(Some(&parent_c), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(path) = file.path() {
                        desc_lbl.set_label(&format_sound_subtitle(Some(&path)));
                        test_btn.set_sensitive(true);
                        clear_btn.set_sensitive(true);
                        *sound_s.borrow_mut() = Some(path);
                    }
                }
            });
        });
    }
    {
        let sound_s = Rc::clone(&sound_path_state);
        let toast_overlay_c = toast_overlay.clone();
        sound_test_btn.connect_clicked(move |_| {
            let Some(path) = sound_s.borrow().clone() else {
                return;
            };
            let (tx, rx) = mpsc::channel::<Result<(), String>>();
            thread::spawn(move || {
                let _ = tx.send(rustrec_daemon::notify::play_notification_sound(&path));
            });
            let toast_overlay_c = toast_overlay_c.clone();
            glib::timeout_add_local(Duration::from_millis(60), move || match rx.try_recv() {
                Ok(Ok(())) | Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
                Ok(Err(err)) => {
                    toast_overlay_c.add_toast(adw::Toast::new(&format!("Ses çalınamadı: {err}")));
                    glib::ControlFlow::Break
                }
                Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            });
        });
    }
    {
        let sound_s = Rc::clone(&sound_path_state);
        let desc_lbl = sound_desc_lbl.clone();
        let test_btn = sound_test_btn.clone();
        let clear_btn_c = sound_clear_btn.clone();
        sound_clear_btn.connect_clicked(move |_| {
            *sound_s.borrow_mut() = None;
            desc_lbl.set_label(&format_sound_subtitle(None));
            test_btn.set_sensitive(false);
            clear_btn_c.set_sensitive(false);
        });
    }

    // ==================== 5. DEPOLAMA VE GELİŞMİŞ ====================
    let (st_scroll, st_body) = make_tab_page();
    st_body.append(&make_tab_banner(
        "folder-symbolic",
        "Depolama ve Genel",
        "Kliplerin kaydedileceği klasörleri, dosya adlandırma biçimini ve uygulama açılış davranışını düzenleyin.",
    ));
    st_body.append(&make_section_label("Klasörler ve Adlandırma"));
    let dir_card = make_card();

    let clips_btn = gtk4::Button::builder().label("Gözat…").build();
    let (r_row, clips_desc_lbl) = make_row(
        "Klip Klasörü",
        &initial.general.clips_dir.to_string_lossy(),
        &clips_btn,
        true,
    );
    dir_card.append(&r_row);
    {
        let parent_c = parent.clone();
        let clips_s = Rc::clone(&clips_dir_state);
        let lbl = clips_desc_lbl.clone();
        clips_btn.connect_clicked(move |_| {
            let dlg = gtk4::FileDialog::builder().title("Klip Klasörü Seç").build();
            let clips_s = Rc::clone(&clips_s);
            let lbl = lbl.clone();
            dlg.select_folder(Some(&parent_c), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(p) = file.path() {
                        lbl.set_label(&p.to_string_lossy());
                        *clips_s.borrow_mut() = p;
                    }
                }
            });
        });
    }

    let tmp_btn = gtk4::Button::builder().label("Gözat…").build();
    let (r_row, tmp_desc_lbl) = make_row(
        "Geçici Kayıt Klasörü",
        &initial.general.temp_dir.to_string_lossy(),
        &tmp_btn,
        false,
    );
    dir_card.append(&r_row);
    {
        let parent_c = parent.clone();
        let tmp_s = Rc::clone(&temp_dir_state);
        let lbl = tmp_desc_lbl.clone();
        tmp_btn.connect_clicked(move |_| {
            let dlg = gtk4::FileDialog::builder()
                .title("Geçici Kayıt Klasörü Seç")
                .build();
            let tmp_s = Rc::clone(&tmp_s);
            let lbl = lbl.clone();
            dlg.select_folder(Some(&parent_c), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(p) = file.path() {
                        lbl.set_label(&p.to_string_lossy());
                        *tmp_s.borrow_mut() = p;
                    }
                }
            });
        });
    }

    let date_desc_ref = Rc::new(RefCell::new(None::<gtk4::Label>));
    let date_dot_c = Rc::clone(&date_dot_state);
    let date_desc_c = Rc::clone(&date_desc_ref);
    let (sep_seg, _) = make_segmented_pills(
        &[(false, "Tire (-)"), (true, "Nokta (.)")],
        initial.naming.date_separator == ".",
        Rc::new(move |is_dot| {
            date_dot_c.set(is_dot);
            if let Some(ref l) = *date_desc_c.borrow() {
                l.set_label(format_date_example(is_dot));
            }
        }),
    );
    let (r_row, date_desc_lbl) = make_row(
        "Dosya Adı Tarih Ayırıcısı",
        format_date_example(initial.naming.date_separator == "."),
        &sep_seg,
        false,
    );
    *date_desc_ref.borrow_mut() = Some(date_desc_lbl);
    dir_card.append(&r_row);
    st_body.append(&dir_card);

    st_body.append(&make_section_label("Genel ve Ayarlar"));
    let adv_card = make_card();
    let autostart_sw = gtk4::Switch::builder()
        .active(initial.general.autostart_replay)
        .build();
    let (r_row, _) = make_row(
        "Açılışta Kaydı Otomatik Başlat",
        "Arka plan servisi başladığında anlık klip kaydını otomatik açar.",
        &autostart_sw,
        true,
    );
    adv_card.append(&r_row);

    let autostart_daemon_sw = gtk4::Switch::builder()
        .active(desktop_integration::is_autostart_enabled())
        .build();
    let (r_row, _) = make_row(
        "Oturum Açılışında Başlat",
        "Masaüstü oturumu açıldığında RustRec arka plan servisini otomatik başlatır.",
        &autostart_daemon_sw,
        false,
    );
    adv_card.append(&r_row);

    let start_menu_sw = gtk4::Switch::builder()
        .active(initial.general.start_menu_shortcut)
        .build();
    let (r_row, _) = make_row(
        "Uygulama Menüsünde Göster",
        "Uygulama menüsü kısayolunu ve simgesini yerel kullanıcı dizinine ekler veya kaldırır.",
        &start_menu_sw,
        false,
    );
    adv_card.append(&r_row);

    let cfg_pill = gtk4::Label::builder()
        .label("config.toml")
        .css_classes(["settings-info-pill"])
        .build();
    let (r_row, _) = make_row(
        "Ayar Dosyası",
        &config_path.to_string_lossy(),
        &cfg_pill,
        false,
    );
    adv_card.append(&r_row);
    st_body.append(&adv_card);
    stack.add_named(&st_scroll, Some("storage"));

    // --- Asenkron sistem keşfi ---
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
        let audio_apps = discover::list_application_audio().unwrap_or_default();
        let _ = tx.send(DiscoveryPayload {
            caps,
            monitors,
            audio_devices,
            audio_apps,
        });
    });

    {
        let dialog_weak = dialog.downgrade();
        let target_model = target_model.clone();
        let target_values = Rc::clone(&target_values);
        let target_dd = target_dd.clone();
        let desktop_ids = Rc::clone(&desktop_ids);
        let desktop_model = desktop_model.clone();
        let desktop_dd = desktop_dd.clone();
        let mic_ids = Rc::clone(&mic_ids);
        let mic_model = mic_model.clone();
        let mic_dd = mic_dd.clone();
        let da_chips_async = desktop_apps_chips.clone();
        let da_entry_async = desktop_apps_entry.clone();
        let at_chips_async = app_track_chips.clone();
        let at_entry_async = app_track_entry.clone();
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
                        for (c, btn) in &codec_btns {
                            let supported = *c == VideoCodec::Auto || caps.supports_codec(*c);
                            btn.set_sensitive(supported);
                            if !supported {
                                btn.set_tooltip_text(Some("Bu GPU'da desteklenmiyor"));
                            }
                        }
                    }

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
                        target_dd.set_selected(pos as u32);
                    }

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
                        desktop_dd.set_selected(pos as u32);
                    }
                    if let Some(pos) = mic_ids.borrow().iter().position(|id| id == &init_mic) {
                        mic_dd.set_selected(pos as u32);
                    }

                    if !payload.audio_apps.is_empty() {
                        let mut d_list = vec![
                            "spotify".to_string(),
                            "discord".to_string(),
                            "firefox".to_string(),
                        ];
                        let mut a_list = vec![
                            "discord".to_string(),
                            "vesktop".to_string(),
                            "teamspeak".to_string(),
                        ];
                        for app in &payload.audio_apps {
                            let key = normalize_app_match_key(app);
                            if !d_list.iter().any(|c| normalize_app_match_key(c) == key) {
                                d_list.push(app.clone());
                            }
                            if !a_list.iter().any(|c| normalize_app_match_key(c) == key) {
                                a_list.push(app.clone());
                            }
                        }
                        for (flow, entry, apps) in [
                            (&da_chips_async, &da_entry_async, &d_list),
                            (&at_chips_async, &at_entry_async, &a_list),
                        ] {
                            while let Some(child) = flow.first_child() {
                                flow.remove(&child);
                            }
                            for app in apps {
                                let btn = gtk4::Button::builder()
                                    .label(app)
                                    .css_classes(["pill", "flat"])
                                    .build();
                                let entry_c = entry.clone();
                                let app_name = app.clone();
                                btn.connect_clicked(move |_| {
                                    let mut list = parse_app_list(&entry_c.text());
                                    let key = normalize_app_match_key(&app_name);
                                    if let Some(pos) = list
                                        .iter()
                                        .position(|x| normalize_app_match_key(x) == key)
                                    {
                                        list.remove(pos);
                                    } else {
                                        list.push(app_name.clone());
                                    }
                                    entry_c.set_text(&list.join(", "));
                                });
                                flow.insert(&btn, -1);
                            }
                        }
                    }

                    glib::ControlFlow::Break
                }
                Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    // --- Vazgeç ve Kaydet ---
    {
        let dlg = dialog.clone();
        cancel_btn.connect_clicked(move |_| {
            dlg.close();
        });
    }
    {
        let dlg = dialog.clone();
        let toast_overlay_c = toast_overlay.clone();
        save_btn.connect_clicked(move |_| {
            let mut cfg = AppConfig::load_or_create(&config_path).unwrap_or_default();
            cfg.recorder.replay_seconds = replay_secs_state.get().clamp(10, 3600);
            cfg.recorder.fps = if FPS_OPTIONS.contains(&fps_state.get()) {
                fps_state.get()
            } else {
                60
            };
            let (w, h, _) = RESOLUTIONS
                .get(res_dd.selected() as usize)
                .copied()
                .unwrap_or((0, 0, ""));
            cfg.recorder.resolution = Resolution {
                width: w,
                height: h,
            };
            cfg.recorder.codec = if CODECS.contains(&codec_state.get()) {
                codec_state.get()
            } else {
                VideoCodec::Auto
            };
            cfg.recorder.quality = if QUALITIES.contains(&quality_state.get()) {
                quality_state.get()
            } else {
                QualityPreset::VeryHigh
            };
            cfg.recorder.container = container_state.get();
            cfg.recorder.replay_storage = storage_state.get();
            cfg.recorder.capture_target = target_values
                .borrow()
                .get(target_dd.selected() as usize)
                .cloned()
                .unwrap_or(CaptureTarget::Screen);
            cfg.recorder.record_cursor = cursor_sw.is_active();
            cfg.recorder.restart_replay_on_save = restart_sw.is_active();

            cfg.audio.desktop.enabled = desktop_sw.is_active();
            if let Some(src) = desktop_ids.borrow().get(desktop_dd.selected() as usize) {
                cfg.audio.desktop.source = src.clone();
            }
            cfg.audio.microphone.enabled = mic_sw.is_active();
            if let Some(src) = mic_ids.borrow().get(mic_dd.selected() as usize) {
                cfg.audio.microphone.source = src.clone();
            }
            cfg.audio.mic_noise_suppression = mic_ns_sw.is_active();
            cfg.audio.desktop_mode = desktop_mode_state.get();
            cfg.audio.desktop_apps = parse_app_list(&desktop_apps_entry.text());
            cfg.audio.app_track.enabled = app_track_sw.is_active();
            cfg.audio.app_track.apps = parse_app_list(&app_track_entry.text());
            let label_trimmed = app_track_label_entry.text().trim().to_string();
            cfg.audio.app_track.label = if label_trimmed.is_empty() {
                "Sohbet / Uygulama".to_string()
            } else {
                label_trimmed
            };
            cfg.audio.app_track.exclude_from_desktop = app_track_excl_sw.is_active();
            cfg.audio.audio_codec = audio_codec_state.borrow().clone();
            cfg.audio.audio_bitrate_kbps = if AUDIO_BITRATES.contains(&audio_bitrate_state.get()) {
                audio_bitrate_state.get()
            } else {
                128
            };

            cfg.hotkeys.save_clip = save_hotkey_state.borrow().trim().to_string();
            cfg.hotkeys.toggle_replay = toggle_hotkey_state.borrow().trim().to_string();
            cfg.hotkeys.toggle_mic_mute = mute_mic_hotkey_state.borrow().trim().to_string();
            cfg.general.notifications_enabled = notify_sw.is_active();
            cfg.general.notification_sound_path = sound_path_state.borrow().clone();
            cfg.general.hud_overlay_enabled = hud_sw.is_active();
            cfg.general.hud_position = hud_pos_state.get();
            cfg.export.discord_target_mb = discord_mb_state.get().clamp(1.0, 10.0);
            cfg.export.discord_audio_kbps =
                if DISCORD_AUDIO_BITRATES.contains(&discord_kbps_state.get()) {
                    discord_kbps_state.get()
                } else {
                    96
                };

            cfg.general.clips_dir = clips_dir_state.borrow().clone();
            cfg.general.temp_dir = temp_dir_state.borrow().clone();
            cfg.naming.date_separator = if date_dot_state.get() {
                ".".to_string()
            } else {
                "-".to_string()
            };
            cfg.general.autostart_replay = autostart_sw.is_active();
            cfg.general.start_menu_shortcut = start_menu_sw.is_active();

            if let Err(err) = cfg.save_to(&config_path) {
                toast_overlay_c.add_toast(adw::Toast::new(&format!("Ayarlar kaydedilemedi: {err}")));
                return;
            }

            let desktop_res = if cfg.general.start_menu_shortcut {
                desktop_integration::install_desktop_entry().map(|_| ())
            } else {
                desktop_integration::remove_desktop_entry()
            };
            if let Err(err) = desktop_res {
                toast_overlay_c.add_toast(adw::Toast::new(&format!(
                    "Uygulama menüsü güncellenemedi: {err}"
                )));
            }

            if let Err(err) = desktop_integration::set_autostart_enabled(autostart_daemon_sw.is_active())
            {
                toast_overlay_c.add_toast(adw::Toast::new(&format!(
                    "Oturum başlangıcı güncellenemedi: {err}"
                )));
            }

            let sock = socket_path.clone();
            thread::spawn(move || {
                let _ = ipc_client::reload_config(&sock);
            });

            on_saved(cfg);
            dlg.close();
        });
    }

    toast_overlay.set_child(Some(&root));
    dialog.set_child(Some(&toast_overlay));
    dialog.present(Some(parent));
}
