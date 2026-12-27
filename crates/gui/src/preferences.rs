use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use rustrec_core::updater::{
    is_newer_version, parse_https_url, UpdateManifest, RELEASES_PAGE_URL, UPDATE_MANIFEST_URL,
};
use rustrec_core::{
    normalize_app_match_key, parse_app_list, AppConfig, CaptureTarget, ContainerFormat,
    DesktopAudioMode, GameAliasRule, HudPosition, HudSize, QualityPreset, ReplayStorage,
    Resolution, VideoCodec,
};
use rustrec_recorder::discover::{self, AudioDeviceInfo, MonitorInfo, SystemCapabilities};
use rustrec_recorder::MicLevelMonitor;

use crate::desktop_integration;
use crate::hud::HudController;
use crate::ipc_client;
use crate::keybind::build_keybind_control;

/// Dış JSON bağımlılığı olmadan `UpdateManifest` içindeki üst düzey metin alanlarını okur.
fn parse_json_string(src: &str, start: usize) -> Option<(String, usize)> {
    let bytes = src.as_bytes();
    if bytes.get(start).copied() != Some(b'"') {
        return None;
    }
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        let ch = src[i..].chars().next()?;
        i += ch.len_utf8();
        match ch {
            '"' => return Some((out, i)),
            '\\' => {
                let esc = src[i..].chars().next()?;
                i += esc.len_utf8();
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex = src.get(i..i + 4)?;
                        let code = u32::from_str_radix(hex, 16).ok()?;
                        i += 4;
                        if let Some(c) = char::from_u32(code) {
                            out.push(c);
                        }
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    None
}

fn skip_json_ws(src: &str, mut i: usize) -> usize {
    let bytes = src.as_bytes();
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn skip_json_value(src: &str, start: usize) -> Option<usize> {
    let mut i = skip_json_ws(src, start);
    let first = *src.as_bytes().get(i)?;
    match first {
        b'"' => {
            let (_, next) = parse_json_string(src, i)?;
            Some(next)
        }
        b'{' | b'[' => {
            let mut depth = 0usize;
            while i < src.len() {
                let b = src.as_bytes()[i];
                if b == b'"' {
                    let (_, next) = parse_json_string(src, i)?;
                    i = next;
                    continue;
                }
                if b == b'{' || b == b'[' {
                    depth += 1;
                } else if b == b'}' || b == b']' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(i + 1);
                    }
                }
                i += 1;
            }
            None
        }
        _ => {
            while i < src.len()
                && !matches!(src.as_bytes()[i], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
            {
                i += 1;
            }
            Some(i)
        }
    }
}

pub fn parse_update_manifest_json(json: &str) -> Result<UpdateManifest, String> {
    let mut i = skip_json_ws(json, 0);
    if json.as_bytes().get(i).copied() != Some(b'{') {
        return Err("Geçersiz güncelleme bildirimi (JSON nesnesi bekleniyor).".to_string());
    }
    i += 1;

    let mut version: Option<String> = None;
    let mut published_at: Option<String> = None;
    let mut notes = String::new();
    let mut release_url: Option<String> = None;

    loop {
        i = skip_json_ws(json, i);
        let Some(b) = json.as_bytes().get(i).copied() else {
            return Err("JSON beklenmedik şekilde sona erdi.".to_string());
        };
        if b == b'}' {
            break;
        }
        let (key, after_key) = parse_json_string(json, i)
            .ok_or_else(|| "JSON anahtarı okunamadı.".to_string())?;
        i = skip_json_ws(json, after_key);
        if json.as_bytes().get(i).copied() != Some(b':') {
            return Err("JSON ':' bekleniyordu.".to_string());
        }
        i = skip_json_ws(json, i + 1);

        let val_end = match key.as_str() {
            "version" | "published_at" | "notes" | "release_url" => {
                if json.as_bytes().get(i).copied() == Some(b'"') {
                    let (val, end) = parse_json_string(json, i)
                        .ok_or_else(|| format!("JSON '{key}' alanı okunamadı."))?;
                    match key.as_str() {
                        "version" => version = Some(val),
                        "published_at" => published_at = Some(val),
                        "notes" => notes = val,
                        "release_url" => release_url = Some(val),
                        _ => {}
                    }
                    end
                } else {
                    skip_json_value(json, i)
                        .ok_or_else(|| format!("JSON '{key}' değeri atlanamadı."))?
                }
            }
            _ => skip_json_value(json, i)
                .ok_or_else(|| format!("JSON '{key}' değeri atlanamadı."))?,
        };
        i = skip_json_ws(json, val_end);
        match json.as_bytes().get(i).copied() {
            Some(b',') => i += 1,
            Some(b'}') => break,
            _ => return Err("JSON ',' veya '}' bekleniyordu.".to_string()),
        }
    }

    let version = version
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "Güncelleme bilgisinde 'version' alanı eksik.".to_string())?;

    Ok(UpdateManifest {
        version,
        published_at,
        notes,
        release_url,
        windows_x64: None,
    })
}

fn fetch_update_manifest_via_curl() -> Result<UpdateManifest, String> {
    let output = Command::new("curl")
        .args(["-fsSL", "--max-time", "6", UPDATE_MANIFEST_URL])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("curl çalıştırılamadı: {e}"))?;
    if !output.status.success() {
        return Err("Güncelleme sunucusuna ulaşılamadı. İnternet bağlantınızı kontrol edin.".to_string());
    }
    let body = String::from_utf8(output.stdout)
        .map_err(|_| "Sunucu yanıtı geçerli UTF-8 değil.".to_string())?;
    parse_update_manifest_json(&body)
}

fn open_url_xdg(url: &str) {
    let safe_url = if parse_https_url(url).is_ok() {
        url
    } else {
        RELEASES_PAGE_URL
    };
    let _ = Command::new("xdg-open")
        .arg(safe_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

enum UpdateCheckOutcome {
    UpToDate(String),
    Available(UpdateManifest),
    Failed(String),
}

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
    hud: HudController,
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
    let mic_gain_state = Rc::new(Cell::new(if initial.audio.mic_gain_db.is_finite() {
        initial.audio.mic_gain_db.clamp(-12.0, 18.0)
    } else {
        0.0
    }));
    let mic_gate_db_state = Rc::new(Cell::new(if initial.audio.mic_noise_gate_db.is_finite() {
        initial.audio.mic_noise_gate_db.clamp(-60.0, -10.0)
    } else {
        -40.0
    }));
    let mic_ptt_hotkey_state = Rc::new(RefCell::new(initial.audio.mic_ptt_hotkey.clone()));
    let mic_monitor: Rc<RefCell<Option<MicLevelMonitor>>> = Rc::new(RefCell::new(None));
    let save_hotkey_state = Rc::new(RefCell::new(initial.hotkeys.save_clip.clone()));
    let toggle_hotkey_state = Rc::new(RefCell::new(initial.hotkeys.toggle_replay.clone()));
    let mute_mic_hotkey_state = Rc::new(RefCell::new(initial.hotkeys.toggle_mic_mute.clone()));
    let manual_hotkey_state = Rc::new(RefCell::new(initial.hotkeys.toggle_manual_record.clone()));
    let sound_path_state = Rc::new(RefCell::new(initial.general.notification_sound_path.clone()));
    let hud_pos_state = Rc::new(Cell::new(initial.general.hud_position));
    let hud_opacity_state = Rc::new(Cell::new(initial.general.hud_opacity.clamp(25, 100)));
    let hud_duration_ms_state = Rc::new(Cell::new(initial.general.hud_duration_ms.clamp(1500, 5000)));
    let hud_size_state = Rc::new(Cell::new(initial.general.hud_size));
    let discord_mb_state = Rc::new(Cell::new(initial.export.discord_target_mb));
    let discord_kbps_state = Rc::new(Cell::new(initial.export.discord_audio_kbps));
    let clips_dir_state = Rc::new(RefCell::new(initial.general.clips_dir.clone()));
    let temp_dir_state = Rc::new(RefCell::new(initial.general.temp_dir.clone()));
    let date_dot_state = Rc::new(Cell::new(initial.naming.date_separator == "."));
    let aliases_state = Rc::new(RefCell::new(initial.naming.custom_game_aliases.clone()));
    let skipped_version_state = Rc::new(RefCell::new(initial.updates.skipped_version.clone()));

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
        ("updates", "Güncelleme"),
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

    // --- Mikrofon İşleme ve Test (Canlı VU Metre, Kazanç, Gürültü Eşiği, Bas-Konuş) ---
    audio_body.append(&make_section_label("Mikrofon İşleme ve Test"));
    let mic_dsp_card = make_card();

    let vu_level = Rc::new(Cell::new((0.0f32, -60.0f32)));
    let mic_gate_sw = gtk4::Switch::builder()
        .active(initial.audio.mic_noise_gate_enabled)
        .build();
    let vu_area = gtk4::DrawingArea::builder()
        .hexpand(true)
        .height_request(22)
        .build();
    {
        let vu_level_c = Rc::clone(&vu_level);
        let mic_gate_sw_c = mic_gate_sw.clone();
        let mic_gate_db_c = Rc::clone(&mic_gate_db_state);
        vu_area.set_draw_func(move |_, cr, width, height| {
            if width <= 0 || height <= 0 {
                return;
            }
            let w = f64::from(width);
            let h = f64::from(height);
            let (peak, _dbfs) = vu_level_c.get();
            let norm = f64::from(peak.clamp(0.0, 1.0));

            // Arka plan rayı
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.08);
            cr.rectangle(0.0, 2.0, w, (h - 4.0).max(2.0));
            let _ = cr.fill();

            // Seviye çubuğu (teal → kehribar → kırmızı)
            let bar_w = w * norm;
            if bar_w > 0.5 {
                let (r, g, b) = if norm > 0.85 {
                    (0.878, 0.310, 0.310)
                } else if norm > 0.65 {
                    (0.961, 0.725, 0.259)
                } else {
                    (0.176, 0.831, 0.749)
                };
                cr.set_source_rgba(r, g, b, 0.90);
                cr.rectangle(0.0, 2.0, bar_w, (h - 4.0).max(2.0));
                let _ = cr.fill();
            }

            // Gürültü eşiği dikey çizgisi
            if mic_gate_sw_c.is_active() {
                let gate_db = mic_gate_db_c.get().clamp(-60.0, -10.0);
                let gate_linear = 10.0_f64.powf(f64::from(gate_db) / 20.0).clamp(0.0, 1.0);
                let gx = (gate_linear * w).clamp(1.0, (w - 1.0).max(1.0));
                cr.set_source_rgba(0.961, 0.725, 0.259, 0.95);
                cr.set_line_width(2.0);
                cr.move_to(gx, 0.0);
                cr.line_to(gx, h);
                let _ = cr.stroke();
            }
        });
    }
    let vu_db_lbl = gtk4::Label::builder()
        .label("-60 dBFS")
        .xalign(1.0)
        .css_classes(["settings-vu-db"])
        .build();
    let vu_test_btn = gtk4::Button::builder()
        .label("Testi Başlat")
        .valign(gtk4::Align::Center)
        .build();
    let vu_gen: Rc<Cell<u64>> = Rc::new(Cell::new(0));
    let stop_vu_test: Rc<dyn Fn()> = {
        let mic_monitor_c = Rc::clone(&mic_monitor);
        let vu_gen_c = Rc::clone(&vu_gen);
        let vu_level_c = Rc::clone(&vu_level);
        let vu_area_c = vu_area.clone();
        let vu_db_c = vu_db_lbl.clone();
        let vu_btn_c = vu_test_btn.clone();
        Rc::new(move || {
            vu_gen_c.set(vu_gen_c.get().wrapping_add(1));
            if let Some(mut mon) = mic_monitor_c.borrow_mut().take() {
                mon.stop();
            }
            vu_level_c.set((0.0, -60.0));
            vu_db_c.set_label("-60 dBFS");
            vu_area_c.queue_draw();
            vu_btn_c.set_label("Testi Başlat");
        })
    };
    let start_vu_test: Rc<dyn Fn()> = {
        let mic_monitor_c = Rc::clone(&mic_monitor);
        let vu_gen_c = Rc::clone(&vu_gen);
        let vu_level_c = Rc::clone(&vu_level);
        let vu_area_c = vu_area.clone();
        let vu_db_c = vu_db_lbl.clone();
        let vu_btn_c = vu_test_btn.clone();
        let mic_ids_c = Rc::clone(&mic_ids);
        let mic_dd_c = mic_dd.clone();
        let dialog_weak = dialog.downgrade();
        let stop_vu_c = Rc::clone(&stop_vu_test);
        Rc::new(move || {
            let next_gen = vu_gen_c.get().wrapping_add(1);
            vu_gen_c.set(next_gen);
            if let Some(mut prev) = mic_monitor_c.borrow_mut().take() {
                prev.stop();
            }
            let src = mic_ids_c
                .borrow()
                .get(mic_dd_c.selected() as usize)
                .cloned()
                .unwrap_or_else(|| "default_input".to_string());
            let mon = MicLevelMonitor::start(src);
            *mic_monitor_c.borrow_mut() = Some(mon);
            vu_btn_c.set_label("Testi Durdur");

            let mic_monitor_poll = Rc::clone(&mic_monitor_c);
            let vu_gen_poll = Rc::clone(&vu_gen_c);
            let vu_level_poll = Rc::clone(&vu_level_c);
            let vu_area_poll = vu_area_c.clone();
            let vu_db_poll = vu_db_c.clone();
            let dlg_weak = dialog_weak.clone();
            let stop_vu_poll = Rc::clone(&stop_vu_c);
            let started_at = Instant::now();
            let saw_active = Cell::new(false);
            glib::timeout_add_local(Duration::from_millis(50), move || {
                if vu_gen_poll.get() != next_gen {
                    return glib::ControlFlow::Break;
                }
                if dlg_weak.upgrade().is_none() {
                    if let Some(mut mon) = mic_monitor_poll.borrow_mut().take() {
                        mon.stop();
                    }
                    return glib::ControlFlow::Break;
                }
                let status = {
                    let guard = mic_monitor_poll.borrow();
                    let Some(mon) = guard.as_ref() else {
                        return glib::ControlFlow::Break;
                    };
                    if mon.is_active() {
                        saw_active.set(true);
                        Some(mon.level())
                    } else if saw_active.get()
                        || started_at.elapsed() >= Duration::from_millis(800)
                    {
                        None
                    } else {
                        // İşçi iş parçacığı `parec`/`ffmpeg` başlatırken kısa süre bekle
                        return glib::ControlFlow::Continue;
                    }
                };
                match status {
                    Some((peak, dbfs)) => {
                        vu_level_poll.set((peak, dbfs));
                        vu_db_poll.set_label(&format!("{dbfs:.0} dBFS"));
                        vu_area_poll.queue_draw();
                        glib::ControlFlow::Continue
                    }
                    None => {
                        stop_vu_poll();
                        glib::ControlFlow::Break
                    }
                }
            });
        })
    };
    {
        let mic_monitor_c = Rc::clone(&mic_monitor);
        let stop_vu = Rc::clone(&stop_vu_test);
        let start_vu = Rc::clone(&start_vu_test);
        vu_test_btn.connect_clicked(move |_| {
            if mic_monitor_c.borrow().is_some() {
                stop_vu();
            } else {
                start_vu();
            }
        });
    }
    {
        let mic_monitor_c = Rc::clone(&mic_monitor);
        let start_vu = Rc::clone(&start_vu_test);
        mic_dd.connect_selected_notify(move |_| {
            if mic_monitor_c.borrow().is_some() {
                start_vu();
            }
        });
    }
    let vu_row_wrap = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(6)
        .css_classes(["settings-row"])
        .build();
    let vu_header = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(12)
        .build();
    let vu_title_col = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(2)
        .hexpand(true)
        .build();
    vu_title_col.append(
        &gtk4::Label::builder()
            .label("Canlı Mikrofon Testi (VU Metre)")
            .xalign(0.0)
            .css_classes(["settings-row-title"])
            .build(),
    );
    vu_title_col.append(
        &gtk4::Label::builder()
            .label("Mikrofon giriş seviyesini anlık olarak kontrol edin (durdurulunca 0 kaynak kullanır).")
            .xalign(0.0)
            .wrap(true)
            .css_classes(["settings-row-desc"])
            .build(),
    );
    vu_header.append(&vu_title_col);
    vu_header.append(&vu_test_btn);
    let vu_meter_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(10)
        .css_classes(["settings-vu-box"])
        .build();
    vu_meter_box.append(&vu_area);
    vu_meter_box.append(&vu_db_lbl);
    vu_row_wrap.append(&vu_header);
    vu_row_wrap.append(&vu_meter_box);
    mic_dsp_card.append(&vu_row_wrap);

    // Mikrofon Kazancı (-12..=18 dB)
    let gain_ctrl = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk4::Align::Center)
        .build();
    let gain_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, -12.0, 18.0, 0.5);
    gain_scale.set_value(f64::from(mic_gain_state.get()));
    gain_scale.set_draw_value(false);
    gain_scale.set_width_request(150);
    let gain_lbl = gtk4::Label::builder()
        .label(format!("{:+.1} dB", mic_gain_state.get()))
        .width_chars(8)
        .xalign(1.0)
        .css_classes(["settings-row-desc", "tabular-nums"])
        .build();
    {
        let gs = Rc::clone(&mic_gain_state);
        let gl = gain_lbl.clone();
        gain_scale.connect_value_changed(move |sc| {
            let v = (sc.value() as f32).clamp(-12.0, 18.0);
            gs.set(v);
            gl.set_label(&format!("{v:+.1} dB"));
        });
    }
    gain_ctrl.append(&gain_scale);
    gain_ctrl.append(&gain_lbl);
    let (r_row, _) = make_row(
        "Mikrofon Kazancı",
        "Mikrofon sesini yazılımsal olarak artırır veya kısar (-12 ile +18 dB).",
        &gain_ctrl,
        false,
    );
    mic_dsp_card.append(&r_row);

    // Gürültü Eşiği (Noise Gate)
    let gate_ctrl = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk4::Align::Center)
        .build();
    let gate_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, -60.0, -10.0, 1.0);
    gate_scale.set_value(f64::from(mic_gate_db_state.get()));
    gate_scale.set_draw_value(false);
    gate_scale.set_width_request(120);
    gate_scale.set_sensitive(initial.audio.mic_noise_gate_enabled);
    let gate_lbl = gtk4::Label::builder()
        .label(format!("{:.0} dB", mic_gate_db_state.get()))
        .width_chars(6)
        .xalign(1.0)
        .css_classes(["settings-row-desc", "tabular-nums"])
        .build();
    {
        let gs = Rc::clone(&mic_gate_db_state);
        let gl = gate_lbl.clone();
        let va = vu_area.clone();
        gate_scale.connect_value_changed(move |sc| {
            let v = (sc.value() as f32).clamp(-60.0, -10.0);
            gs.set(v);
            gl.set_label(&format!("{v:.0} dB"));
            va.queue_draw();
        });
    }
    {
        let sc = gate_scale.clone();
        let va = vu_area.clone();
        mic_gate_sw.connect_state_set(move |_, active| {
            sc.set_sensitive(active);
            va.queue_draw();
            glib::Propagation::Proceed
        });
    }
    gate_ctrl.append(&gate_scale);
    gate_ctrl.append(&gate_lbl);
    gate_ctrl.append(&mic_gate_sw);
    let (r_row, _) = make_row(
        "Gürültü Eşiği",
        "Bu seviyenin altındaki klavye ve ortam seslerini otomatik keser.",
        &gate_ctrl,
        false,
    );
    mic_dsp_card.append(&r_row);

    // Bas-Konuş (Push-to-Talk)
    let ptt_sw = gtk4::Switch::builder()
        .active(initial.audio.mic_ptt_enabled)
        .build();
    let (ptt_hk_ctrl, ptt_hk_keycap) = build_keybind_control(
        &initial.audio.mic_ptt_hotkey,
        Rc::clone(&mic_ptt_hotkey_state),
    );
    let ptt_clear_btn = gtk4::Button::builder()
        .label("Temizle")
        .tooltip_text("Bas-Konuş tuşunu kaldır")
        .valign(gtk4::Align::Center)
        .build();
    {
        let ps = Rc::clone(&mic_ptt_hotkey_state);
        let pl = ptt_hk_keycap.clone();
        ptt_clear_btn.connect_clicked(move |_| {
            ps.borrow_mut().clear();
            pl.set_label("Atanmadı");
        });
    }
    ptt_hk_ctrl.append(&ptt_clear_btn);
    ptt_hk_ctrl.append(&ptt_sw);
    let (r_row, _) = make_row(
        "Bas-Konuş (Push-to-Talk)",
        "Etkinleştirildiğinde mikrofon yalnızca belirlenen tuş basılıyken açık kalır.",
        &ptt_hk_ctrl,
        false,
    );
    mic_dsp_card.append(&r_row);
    audio_body.append(&mic_dsp_card);

    // Diyalog kapandığında veya 'Ses' sekmesinden ayrılınca mikrofon testini kesin olarak durdur (0% boşta CPU)
    {
        let stop_vu_tab = Rc::clone(&stop_vu_test);
        stack.connect_visible_child_name_notify(move |st| {
            if st.visible_child_name().as_deref() != Some("audio") {
                stop_vu_tab();
            }
        });
    }
    {
        let stop_vu_close = Rc::clone(&stop_vu_test);
        dialog.connect_closed(move |_| {
            stop_vu_close();
        });
    }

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

    let (manual_hk_ctrl, manual_hk_keycap) = build_keybind_control(
        &initial.hotkeys.toggle_manual_record,
        Rc::clone(&manual_hotkey_state),
    );
    let manual_clear_btn = gtk4::Button::builder()
        .label("Temizle")
        .tooltip_text("Uzun kayıt kısayolunu kaldır")
        .valign(gtk4::Align::Center)
        .build();
    {
        let ms = Rc::clone(&manual_hotkey_state);
        let ml = manual_hk_keycap.clone();
        manual_clear_btn.connect_clicked(move |_| {
            ms.borrow_mut().clear();
            ml.set_label("Atanmadı");
        });
    }
    manual_hk_ctrl.append(&manual_clear_btn);
    let (r_row, _) = make_row(
        "Uzun Kaydı Başlat / Durdur",
        "Süreli klip yerine durdurana kadar tam oturum kaydı başlatır veya bitirir.",
        &manual_hk_ctrl,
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
        let manual_s = Rc::clone(&manual_hotkey_state);
        let save_lbl = save_hk_keycap.clone();
        let toggle_lbl = toggle_hk_keycap.clone();
        let mute_lbl = mute_mic_hk_keycap.clone();
        let manual_lbl = manual_hk_keycap.clone();
        reset_hk_btn.connect_clicked(move |_| {
            let def = AppConfig::default();
            *save_s.borrow_mut() = def.hotkeys.save_clip.clone();
            *toggle_s.borrow_mut() = def.hotkeys.toggle_replay.clone();
            *mute_s.borrow_mut() = def.hotkeys.toggle_mic_mute.clone();
            *manual_s.borrow_mut() = def.hotkeys.toggle_manual_record.clone();
            save_lbl.set_label(&def.hotkeys.save_clip.replace('+', " + "));
            toggle_lbl.set_label(&def.hotkeys.toggle_replay.replace('+', " + "));
            if def.hotkeys.toggle_mic_mute.trim().is_empty() {
                mute_lbl.set_label("Atanmadı");
            } else {
                mute_lbl.set_label(&def.hotkeys.toggle_mic_mute.replace('+', " + "));
            }
            if def.hotkeys.toggle_manual_record.trim().is_empty() {
                manual_lbl.set_label("Atanmadı");
            } else {
                manual_lbl.set_label(&def.hotkeys.toggle_manual_record.replace('+', " + "));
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
        .label("rustrec save · record · mute-mic")
        .css_classes(["settings-info-pill"])
        .build();
    let (r_row, _) = make_row(
        "Hyprland / Sway Komutu",
        "Kısayolu masaüstü yöneticinizden doğrudan 'rustrec save' / 'rustrec toggle' / 'rustrec record toggle' / 'rustrec mute-mic' olarak da bağlayabilirsiniz.",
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
        "Bildirim Konumu",
        "Kısa süreli 'Klip Kaydedildi' rozetinin görüneceği köşe.",
        &hud_pos_seg,
        false,
    );
    notify_card.append(&r_row);

    let hud_op_ctrl = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk4::Align::Center)
        .build();
    let hud_op_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 25.0, 100.0, 1.0);
    hud_op_scale.set_value(f64::from(hud_opacity_state.get()));
    hud_op_scale.set_draw_value(false);
    hud_op_scale.set_width_request(140);
    let hud_op_lbl = gtk4::Label::builder()
        .label(format!("{}%", hud_opacity_state.get()))
        .width_chars(5)
        .xalign(1.0)
        .css_classes(["settings-row-desc", "tabular-nums"])
        .build();
    {
        let os = Rc::clone(&hud_opacity_state);
        let ol = hud_op_lbl.clone();
        hud_op_scale.connect_value_changed(move |sc| {
            let v = sc.value().round().clamp(25.0, 100.0) as u8;
            os.set(v);
            ol.set_label(&format!("{v}%"));
        });
    }
    hud_op_ctrl.append(&hud_op_scale);
    hud_op_ctrl.append(&hud_op_lbl);
    let (r_row, _) = make_row(
        "Bildirim Opaklığı",
        "Oyun içi rozetin saydamlık düzeyi (%25 – %100).",
        &hud_op_ctrl,
        false,
    );
    notify_card.append(&r_row);

    let hud_dur_ctrl = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk4::Align::Center)
        .build();
    let hud_dur_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 1.5, 5.0, 0.5);
    hud_dur_scale.set_value(f64::from(hud_duration_ms_state.get()) / 1000.0);
    hud_dur_scale.set_draw_value(false);
    hud_dur_scale.set_width_request(140);
    let hud_dur_lbl = gtk4::Label::builder()
        .label(format!("{:.1} sn", f64::from(hud_duration_ms_state.get()) / 1000.0))
        .width_chars(6)
        .xalign(1.0)
        .css_classes(["settings-row-desc", "tabular-nums"])
        .build();
    {
        let ds = Rc::clone(&hud_duration_ms_state);
        let dl = hud_dur_lbl.clone();
        hud_dur_scale.connect_value_changed(move |sc| {
            let secs = sc.value().clamp(1.5, 5.0);
            ds.set((secs * 1000.0).round() as u32);
            dl.set_label(&format!("{secs:.1} sn"));
        });
    }
    hud_dur_ctrl.append(&hud_dur_scale);
    hud_dur_ctrl.append(&hud_dur_lbl);
    let (r_row, _) = make_row(
        "Görünme Süresi",
        "Rozetin ekranda kalma süresi (1.5 – 5 sn).",
        &hud_dur_ctrl,
        false,
    );
    notify_card.append(&r_row);

    let hud_size_c = Rc::clone(&hud_size_state);
    let (hud_size_seg, _) = make_segmented_pills(
        &[
            (HudSize::Compact, "Kompakt"),
            (HudSize::Normal, "Normal"),
            (HudSize::Large, "Büyük"),
        ],
        initial.general.hud_size,
        Rc::new(move |v| hud_size_c.set(v)),
    );
    let (r_row, _) = make_row(
        "Bildirim Boyutu",
        "Oyun içi rozetin boyutunu seçin.",
        &hud_size_seg,
        false,
    );
    notify_card.append(&r_row);

    let hud_details_sw = gtk4::Switch::builder()
        .active(initial.general.hud_show_details)
        .build();
    let (r_row, _) = make_row(
        "Klip Ayrıntılarını Göster",
        "Rozetin altında oyun adı ve klip süresi gibi kısa bilgi satırını gösterir.",
        &hud_details_sw,
        false,
    );
    notify_card.append(&r_row);

    let hud_preview_btn = gtk4::Button::builder()
        .label("Bildirimi Önizle")
        .build();
    {
        let hud_c = hud.clone();
        let pos_s = Rc::clone(&hud_pos_state);
        let op_s = Rc::clone(&hud_opacity_state);
        let dur_s = Rc::clone(&hud_duration_ms_state);
        let size_s = Rc::clone(&hud_size_state);
        let det_sw = hud_details_sw.clone();
        hud_preview_btn.connect_clicked(move |_| {
            hud_c.preview_custom(
                pos_s.get(),
                op_s.get(),
                dur_s.get(),
                size_s.get(),
                det_sw.is_active(),
            );
        });
    }
    let (r_row, _) = make_row(
        "Önizleme",
        "Seçili konum, boyut ve saydamlık ayarlarıyla örnek bir bildirim gösterir.",
        &hud_preview_btn,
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

    // --- Özel Oyun Adı Eşlemeleri ---
    st_body.append(&make_section_label("Özel Oyun Adı Eşlemeleri"));
    let alias_card = make_card();
    let alias_add_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .css_classes(["settings-row"])
        .build();
    let alias_pattern_entry = gtk4::Entry::builder()
        .placeholder_text("Pencere veya işlem adı (örn. valorant)")
        .hexpand(true)
        .build();
    let alias_name_entry = gtk4::Entry::builder()
        .placeholder_text("Görünen oyun adı (örn. Valorant)")
        .hexpand(true)
        .build();
    let alias_add_btn = gtk4::Button::builder()
        .label("Ekle")
        .valign(gtk4::Align::Center)
        .build();
    alias_add_row.append(&alias_pattern_entry);
    alias_add_row.append(&alias_name_entry);
    alias_add_row.append(&alias_add_btn);
    alias_card.append(&alias_add_row);

    let alias_list_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .build();
    alias_card.append(&alias_list_box);

    type RefreshAliasesSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
    let refresh_aliases_cell: RefreshAliasesSlot = Rc::new(RefCell::new(None));
    let refresh_aliases: Rc<dyn Fn()> = {
        let aliases_state = Rc::clone(&aliases_state);
        let alias_list_box = alias_list_box.clone();
        let refresh_aliases_cell = Rc::clone(&refresh_aliases_cell);
        Rc::new(move || {
            while let Some(child) = alias_list_box.first_child() {
                alias_list_box.remove(&child);
            }
            let items = aliases_state.borrow().clone();
            if items.is_empty() {
                let empty = gtk4::Label::builder()
                    .label("Henüz özel eşleme eklenmedi. Steam veya Epic dışında kalan oyunlar için kural ekleyebilirsiniz.")
                    .xalign(0.0)
                    .wrap(true)
                    .css_classes(["settings-row-desc", "settings-alias-row"])
                    .build();
                alias_list_box.append(&empty);
                return;
            }
            for (idx, rule) in items.into_iter().enumerate() {
                let row = gtk4::Box::builder()
                    .orientation(gtk4::Orientation::Horizontal)
                    .spacing(10)
                    .css_classes(["settings-alias-row"])
                    .build();
                let pat = gtk4::Label::builder()
                    .label(&rule.pattern)
                    .css_classes(["settings-info-pill"])
                    .build();
                let arrow = gtk4::Label::builder()
                    .label("→")
                    .css_classes(["settings-row-desc"])
                    .build();
                let name = gtk4::Label::builder()
                    .label(&rule.display_name)
                    .xalign(0.0)
                    .hexpand(true)
                    .css_classes(["settings-row-title"])
                    .build();
                let rm = gtk4::Button::builder()
                    .label("Kaldır")
                    .valign(gtk4::Align::Center)
                    .build();
                let as_rm = Rc::clone(&aliases_state);
                let cell_rm = Rc::clone(&refresh_aliases_cell);
                rm.connect_clicked(move |_| {
                    let mut list = as_rm.borrow_mut();
                    if idx < list.len() {
                        list.remove(idx);
                    }
                    drop(list);
                    if let Some(cb) = cell_rm.borrow().as_ref() {
                        cb();
                    }
                });
                row.append(&pat);
                row.append(&arrow);
                row.append(&name);
                row.append(&rm);
                alias_list_box.append(&row);
            }
        })
    };
    *refresh_aliases_cell.borrow_mut() = Some(Rc::clone(&refresh_aliases));
    refresh_aliases();

    {
        let aliases_state = Rc::clone(&aliases_state);
        let pat_e = alias_pattern_entry.clone();
        let name_e = alias_name_entry.clone();
        let refresh = Rc::clone(&refresh_aliases);
        alias_add_btn.connect_clicked(move |_| {
            let pattern = pat_e.text().trim().to_string();
            let display_name = name_e.text().trim().to_string();
            if pattern.is_empty() || display_name.is_empty() {
                return;
            }
            aliases_state.borrow_mut().push(GameAliasRule {
                pattern,
                display_name,
            });
            pat_e.set_text("");
            name_e.set_text("");
            refresh();
        });
    }
    st_body.append(&alias_card);
    stack.add_named(&st_scroll, Some("storage"));

    // ==================== 6. GÜNCELLEME ====================
    let (upd_scroll, upd_body) = make_tab_page();
    upd_body.append(&make_tab_banner(
        "software-update-available-symbolic",
        "Uygulama Güncellemeleri",
        "Yeni sürümleri GitHub üzerinden isteğe bağlı olarak denetleyebilirsiniz.",
    ));
    upd_body.append(&make_section_label("Sürüm Bilgisi"));
    let upd_card = make_card();

    let current_ver = env!("CARGO_PKG_VERSION");
    let ver_pill = gtk4::Label::builder()
        .label(format!("v{current_ver}"))
        .css_classes(["settings-info-pill"])
        .build();
    let (r_row, _) = make_row(
        "Yüklü Sürüm",
        "Sisteminizde çalışan mevcut RustRec sürümü.",
        &ver_pill,
        true,
    );
    upd_card.append(&r_row);

    let upd_actions = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk4::Align::Center)
        .build();
    let upd_check_btn = gtk4::Button::builder()
        .label("Güncellemeleri Denetle")
        .build();
    let upd_open_btn = gtk4::Button::builder()
        .label("GitHub Sayfasını Aç")
        .build();
    upd_actions.append(&upd_check_btn);
    upd_actions.append(&upd_open_btn);
    let (r_row, upd_status_lbl) = make_row(
        "Güncelleme Denetimi",
        "Sürüm bilgisini kontrol etmek için düğmeye basın.",
        &upd_actions,
        false,
    );
    upd_card.append(&r_row);

    let upd_notes_lbl = gtk4::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .visible(false)
        .margin_start(18)
        .margin_end(18)
        .margin_bottom(12)
        .css_classes(["settings-update-note"])
        .build();
    upd_card.append(&upd_notes_lbl);

    let latest_release_url: Rc<RefCell<String>> =
        Rc::new(RefCell::new(RELEASES_PAGE_URL.to_string()));
    {
        let url_ref = Rc::clone(&latest_release_url);
        upd_open_btn.connect_clicked(move |_| {
            open_url_xdg(&url_ref.borrow());
        });
    }
    {
        let status_lbl = upd_status_lbl.clone();
        let notes_lbl = upd_notes_lbl.clone();
        let url_ref = Rc::clone(&latest_release_url);
        let dlg_weak = dialog.downgrade();
        upd_check_btn.connect_clicked(move |btn| {
            btn.set_sensitive(false);
            status_lbl.remove_css_class("settings-update-error");
            status_lbl.set_label("Güncellemeler denetleniyor…");
            notes_lbl.set_visible(false);

            let (tx, rx) = mpsc::channel::<UpdateCheckOutcome>();
            thread::spawn(move || {
                let res = match fetch_update_manifest_via_curl() {
                    Ok(manifest) => {
                        if is_newer_version(current_ver, &manifest.version) {
                            UpdateCheckOutcome::Available(manifest)
                        } else {
                            UpdateCheckOutcome::UpToDate(manifest.version)
                        }
                    }
                    Err(err) => UpdateCheckOutcome::Failed(err),
                };
                let _ = tx.send(res);
            });

            let status_lbl = status_lbl.clone();
            let notes_lbl = notes_lbl.clone();
            let url_ref = Rc::clone(&url_ref);
            let btn_weak = btn.downgrade();
            let dlg_weak = dlg_weak.clone();
            glib::timeout_add_local(Duration::from_millis(80), move || {
                if dlg_weak.upgrade().is_none() {
                    return glib::ControlFlow::Break;
                }
                match rx.try_recv() {
                    Ok(UpdateCheckOutcome::UpToDate(ver)) => {
                        status_lbl.set_label(&format!("Güncelsiniz (son sürüm: v{ver})."));
                        if let Some(b) = btn_weak.upgrade() {
                            b.set_sensitive(true);
                        }
                        glib::ControlFlow::Break
                    }
                    Ok(UpdateCheckOutcome::Available(manifest)) => {
                        status_lbl.set_label(&format!(
                            "Yeni sürüm mevcut: v{} (yüklü: v{current_ver})",
                            manifest.version
                        ));
                        if let Some(url) = manifest
                            .release_url
                            .filter(|u| parse_https_url(u).is_ok())
                        {
                            *url_ref.borrow_mut() = url;
                        }
                        let note_trimmed = manifest.notes.trim();
                        if !note_trimmed.is_empty() {
                            notes_lbl.set_label(note_trimmed);
                            notes_lbl.set_visible(true);
                        }
                        if let Some(b) = btn_weak.upgrade() {
                            b.set_sensitive(true);
                        }
                        glib::ControlFlow::Break
                    }
                    Ok(UpdateCheckOutcome::Failed(err)) => {
                        status_lbl.add_css_class("settings-update-error");
                        status_lbl.set_label(&err);
                        if let Some(b) = btn_weak.upgrade() {
                            b.set_sensitive(true);
                        }
                        glib::ControlFlow::Break
                    }
                    Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        if let Some(b) = btn_weak.upgrade() {
                            b.set_sensitive(true);
                        }
                        glib::ControlFlow::Break
                    }
                }
            });
        });
    }
    upd_body.append(&upd_card);

    upd_body.append(&make_section_label("Tercihler"));
    let upd_pref_card = make_card();
    let upd_auto_sw = gtk4::Switch::builder()
        .active(initial.updates.auto_check)
        .build();
    let (r_row, _) = make_row(
        "Açılışta Güncelleme Denetle",
        "Uygulama açıldığında yeni sürüm olup olmadığını arka planda denetler.",
        &upd_auto_sw,
        true,
    );
    upd_pref_card.append(&r_row);

    if let Some(ref skipped) = initial.updates.skipped_version {
        let reset_skip_btn = gtk4::Button::builder()
            .label("Sıfırla")
            .build();
        let (skip_row, skip_desc_lbl) = make_row(
            "Atlanan Sürüm",
            &format!("v{skipped} sürümü için hatırlatma kapatılmış."),
            &reset_skip_btn,
            false,
        );
        let skip_s = Rc::clone(&skipped_version_state);
        reset_skip_btn.connect_clicked(move |btn| {
            *skip_s.borrow_mut() = None;
            skip_desc_lbl.set_label("Atlanan sürüm sıfırlandı (kaydedilince uygulanır).");
            btn.set_sensitive(false);
        });
        upd_pref_card.append(&skip_row);
    }
    upd_body.append(&upd_pref_card);
    stack.add_named(&upd_scroll, Some("updates"));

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
            cfg.audio.mic_gain_db = mic_gain_state.get().clamp(-12.0, 18.0);
            cfg.audio.mic_noise_gate_enabled = mic_gate_sw.is_active();
            cfg.audio.mic_noise_gate_db = mic_gate_db_state.get().clamp(-60.0, -10.0);
            cfg.audio.mic_ptt_enabled = ptt_sw.is_active();
            cfg.audio.mic_ptt_hotkey = mic_ptt_hotkey_state.borrow().trim().to_string();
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
            cfg.hotkeys.toggle_manual_record = manual_hotkey_state.borrow().trim().to_string();
            cfg.general.notifications_enabled = notify_sw.is_active();
            cfg.general.notification_sound_path = sound_path_state.borrow().clone();
            cfg.general.hud_overlay_enabled = hud_sw.is_active();
            cfg.general.hud_position = hud_pos_state.get();
            cfg.general.hud_opacity = hud_opacity_state.get().clamp(25, 100);
            cfg.general.hud_duration_ms = hud_duration_ms_state.get().clamp(1000, 10_000);
            cfg.general.hud_size = hud_size_state.get();
            cfg.general.hud_show_details = hud_details_sw.is_active();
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
            cfg.naming.custom_game_aliases = aliases_state.borrow().clone();
            cfg.general.autostart_replay = autostart_sw.is_active();
            cfg.general.start_menu_shortcut = start_menu_sw.is_active();
            cfg.updates.auto_check = upd_auto_sw.is_active();
            cfg.updates.skipped_version = skipped_version_state.borrow().clone();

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_update_manifest_json_reads_fields_and_skips_nested() {
        let json = r#"{
            "version": "0.2.1",
            "published_at": "2026-12-27T10:00:00Z",
            "notes": "Hata d\u00fczeltmeleri\n- Yeni \"kesit\" \u00f6zelli\u011fi",
            "release_url": "https://github.com/trvrgmr/RustRec/releases/tag/v0.2.1",
            "windows_x64": {
                "url": "https://example.com/app.zip",
                "sha256": "deadbeef",
                "size_bytes": 123456
            },
            "tags": ["stable", "linux"]
        }"#;
        let manifest = parse_update_manifest_json(json).expect("valid manifest");
        assert_eq!(manifest.version, "0.2.1");
        assert_eq!(manifest.published_at.as_deref(), Some("2026-12-27T10:00:00Z"));
        assert!(manifest.notes.contains("düzeltmeleri"));
        assert!(manifest.notes.contains("\"kesit\" özelliği"));
        assert_eq!(
            manifest.release_url.as_deref(),
            Some("https://github.com/trvrgmr/RustRec/releases/tag/v0.2.1")
        );
        assert!(parse_update_manifest_json(r#"{"notes": "no version"}"#).is_err());
    }
}
