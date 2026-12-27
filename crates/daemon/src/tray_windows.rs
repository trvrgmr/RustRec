use std::mem;
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use rustrec_core::RecorderState;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, PostMessageW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, HICON,
    MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_DESTROY, WM_LBUTTONUP, WM_RBUTTONUP,
    WM_USER, WNDCLASSW,
};

use crate::service::DaemonService;

const WM_TRAY_ICON: u32 = WM_USER + 201;
const WM_TRAY_UPDATE: u32 = WM_USER + 202;
const WM_TRAY_QUIT: u32 = WM_USER + 203;

const MENU_SAVE_CLIP: usize = 1001;
const MENU_TOGGLE_REPLAY: usize = 1002;
const MENU_OPEN_GUI: usize = 1003;
const MENU_QUIT: usize = 1004;
const MENU_TOGGLE_MANUAL: usize = 1005;

static TRAY_SERVICE: OnceLock<Mutex<Option<Arc<DaemonService>>>> = OnceLock::new();
static TRAY_HWND: OnceLock<Mutex<isize>> = OnceLock::new();

pub struct WindowsTrayHandle {
    hwnd: isize,
}

impl WindowsTrayHandle {
    pub async fn shutdown(self) {
        if self.hwnd != 0 {
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_TRAY_QUIT, 0, 0);
            }
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide_trunc(dst: &mut [u16], text: &str) {
    let encoded: Vec<u16> = text.encode_utf16().collect();
    let max_chars = dst.len().saturating_sub(1);
    let mut len = encoded.len().min(max_chars);
    // UTF-16 vekil çiftini (high surrogate) ortadan bölme.
    if len > 0 && (0xD800..=0xDBFF).contains(&encoded[len - 1]) {
        len -= 1;
    }
    dst[..len].copy_from_slice(&encoded[..len]);
    dst[len] = 0;
}

unsafe fn create_dot_icon(r: u8, g: u8, b: u8) -> HICON {
    let size: i32 = 16;
    let mut and_mask = vec![0xFFu8; (size * size / 8) as usize];
    let mut xor_bits = vec![0u8; (size * size * 4) as usize];

    let cx = 7.5f32;
    let cy = 7.5f32;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * size + x) as usize;
            if dist <= 6.2 {
                // Opaque pixel in AND mask (bit = 0)
                and_mask[idx / 8] &= !(1 << (7 - (idx % 8)));
                let p = idx * 4;
                let (pr, pg, pb) = if dist >= 4.8 { (24, 28, 36) } else { (r, g, b) };
                xor_bits[p] = pb;
                xor_bits[p + 1] = pg;
                xor_bits[p + 2] = pr;
                xor_bits[p + 3] = 255;
            }
        }
    }

    CreateIcon(
        ptr::null_mut(),
        size,
        size,
        1,
        32,
        and_mask.as_ptr(),
        xor_bits.as_ptr(),
    )
}

unsafe fn update_tray_icon(hwnd: HWND, svc: &DaemonService, add: bool) {
    let (state, _, _) = svc.status();
    let (manual_recording, _) = svc.manual_status();
    let (r, g, b, tip) = if manual_recording {
        (224, 79, 79, "RustRec — Uzun kayıt aktif")
    } else {
        match state {
            RecorderState::Recording { .. } => (224, 79, 79, "RustRec — Kayıt aktif"),
            RecorderState::Starting => (245, 185, 66, "RustRec — Başlatılıyor"),
            RecorderState::Error { .. } => (217, 72, 72, "RustRec — Hata"),
            RecorderState::Stopped => (45, 212, 191, "RustRec — Hazır"),
        }
    };

    let hicon = create_dot_icon(r, g, b);
    let mut nid: NOTIFYICONDATAW = mem::zeroed();
    nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE;
    nid.uCallbackMessage = WM_TRAY_ICON;
    nid.hIcon = hicon;
    copy_wide_trunc(&mut nid.szTip, tip);

    Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &nid);
    if !hicon.is_null() {
        DestroyIcon(hicon);
    }
}

pub fn show_balloon_notification(title: &str, body: &str, suppress_sound: bool) {
    const NIIF_NOSOUND: u32 = 0x0000_0010;
    let hwnd_raw = TRAY_HWND
        .get()
        .and_then(|m| m.lock().ok().map(|g| *g))
        .unwrap_or(0);
    if hwnd_raw == 0 {
        return;
    }
    unsafe {
        let mut nid: NOTIFYICONDATAW = mem::zeroed();
        nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd_raw as HWND;
        nid.uID = 1;
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = if suppress_sound {
            NIIF_INFO | NIIF_NOSOUND
        } else {
            NIIF_INFO
        };
        copy_wide_trunc(&mut nid.szInfoTitle, title);
        copy_wide_trunc(&mut nid.szInfo, body);
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

unsafe fn show_context_menu(hwnd: HWND, svc: &DaemonService) {
    let hmenu = CreatePopupMenu();
    if hmenu.is_null() {
        return;
    }
    let (state, _, _) = svc.status();
    let (manual_recording, _) = svc.manual_status();
    let toggle_label = if matches!(state, RecorderState::Recording { .. } | RecorderState::Starting)
    {
        "Kaydı Durdur"
    } else {
        "Kaydı Başlat"
    };
    let manual_label = if manual_recording {
        "Uzun Kaydı Bitir"
    } else {
        "Uzun Kaydı Başlat"
    };

    for (id, label) in [
        (MENU_SAVE_CLIP, "Klip Kaydet"),
        (MENU_TOGGLE_REPLAY, toggle_label),
        (MENU_TOGGLE_MANUAL, manual_label),
        (MENU_OPEN_GUI, "Arayüzü Aç"),
        (MENU_QUIT, "Çıkış"),
    ] {
        let w = to_wide_null(label);
        AppendMenuW(hmenu, MF_STRING, id, w.as_ptr());
    }

    let mut pt: POINT = mem::zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        hmenu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN | 0x0100, // TPM_RETURNCMD
        pt.x,
        pt.y,
        0,
        hwnd,
        ptr::null(),
    );
    DestroyMenu(hmenu);

    let service = TRAY_SERVICE
        .get()
        .and_then(|m| m.lock().ok().and_then(|g| g.clone()));
    if let Some(svc) = service {
        match cmd as usize {
            MENU_SAVE_CLIP => {
                thread::spawn(move || {
                    if let Err(err) = svc.save_clip(None) {
                        tracing::error!(error = %err, "Tepsi menüsünden klip kaydedilemedi");
                        crate::notify::send_notification(
                            "RustRec",
                            &format!("Klip kaydedilemedi: {err}"),
                            None,
                        );
                    }
                });
            }
            MENU_TOGGLE_REPLAY => {
                thread::spawn(move || {
                    if let Err(err) = svc.toggle_replay() {
                        tracing::error!(error = %err, "Tepsi menüsünden kayıt durumu değiştirilemedi");
                        crate::notify::send_notification(
                            "RustRec",
                            &format!("Kayıt durumu değiştirilemedi: {err}"),
                            None,
                        );
                    }
                });
            }
            MENU_TOGGLE_MANUAL => {
                thread::spawn(move || {
                    if let Err(err) = svc.toggle_manual_record() {
                        tracing::error!(error = %err, "Tepsi menüsünden uzun kayıt durumu değiştirilemedi");
                        crate::notify::send_notification(
                            "RustRec",
                            &format!("Uzun kayıt durumu değiştirilemedi: {err}"),
                            None,
                        );
                    }
                });
            }
            MENU_OPEN_GUI => svc.open_gui(),
            MENU_QUIT => svc.request_shutdown(),
            _ => {}
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY_ICON => {
            let ev = lparam as u32;
            let service = TRAY_SERVICE
                .get()
                .and_then(|m| m.lock().ok().and_then(|g| g.clone()));
            if let Some(svc) = service {
                if ev == WM_RBUTTONUP {
                    show_context_menu(hwnd, &svc);
                } else if ev == WM_LBUTTONUP {
                    svc.open_gui();
                }
            }
            0
        }
        WM_TRAY_UPDATE => {
            let service = TRAY_SERVICE
                .get()
                .and_then(|m| m.lock().ok().and_then(|g| g.clone()));
            if let Some(svc) = service {
                update_tray_icon(hwnd, &svc, false);
            }
            0
        }
        WM_TRAY_QUIT => {
            let mut nid: NOTIFYICONDATAW = mem::zeroed();
            nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = 1;
            Shell_NotifyIconW(NIM_DELETE, &nid);
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            if let Some(cell) = TRAY_HWND.get() {
                if let Ok(mut g) = cell.lock() {
                    *g = 0;
                }
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub async fn spawn_tray(service: Arc<DaemonService>) -> Option<WindowsTrayHandle> {
    let slot = TRAY_SERVICE.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = slot.lock() {
        *g = Some(Arc::clone(&service));
    }

    let (tx, rx) = std::sync::mpsc::channel::<isize>();
    let svc_thread = Arc::clone(&service);
    thread::Builder::new()
        .name("win-tray".to_string())
        .spawn(move || unsafe {
            let class_name = to_wide_null("RustRecTrayWindowClass");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(tray_wnd_proc),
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

            let title = to_wide_null("RustRecTray");
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            );
            if hwnd.is_null() {
                let _ = tx.send(0);
                return;
            }
            let hwnd_cell = TRAY_HWND.get_or_init(|| Mutex::new(0));
            if let Ok(mut g) = hwnd_cell.lock() {
                *g = hwnd as isize;
            }
            let _ = tx.send(hwnd as isize);

            update_tray_icon(hwnd, &svc_thread, true);

            let mut msg: MSG = mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .ok()?;

    let hwnd_raw = rx.recv().ok()?;
    if hwnd_raw == 0 {
        return None;
    }

    service.set_tray_notifier(Box::new(move || unsafe {
        PostMessageW(hwnd_raw as HWND, WM_TRAY_UPDATE, 0, 0);
    }));

    tracing::info!("Windows sistem tepsisi başlatıldı");
    Some(WindowsTrayHandle { hwnd: hwnd_raw })
}
