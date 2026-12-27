use std::mem;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use rustrec_core::AppConfig;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    PostMessageW, PostQuitMessage, RegisterClassW, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, HWND_MESSAGE, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, MSG, WH_KEYBOARD_LL,
    WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_USER, WNDCLASSW,
};

use crate::hotkeys::parse_hotkey;
use crate::service::DaemonService;

const HOTKEY_ID_SAVE: i32 = 1;
const HOTKEY_ID_TOGGLE: i32 = 2;
const HOTKEY_ID_MUTE_MIC: i32 = 3;
const HOTKEY_ID_MANUAL: i32 = 4;
const WM_RELOAD_HOTKEYS: u32 = WM_USER + 101;
const WM_QUIT_HOTKEYS: u32 = WM_USER + 102;
const DEBOUNCE_MS: u64 = 500;

const VK_SHIFT: i32 = 0x10;
const VK_CONTROL: i32 = 0x11;
const VK_MENU: i32 = 0x12;
const VK_LWIN: i32 = 0x5B;
const VK_RWIN: i32 = 0x5C;

#[derive(Clone, Copy, Debug)]
struct BoundHotkey {
    id: i32,
    vk: u32,
    ctrl: bool,
    alt: bool,
    shift: bool,
    super_key: bool,
}

#[derive(Clone, Copy, Debug)]
struct PttBinding {
    vk: u32,
    ctrl: bool,
    alt: bool,
    shift: bool,
    super_key: bool,
}

static HOTKEY_SERVICE: OnceLock<Mutex<Option<Arc<DaemonService>>>> = OnceLock::new();
static BOUND_HOTKEYS: OnceLock<Mutex<Vec<BoundHotkey>>> = OnceLock::new();
static PTT_BINDING: OnceLock<Mutex<Option<PttBinding>>> = OnceLock::new();
static PTT_HELD: AtomicBool = AtomicBool::new(false);
static LAST_SAVE_MS: AtomicU64 = AtomicU64::new(0);
static LAST_TOGGLE_MS: AtomicU64 = AtomicU64::new(0);
static LAST_MUTE_MIC_MS: AtomicU64 = AtomicU64::new(0);
static LAST_MANUAL_MS: AtomicU64 = AtomicU64::new(0);
static HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn should_fire(slot: &AtomicU64) -> bool {
    let now = now_ms();
    let prev = slot.load(Ordering::Acquire);
    if now.saturating_sub(prev) < DEBOUNCE_MS {
        return false;
    }
    slot.compare_exchange(prev, now, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn build_bindings(cfg: &AppConfig) -> Vec<BoundHotkey> {
    let mut out = Vec::new();
    for (id, raw) in [
        (HOTKEY_ID_SAVE, cfg.hotkeys.save_clip.as_str()),
        (HOTKEY_ID_TOGGLE, cfg.hotkeys.toggle_replay.as_str()),
        (HOTKEY_ID_MUTE_MIC, cfg.hotkeys.toggle_mic_mute.as_str()),
        (HOTKEY_ID_MANUAL, cfg.hotkeys.toggle_manual_record.as_str()),
    ] {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(spec) = parse_hotkey(trimmed) else {
            tracing::warn!(hotkey = %trimmed, "Geçersiz Windows kısayolu atlandı");
            continue;
        };
        let Some((vk, _mods)) = spec.win32_vk_and_mods() else {
            tracing::warn!(hotkey = %trimmed, "Windows sanal tuş karşılığı bulunamadı");
            continue;
        };
        out.push(BoundHotkey {
            id,
            vk,
            ctrl: spec.ctrl,
            alt: spec.alt,
            shift: spec.shift,
            super_key: spec.super_key,
        });
    }
    out
}

fn build_ptt_binding(cfg: &AppConfig) -> Option<PttBinding> {
    if !cfg.audio.mic_ptt_enabled {
        return None;
    }
    let trimmed = cfg.audio.mic_ptt_hotkey.trim();
    if trimmed.is_empty() {
        return None;
    }
    let spec = parse_hotkey(trimmed).ok()?;
    let (vk, _mods) = spec.win32_vk_and_mods()?;
    Some(PttBinding {
        vk,
        ctrl: spec.ctrl,
        alt: spec.alt,
        shift: spec.shift,
        super_key: spec.super_key,
    })
}

fn update_bound_hotkeys(cfg: &AppConfig) {
    let bindings = build_bindings(cfg);
    let slot = BOUND_HOTKEYS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut guard) = slot.lock() {
        *guard = bindings;
    }
    let ptt = build_ptt_binding(cfg);
    let ptt_slot = PTT_BINDING.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = ptt_slot.lock() {
        *guard = ptt;
    }
    if ptt.is_none() && PTT_HELD.swap(false, Ordering::AcqRel) {
        if let Some(svc) = HOTKEY_SERVICE
            .get()
            .and_then(|m| m.lock().ok().and_then(|g| g.clone()))
        {
            svc.set_ptt_active(false);
        }
    }
}

fn register_fallback_hotkeys(hwnd: HWND, cfg: &AppConfig) {
    unsafe {
        UnregisterHotKey(hwnd, HOTKEY_ID_SAVE);
        UnregisterHotKey(hwnd, HOTKEY_ID_TOGGLE);
        UnregisterHotKey(hwnd, HOTKEY_ID_MUTE_MIC);
        UnregisterHotKey(hwnd, HOTKEY_ID_MANUAL);
    }

    for (id, raw) in [
        (HOTKEY_ID_SAVE, cfg.hotkeys.save_clip.as_str()),
        (HOTKEY_ID_TOGGLE, cfg.hotkeys.toggle_replay.as_str()),
        (HOTKEY_ID_MUTE_MIC, cfg.hotkeys.toggle_mic_mute.as_str()),
        (HOTKEY_ID_MANUAL, cfg.hotkeys.toggle_manual_record.as_str()),
    ] {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(spec) = parse_hotkey(trimmed) else {
            continue;
        };
        let Some((vk, mods)) = spec.win32_vk_and_mods() else {
            continue;
        };
        let ok = unsafe { RegisterHotKey(hwnd, id, mods | MOD_NOREPEAT, vk) };
        if ok != 0 {
            tracing::info!(hotkey = %trimmed, id, "Windows RegisterHotKey yedeği kaydedildi");
        } else {
            tracing::warn!(
                hotkey = %trimmed,
                id,
                "Windows RegisterHotKey yedeği kaydedilemedi (başka uygulama kullanıyor olabilir)"
            );
        }
    }
}

fn trigger_hotkey_action(id: i32) {
    let gate = match id {
        HOTKEY_ID_SAVE => &LAST_SAVE_MS,
        HOTKEY_ID_TOGGLE => &LAST_TOGGLE_MS,
        HOTKEY_ID_MUTE_MIC => &LAST_MUTE_MIC_MS,
        HOTKEY_ID_MANUAL => &LAST_MANUAL_MS,
        _ => return,
    };
    if !should_fire(gate) {
        return;
    }

    let service = HOTKEY_SERVICE
        .get()
        .and_then(|m| m.lock().ok().and_then(|g| g.clone()));
    if let Some(svc) = service {
        match id {
            HOTKEY_ID_SAVE => {
                thread::spawn(move || {
                    if let Err(err) = svc.save_clip(None) {
                        tracing::error!(error = %err, "Kısayolla klip kaydedilemedi");
                        crate::notify::send_notification(
                            "RustRec",
                            &format!("Klip kaydedilemedi: {err}"),
                            None,
                        );
                    }
                });
            }
            HOTKEY_ID_TOGGLE => {
                thread::spawn(move || {
                    if let Err(err) = svc.toggle_replay() {
                        tracing::error!(error = %err, "Kısayolla replay değiştirilemedi");
                        crate::notify::send_notification(
                            "RustRec",
                            &format!("Kayıt durumu değiştirilemedi: {err}"),
                            None,
                        );
                    }
                });
            }
            HOTKEY_ID_MUTE_MIC => {
                thread::spawn(move || {
                    if let Err(err) = svc.toggle_mic_mute() {
                        tracing::error!(error = %err, "Kısayolla mikrofon durumu değiştirilemedi");
                        crate::notify::send_notification(
                            "RustRec",
                            &format!("Mikrofon durumu değiştirilemedi: {err}"),
                            None,
                        );
                    }
                });
            }
            HOTKEY_ID_MANUAL => {
                thread::spawn(move || {
                    if let Err(err) = svc.toggle_manual_record() {
                        tracing::error!(error = %err, "Kısayolla uzun kayıt değiştirilemedi");
                        crate::notify::send_notification(
                            "RustRec",
                            &format!("Uzun kayıt durumu değiştirilemedi: {err}"),
                            None,
                        );
                    }
                });
            }
            _ => {}
        }
    }
}

unsafe fn is_key_down(vk: i32) -> bool {
    (GetAsyncKeyState(vk) as u16 & 0x8000) != 0
}

unsafe extern "system" fn ll_keyboard_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if ncode >= 0 {
        let msg = wparam as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

        if is_down || is_up {
            let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
            let alt_down = (kb.flags & LLKHF_ALTDOWN) != 0 || is_key_down(VK_MENU);
            let ctrl_down = is_key_down(VK_CONTROL);
            let shift_down = is_key_down(VK_SHIFT);
            let win_down = is_key_down(VK_LWIN) || is_key_down(VK_RWIN);

            // Bas-konuş (PTT): tuş asla tüketilmez (her zaman CallNextHookEx çağrılır).
            if let Some(ptt) = PTT_BINDING.get().and_then(|s| s.lock().ok().and_then(|g| *g)) {
                if kb.vkCode == ptt.vk {
                    if is_down {
                        let mods_ok = (!ptt.alt || alt_down)
                            && (!ptt.ctrl || ctrl_down)
                            && (!ptt.shift || shift_down)
                            && (!ptt.super_key || win_down);
                        if mods_ok && !PTT_HELD.swap(true, Ordering::AcqRel) {
                            if let Some(svc) = HOTKEY_SERVICE
                                .get()
                                .and_then(|m| m.lock().ok().and_then(|g| g.clone()))
                            {
                                svc.set_ptt_active(true);
                            }
                        }
                    } else if is_up && PTT_HELD.swap(false, Ordering::AcqRel) {
                        if let Some(svc) = HOTKEY_SERVICE
                            .get()
                            .and_then(|m| m.lock().ok().and_then(|g| g.clone()))
                        {
                            svc.set_ptt_active(false);
                        }
                    }
                }
            }

            if is_down {
                let matched = BOUND_HOTKEYS.get().and_then(|slot| {
                    slot.lock().ok().and_then(|list| {
                        list.iter()
                            .find(|b| {
                                b.vk == kb.vkCode
                                    && b.alt == alt_down
                                    && b.ctrl == ctrl_down
                                    && b.shift == shift_down
                                    && b.super_key == win_down
                            })
                            .map(|b| b.id)
                    })
                });

                if let Some(id) = matched {
                    trigger_hotkey_action(id);
                }
            }
        }
    }
    CallNextHookEx(ptr::null_mut(), ncode, wparam, lparam)
}

unsafe extern "system" fn hotkey_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            trigger_hotkey_action(wparam as i32);
            0
        }
        WM_RELOAD_HOTKEYS => {
            let service = HOTKEY_SERVICE
                .get()
                .and_then(|m| m.lock().ok().and_then(|g| g.clone()));
            if let Some(svc) = service {
                let cfg = svc.config_snapshot();
                update_bound_hotkeys(&cfg);
                register_fallback_hotkeys(hwnd, &cfg);
            }
            0
        }
        WM_QUIT_HOTKEYS => {
            UnregisterHotKey(hwnd, HOTKEY_ID_SAVE);
            UnregisterHotKey(hwnd, HOTKEY_ID_TOGGLE);
            UnregisterHotKey(hwnd, HOTKEY_ID_MUTE_MIC);
            UnregisterHotKey(hwnd, HOTKEY_ID_MANUAL);
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn spawn_windows_hotkeys(service: Arc<DaemonService>) {
    let slot = HOTKEY_SERVICE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(Arc::clone(&service));
    }

    let initial_cfg = service.config_snapshot();
    update_bound_hotkeys(&initial_cfg);

    let (tx, rx) = std::sync::mpsc::channel::<isize>();

    let watch_service = Arc::clone(&service);
    thread::Builder::new()
        .name("win-hotkeys-watch".to_string())
        .spawn(move || {
            let Ok(hwnd_raw) = rx.recv() else {
                return;
            };
            if hwnd_raw == 0 {
                return;
            }
            let hwnd = hwnd_raw as HWND;
            let mut config_rx = watch_service.subscribe_config();
            let shutdown_rx = watch_service.subscribe_shutdown();
            let initial_snap = watch_service.config_snapshot();
            let mut last_hotkeys = initial_snap.hotkeys;
            let mut last_ptt = (
                initial_snap.audio.mic_ptt_enabled,
                initial_snap.audio.mic_ptt_hotkey,
            );

            loop {
                if *shutdown_rx.borrow() {
                    unsafe { PostMessageW(hwnd, WM_QUIT_HOTKEYS, 0, 0) };
                    break;
                }
                if config_rx.has_changed().unwrap_or(false) {
                    let updated = config_rx.borrow_and_update().clone();
                    let next_ptt = (updated.audio.mic_ptt_enabled, updated.audio.mic_ptt_hotkey);
                    if updated.hotkeys != last_hotkeys || next_ptt != last_ptt {
                        last_hotkeys = updated.hotkeys;
                        last_ptt = next_ptt;
                        unsafe { PostMessageW(hwnd, WM_RELOAD_HOTKEYS, 0, 0) };
                    }
                }
                thread::sleep(std::time::Duration::from_millis(200));
            }
        })
        .ok();

    thread::Builder::new()
        .name("win-hotkeys".to_string())
        .spawn(move || unsafe {
            let hinst = GetModuleHandleW(ptr::null());
            let class_name = to_wide_null("RustRecHotkeyWindowClass");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(hotkey_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            RegisterClassW(&wc);

            let title = to_wide_null("RustRecHotkeys");
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                hinst,
                ptr::null(),
            );
            if hwnd.is_null() {
                let _ = tx.send(0);
                tracing::warn!("Windows kısayol penceresi oluşturulamadı");
                return;
            }
            let _ = tx.send(hwnd as isize);

            // WH_KEYBOARD_LL + RegisterHotKey birlikte kullanılır (should_fire ile çift tetikleme önlenir):
            // WH_KEYBOARD_LL oyunların/ShadowPlay'in tuttuğu tuşları yakalar; RegisterHotKey ise UIPI altındaki
            // yönetici (elevated) oyunlarda yedek olarak çalışır.
            let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hinst, 0);
            if !hook.is_null() {
                HOOK_ACTIVE.store(true, Ordering::Release);
                tracing::info!(
                    save = %initial_cfg.hotkeys.save_clip,
                    toggle = %initial_cfg.hotkeys.toggle_replay,
                    mute_mic = %initial_cfg.hotkeys.toggle_mic_mute,
                    manual = %initial_cfg.hotkeys.toggle_manual_record,
                    "Windows WH_KEYBOARD_LL ve RegisterHotKey birlikte etkinleştiriliyor"
                );
            } else {
                HOOK_ACTIVE.store(false, Ordering::Release);
                tracing::warn!("WH_KEYBOARD_LL kurulamadı; yalnızca RegisterHotKey yedeği kullanılıyor");
            }
            register_fallback_hotkeys(hwnd, &initial_cfg);

            let mut msg: MSG = mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            HOOK_ACTIVE.store(false, Ordering::Release);
            if !hook.is_null() {
                UnhookWindowsHookEx(hook);
            }
        })
        .ok();
}
