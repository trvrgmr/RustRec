use std::mem;
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use rustrec_core::AppConfig;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, PostMessageW,
    PostQuitMessage, RegisterClassW, TranslateMessage, HWND_MESSAGE, MSG, WM_DESTROY, WM_HOTKEY,
    WM_USER, WNDCLASSW,
};

use crate::hotkeys::parse_hotkey;
use crate::service::DaemonService;

const HOTKEY_ID_SAVE: i32 = 1;
const HOTKEY_ID_TOGGLE: i32 = 2;
const WM_RELOAD_HOTKEYS: u32 = WM_USER + 101;
const WM_QUIT_HOTKEYS: u32 = WM_USER + 102;

static HOTKEY_SERVICE: OnceLock<Mutex<Option<Arc<DaemonService>>>> = OnceLock::new();

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn register_all(hwnd: HWND, cfg: &AppConfig) {
    unsafe {
        UnregisterHotKey(hwnd, HOTKEY_ID_SAVE);
        UnregisterHotKey(hwnd, HOTKEY_ID_TOGGLE);
    }

    for (id, raw) in [
        (HOTKEY_ID_SAVE, cfg.hotkeys.save_clip.as_str()),
        (HOTKEY_ID_TOGGLE, cfg.hotkeys.toggle_replay.as_str()),
    ] {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(spec) = parse_hotkey(trimmed) else {
            tracing::warn!(hotkey = %trimmed, "Geçersiz Windows kısayolu atlandı");
            continue;
        };
        let Some((vk, mods)) = spec.win32_vk_and_mods() else {
            tracing::warn!(hotkey = %trimmed, "Windows sanal tuş karşılığı bulunamadı");
            continue;
        };
        let ok = unsafe { RegisterHotKey(hwnd, id, mods | MOD_NOREPEAT, vk) };
        if ok != 0 {
            tracing::info!(hotkey = %trimmed, id, "Windows global kısayolu kaydedildi");
        } else {
            tracing::warn!(hotkey = %trimmed, id, "Windows global kısayolu kaydedilemedi (başka uygulama kullanıyor olabilir)");
        }
    }
}

unsafe extern "system" fn hotkey_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            let service = HOTKEY_SERVICE
                .get()
                .and_then(|m| m.lock().ok().and_then(|g| g.clone()));
            if let Some(svc) = service {
                match wparam as i32 {
                    HOTKEY_ID_SAVE => {
                        thread::spawn(move || {
                            if let Err(err) = svc.save_clip(None) {
                                tracing::error!(error = %err, "Kısayolla klip kaydedilemedi");
                            }
                        });
                    }
                    HOTKEY_ID_TOGGLE => {
                        thread::spawn(move || {
                            if let Err(err) = svc.toggle_replay() {
                                tracing::error!(error = %err, "Kısayolla replay değiştirilemedi");
                            }
                        });
                    }
                    _ => {}
                }
            }
            0
        }
        WM_RELOAD_HOTKEYS => {
            let service = HOTKEY_SERVICE
                .get()
                .and_then(|m| m.lock().ok().and_then(|g| g.clone()));
            if let Some(svc) = service {
                let cfg = svc.config_snapshot();
                register_all(hwnd, &cfg);
            }
            0
        }
        WM_QUIT_HOTKEYS => {
            UnregisterHotKey(hwnd, HOTKEY_ID_SAVE);
            UnregisterHotKey(hwnd, HOTKEY_ID_TOGGLE);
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
            let mut last_hotkeys = watch_service.config_snapshot().hotkeys;

            loop {
                if *shutdown_rx.borrow() {
                    unsafe { PostMessageW(hwnd, WM_QUIT_HOTKEYS, 0, 0) };
                    break;
                }
                if config_rx.has_changed().unwrap_or(false) {
                    let updated = config_rx.borrow_and_update().clone();
                    if updated.hotkeys != last_hotkeys {
                        last_hotkeys = updated.hotkeys;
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
            let class_name = to_wide_null("RustRecHotkeyWindowClass");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(hotkey_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: ptr::null_mut(),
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
                ptr::null_mut(),
                ptr::null(),
            );
            if hwnd.is_null() {
                let _ = tx.send(0);
                tracing::warn!("Windows kısayol penceresi oluşturulamadı");
                return;
            }
            let _ = tx.send(hwnd as isize);

            let cfg = service.config_snapshot();
            register_all(hwnd, &cfg);

            let mut msg: MSG = mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .ok();
}
