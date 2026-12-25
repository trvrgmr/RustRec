use std::mem;
use std::ptr;
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rustrec_core::HudPosition;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
    GetMonitorInfoW, MonitorFromPoint, SelectObject, SetBkColor, SetBkMode, SetTextColor,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_NORMAL,
    FW_SEMIBOLD, HBITMAP, HDC, MONITORINFO, MONITOR_DEFAULTTOPRIMARY, OUT_DEFAULT_PRECIS,
    TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer,
    PostMessageW, RegisterClassW, SetTimer, ShowWindow, TranslateMessage, UpdateLayeredWindow,
    SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_TIMER, WM_USER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const WM_HUD_SHOW: u32 = WM_USER + 301;
const TIMER_HUD_TICK: usize = 1;
const TICK_INTERVAL_MS: u32 = 30;
const HUD_HOLD_DURATION: Duration = Duration::from_millis(1950);
const HUD_FADE_DURATION: Duration = Duration::from_millis(250);
const HUD_MARGIN_PX: i32 = 24;
const PILL_MIN_W: i32 = 220;
const PILL_MAX_W: i32 = 380;
const PILL_H_SINGLE: i32 = 44;
const PILL_H_DOUBLE: i32 = 58;
const PILL_RADIUS: f32 = 12.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudKind {
    ClipSaved,
    MicMuted,
    MicUnmuted,
}

#[derive(Clone, Debug)]
struct ToastRequest {
    kind: HudKind,
    title: String,
    subtitle: Option<String>,
    position: HudPosition,
}

struct HudState {
    width: i32,
    height: i32,
    screen_x: i32,
    screen_y: i32,
    shown_at: Instant,
    visible: bool,
}

static HUD_HWND: OnceLock<isize> = OnceLock::new();
static PENDING_TOAST: OnceLock<Mutex<Option<ToastRequest>>> = OnceLock::new();
static HUD_STATE: OnceLock<Mutex<Option<HudState>>> = OnceLock::new();

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn accent_rgb(kind: HudKind) -> (u8, u8, u8) {
    match kind {
        HudKind::ClipSaved => (45, 212, 191), // #2dd4bf
        HudKind::MicMuted => (224, 79, 79),   // #e04f4f
        HudKind::MicUnmuted => (53, 132, 228), // #3584e4
    }
}

/// Klip kaydı veya mikrofon susturma değişiminde yaklaşık 2.2 saniyelik, tıklamaları
/// arka plana geçiren geçici oyun içi uyarı gösterir. Kalıcı bir REC göstergesi oluşturmaz.
pub fn show_toast(kind: HudKind, title: &str, subtitle: Option<&str>, position: HudPosition) {
    let req = ToastRequest {
        kind,
        title: title.to_string(),
        subtitle: subtitle
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        position,
    };

    let hwnd_raw = *HUD_HWND.get_or_init(spawn_hud_thread);
    if hwnd_raw == 0 {
        return;
    }
    let pending = PENDING_TOAST.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = pending.lock() {
        *guard = Some(req);
    }
    unsafe {
        PostMessageW(hwnd_raw as HWND, WM_HUD_SHOW, 0, 0);
    }
}

fn spawn_hud_thread() -> isize {
    let (hwnd_tx, hwnd_rx) = mpsc::channel::<isize>();

    let spawned = thread::Builder::new()
        .name("win-hud".to_string())
        .spawn(move || unsafe {
            let hinst = GetModuleHandleW(ptr::null());
            let class_name = to_wide_null("RustRecToastHudClass");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(hud_wnd_proc),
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

            let title = to_wide_null("RustRecHud");
            let ex_style = WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE;
            let hwnd = CreateWindowExW(
                ex_style,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                PILL_MIN_W,
                PILL_H_SINGLE,
                ptr::null_mut(),
                ptr::null_mut(),
                hinst,
                ptr::null(),
            );
            if hwnd.is_null() {
                let _ = hwnd_tx.send(0);
                tracing::warn!("Windows geçici HUD penceresi oluşturulamadı");
                return;
            }
            let _ = hwnd_tx.send(hwnd as isize);

            let mut msg: windows_sys::Win32::UI::WindowsAndMessaging::MSG = mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = DestroyWindow(hwnd);
        });
    if spawned.is_err() {
        return 0;
    }

    hwnd_rx.recv().unwrap_or(0)
}

fn compute_toast_origin(position: HudPosition, width: i32, height: i32) -> (i32, i32) {
    let mut work = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi: MONITORINFO = mem::zeroed();
        mi.cbSize = mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) != 0 {
            work = mi.rcWork;
        }
    }

    let x = match position {
        HudPosition::TopLeft | HudPosition::BottomLeft => work.left + HUD_MARGIN_PX,
        HudPosition::TopRight | HudPosition::BottomRight => work.right - width - HUD_MARGIN_PX,
    };
    let y = match position {
        HudPosition::TopLeft | HudPosition::TopRight => work.top + HUD_MARGIN_PX,
        HudPosition::BottomLeft | HudPosition::BottomRight => work.bottom - height - HUD_MARGIN_PX,
    };
    (x, y)
}

fn rounded_rect_sdf(px: f32, py: f32, w: f32, h: f32, r: f32) -> f32 {
    let hx = w * 0.5 - r;
    let hy = h * 0.5 - r;
    let dx = (px - w * 0.5).abs() - hx;
    let dy = (py - h * 0.5).abs() - hy;
    let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
    let inside = dx.max(dy).min(0.0);
    outside + inside - r
}

fn blend_premultiplied(dst: &mut [u8], r: u8, g: u8, b: u8, a: f32) {
    if a <= 0.0 {
        return;
    }
    let alpha = a.clamp(0.0, 1.0);
    let inv = 1.0 - alpha;
    let out_b = (b as f32 * alpha) + (dst[0] as f32 * inv);
    let out_g = (g as f32 * alpha) + (dst[1] as f32 * inv);
    let out_r = (r as f32 * alpha) + (dst[2] as f32 * inv);
    let out_a = (255.0 * alpha) + (dst[3] as f32 * inv);
    dst[0] = out_b.round().clamp(0.0, 255.0) as u8;
    dst[1] = out_g.round().clamp(0.0, 255.0) as u8;
    dst[2] = out_r.round().clamp(0.0, 255.0) as u8;
    dst[3] = out_a.round().clamp(0.0, 255.0) as u8;
}

unsafe fn create_dib_32(hdc: HDC, width: i32, height: i32) -> (HBITMAP, *mut u8) {
    let mut bmi: BITMAPINFO = mem::zeroed();
    bmi.bmiHeader.biSize = mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = width;
    bmi.bmiHeader.biHeight = -height; // top-down
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    let mut bits: *mut std::ffi::c_void = ptr::null_mut();
    let hbm = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
    (hbm, bits as *mut u8)
}

unsafe fn render_text_mask(
    hdc: HDC,
    width: i32,
    height: i32,
    text: &str,
    font_px: i32,
    weight: i32,
    rect: RECT,
) -> Vec<u8> {
    let (hbm, bits) = create_dib_32(hdc, width, height);
    if hbm.is_null() || bits.is_null() {
        if !hbm.is_null() {
            DeleteObject(hbm as _);
        }
        return Vec::new();
    }

    let pixel_bytes = (width as usize) * (height as usize) * 4;
    ptr::write_bytes(bits, 0, pixel_bytes);

    let old_bm = SelectObject(hdc, hbm as _);
    let face = to_wide_null("Segoe UI");
    let hfont = CreateFontW(
        -font_px,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        (DEFAULT_PITCH | FF_SWISS) as u32,
        face.as_ptr(),
    );
    let old_font = if !hfont.is_null() {
        SelectObject(hdc, hfont as _)
    } else {
        ptr::null_mut()
    };

    SetBkMode(hdc, TRANSPARENT as i32);
    SetBkColor(hdc, 0x0000_0000);
    SetTextColor(hdc, 0x00FF_FFFF);

    let wide: Vec<u16> = text.encode_utf16().collect();
    let mut rc = rect;
    DrawTextW(
        hdc,
        wide.as_ptr(),
        wide.len() as i32,
        &mut rc,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
    );

    if !old_font.is_null() {
        SelectObject(hdc, old_font);
    }
    if !hfont.is_null() {
        DeleteObject(hfont as _);
    }
    SelectObject(hdc, old_bm);

    let src = std::slice::from_raw_parts(bits, pixel_bytes);
    let mut mask = vec![0u8; (width as usize) * (height as usize)];
    for i in 0..mask.len() {
        let b = src[i * 4];
        let g = src[i * 4 + 1];
        let r = src[i * 4 + 2];
        mask[i] = r.max(g).max(b);
    }

    DeleteObject(hbm as _);
    mask
}

fn measure_pill_width(title: &str, subtitle: Option<&str>) -> i32 {
    let title_chars = title.chars().count() as i32;
    let sub_chars = subtitle.map(|s| s.chars().count() as i32).unwrap_or(0);
    let max_chars = title_chars.max((sub_chars * 8) / 10);
    (52 + max_chars * 8 + 18).clamp(PILL_MIN_W, PILL_MAX_W)
}

unsafe fn render_and_show_toast(hwnd: HWND, req: &ToastRequest) {
    let has_sub = req.subtitle.is_some();
    let width = measure_pill_width(&req.title, req.subtitle.as_deref());
    let height = if has_sub { PILL_H_DOUBLE } else { PILL_H_SINGLE };
    let (screen_x, screen_y) = compute_toast_origin(req.position, width, height);

    let hdc = CreateCompatibleDC(ptr::null_mut());
    if hdc.is_null() {
        return;
    }

    let (hbm, bits) = create_dib_32(hdc, width, height);
    if hbm.is_null() || bits.is_null() {
        if !hbm.is_null() {
            DeleteObject(hbm as _);
        }
        DeleteDC(hdc);
        return;
    }

    let total_bytes = (width as usize) * (height as usize) * 4;
    let pixels = std::slice::from_raw_parts_mut(bits, total_bytes);
    pixels.fill(0);

    let (ar, ag, ab) = accent_rgb(req.kind);
    let wf = width as f32;
    let hf = height as f32;
    let dot_cx = 22.0f32;
    let dot_cy = hf * 0.5;
    let dot_r = 5.0f32;

    for y in 0..height {
        for x in 0..width {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let idx = ((y * width + x) * 4) as usize;
            let dst = &mut pixels[idx..idx + 4];

            let sdf = rounded_rect_sdf(px, py, wf, hf, PILL_RADIUS);
            if sdf < 0.75 {
                let cov = (0.75 - sdf).clamp(0.0, 1.0);
                // Koyu nötr arka plan (#181b21, ~%93 opaklık)
                blend_premultiplied(dst, 24, 27, 33, cov * 0.93);

                // İnce çerçeve kenarlığı
                if sdf > -1.35 {
                    let ring = (1.0 - (sdf + 0.35).abs()).clamp(0.0, 1.0);
                    blend_premultiplied(dst, 255, 255, 255, ring * 0.14);
                }

                // Sol aksan nokta halkası + çekirdek
                let d_dot = ((px - dot_cx).powi(2) + (py - dot_cy).powi(2)).sqrt();
                if d_dot < dot_r + 4.0 {
                    let halo = ((dot_r + 4.0 - d_dot) / 4.0).clamp(0.0, 1.0);
                    blend_premultiplied(dst, ar, ag, ab, halo * 0.22);
                }
                if d_dot < dot_r + 0.8 {
                    let dot_cov = (dot_r + 0.8 - d_dot).clamp(0.0, 1.0);
                    blend_premultiplied(dst, ar, ag, ab, dot_cov);
                }
            }
        }
    }

    let text_left = 38;
    let text_right = width - 16;
    let title_rect = if has_sub {
        RECT {
            left: text_left,
            top: 8,
            right: text_right,
            bottom: 30,
        }
    } else {
        RECT {
            left: text_left,
            top: 0,
            right: text_right,
            bottom: height,
        }
    };

    let title_mask = render_text_mask(
        hdc,
        width,
        height,
        &req.title,
        14,
        FW_SEMIBOLD as i32,
        title_rect,
    );
    for (i, &m) in title_mask.iter().enumerate() {
        if m > 0 {
            let idx = i * 4;
            blend_premultiplied(&mut pixels[idx..idx + 4], 244, 246, 250, m as f32 / 255.0);
        }
    }

    if let Some(sub) = req.subtitle.as_deref() {
        let sub_rect = RECT {
            left: text_left,
            top: 29,
            right: text_right,
            bottom: 50,
        };
        let sub_mask = render_text_mask(
            hdc,
            width,
            height,
            sub,
            11,
            FW_NORMAL as i32,
            sub_rect,
        );
        for (i, &m) in sub_mask.iter().enumerate() {
            if m > 0 {
                let idx = i * 4;
                blend_premultiplied(&mut pixels[idx..idx + 4], 168, 176, 190, m as f32 / 255.0);
            }
        }
    }

    let old_bm = SelectObject(hdc, hbm as _);
    let mut pt_dst = POINT {
        x: screen_x,
        y: screen_y,
    };
    let size = SIZE {
        cx: width,
        cy: height,
    };
    let pt_src = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    UpdateLayeredWindow(
        hwnd,
        ptr::null_mut(),
        &mut pt_dst,
        &size,
        hdc,
        &pt_src,
        0,
        &blend,
        ULW_ALPHA,
    );
    SelectObject(hdc, old_bm);
    DeleteObject(hbm as _);
    DeleteDC(hdc);

    ShowWindow(hwnd, SW_SHOWNOACTIVATE);

    let state_slot = HUD_STATE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = state_slot.lock() {
        *guard = Some(HudState {
            width,
            height,
            screen_x,
            screen_y,
            shown_at: Instant::now(),
            visible: true,
        });
    }

    SetTimer(hwnd, TIMER_HUD_TICK, TICK_INTERVAL_MS, None);
}

unsafe fn tick_hud(hwnd: HWND) {
    let state_slot = HUD_STATE.get_or_init(|| Mutex::new(None));
    let Ok(mut guard) = state_slot.lock() else {
        return;
    };
    let Some(state) = guard.as_mut() else {
        KillTimer(hwnd, TIMER_HUD_TICK);
        return;
    };
    if !state.visible {
        KillTimer(hwnd, TIMER_HUD_TICK);
        return;
    }

    let elapsed = state.shown_at.elapsed();
    let total = HUD_HOLD_DURATION + HUD_FADE_DURATION;
    if elapsed >= total {
        state.visible = false;
        drop(guard);
        KillTimer(hwnd, TIMER_HUD_TICK);
        ShowWindow(hwnd, SW_HIDE);
        return;
    }

    if elapsed > HUD_HOLD_DURATION {
        let fade_elapsed = (elapsed - HUD_HOLD_DURATION).as_secs_f32();
        let alpha_frac = (1.0 - fade_elapsed / HUD_FADE_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        let alpha_byte = (alpha_frac * 255.0).round() as u8;
        let mut pt_dst = POINT {
            x: state.screen_x,
            y: state.screen_y,
        };
        let size = SIZE {
            cx: state.width,
            cy: state.height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha_byte,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        drop(guard);
        UpdateLayeredWindow(
            hwnd,
            ptr::null_mut(),
            &mut pt_dst,
            &size,
            ptr::null_mut(),
            ptr::null(),
            0,
            &blend,
            ULW_ALPHA,
        );
    }
}

unsafe extern "system" fn hud_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HUD_SHOW => {
            let pending = PENDING_TOAST
                .get_or_init(|| std::sync::Mutex::new(None))
                .lock()
                .ok()
                .and_then(|mut g| g.take());
            if let Some(req) = pending {
                render_and_show_toast(hwnd, &req);
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_HUD_TICK {
                tick_hud(hwnd);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
