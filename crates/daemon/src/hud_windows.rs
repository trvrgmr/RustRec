use std::cell::RefCell;
use std::mem;
use std::ptr;
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    FreeLibrary, GetLastError, BOOL, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW, GdiFlush,
    GetDC, GetDeviceCaps, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, ReleaseDC,
    SelectObject, SetBkColor, SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER,
    ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CALCRECT, DT_END_ELLIPSIS, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_NORMAL, FW_SEMIBOLD, HBITMAP, HDC,
    HGDIOBJ, HMONITOR, LOGPIXELSX, MONITORINFO, MONITOR_DEFAULTTOPRIMARY, OUT_DEFAULT_PRECIS,
    TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LoadLibraryW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClassNameW,
    GetForegroundWindow, GetMessageW, GetWindowRect, IsWindow, KillTimer, PostMessageW,
    PostQuitMessage, RegisterClassW, SetProcessDPIAware, SetTimer, SetWindowPos, ShowWindow,
    TranslateMessage, UpdateLayeredWindow, HTTRANSPARENT, HWND_TOPMOST, MA_NOACTIVATE,
    SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA, WM_DESTROY,
    WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_TIMER, WM_USER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

pub use crate::hud_layout::{HudKind, HudStyle};
use crate::hud_layout::{
    composite_text_mask_bgra, compute_origin, compute_window_alpha, is_desktop_shell_class,
    render_pill_card_bgra, subtitle_alpha_for_opacity, title_alpha_for_opacity, HudMetrics,
};

const WM_HUD_SHOW: u32 = WM_USER + 301;
const WM_HUD_QUIT: u32 = WM_USER + 302;
const TIMER_HUD_TICK: usize = 1;
const TICK_INTERVAL_MS: u32 = 16;

#[derive(Clone, Debug)]
struct ToastRequest {
    kind: HudKind,
    title: String,
    subtitle: Option<String>,
    style: HudStyle,
}

/// `UpdateLayeredWindow` çağrılarının fade-in / fade-out boyunca geçerli `hdcSrc` ve
/// premultiplied 32-bit DIB yüzeyine sahip olması gerekir; bu yapı GDI kaynaklarını
/// yalnızca `win-hud` iş parçacığında tutar ve `Drop` ile otomatik serbest bırakır.
struct HudSurface {
    hdc: HDC,
    hbm: HBITMAP,
    old_bm: HGDIOBJ,
    width: i32,
    height: i32,
}

impl Drop for HudSurface {
    fn drop(&mut self) {
        unsafe {
            if !self.hdc.is_null() {
                if !self.old_bm.is_null() {
                    SelectObject(self.hdc, self.old_bm);
                }
                DeleteDC(self.hdc);
            }
            if !self.hbm.is_null() {
                DeleteObject(self.hbm as _);
            }
        }
    }
}

struct HudState {
    surface: HudSurface,
    screen_x: i32,
    screen_y: i32,
    duration_ms: u32,
    shown_at: Instant,
    last_alpha: u8,
    update_error_logged: bool,
}

static HUD_HWND: OnceLock<Mutex<isize>> = OnceLock::new();
static PENDING_TOAST: OnceLock<Mutex<Option<ToastRequest>>> = OnceLock::new();

thread_local! {
    static HUD_STATE: RefCell<Option<HudState>> = const { RefCell::new(None) };
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn ensure_hud_hwnd() -> isize {
    let slot = HUD_HWND.get_or_init(|| Mutex::new(0));
    let Ok(mut guard) = slot.lock() else {
        return 0;
    };
    if *guard != 0 && unsafe { IsWindow(*guard as HWND) != 0 } {
        return *guard;
    }
    let new_hwnd = spawn_hud_thread();
    *guard = new_hwnd;
    new_hwnd
}

/// Klip kaydı, mikrofon susturma veya ayar önizlemesinde tıklamaları ve odağı tamamen
/// arka plandaki oyuna geçiren şeffaf köşe bildirimi gösterir. Kalıcı bir REC göstergesi oluşturmaz.
pub fn show_toast(kind: HudKind, title: &str, subtitle: Option<&str>, style: HudStyle) {
    let req = ToastRequest {
        kind,
        title: title.to_string(),
        subtitle: if style.show_details {
            subtitle
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        },
        style,
    };

    let hwnd_raw = ensure_hud_hwnd();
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

/// Daemon veya arayüz kapanırken şeffaf bildirim penceresini temizce kapatır.
pub fn shutdown() {
    if let Some(slot) = HUD_HWND.get() {
        let hwnd_raw = if let Ok(mut guard) = slot.lock() {
            mem::replace(&mut *guard, 0)
        } else {
            0
        };
        if hwnd_raw != 0 {
            unsafe {
                PostMessageW(hwnd_raw as HWND, WM_HUD_QUIT, 0, 0);
            }
        }
    }
}

unsafe fn enable_dpi_awareness() {
    // Windows 10 1703+ üzerinde Per-Monitor V2 DPI farkındalığını dene; yoksa SetProcessDPIAware'e düş.
    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
    let user32 = to_wide_null("user32.dll");
    let hmod = GetModuleHandleW(user32.as_ptr());
    if !hmod.is_null() {
        if let Some(proc) = GetProcAddress(hmod, c"SetProcessDpiAwarenessContext".as_ptr().cast()) {
            let func: unsafe extern "system" fn(isize) -> BOOL = mem::transmute(proc);
            if func(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) != 0 {
                return;
            }
        }
    }
    let _ = SetProcessDPIAware();
}

fn spawn_hud_thread() -> isize {
    let (hwnd_tx, hwnd_rx) = mpsc::channel::<isize>();

    let spawned = thread::Builder::new()
        .name("win-hud".to_string())
        .spawn(move || unsafe {
            enable_dpi_awareness();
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
                260,
                48,
                ptr::null_mut(),
                ptr::null_mut(),
                hinst,
                ptr::null(),
            );
            if hwnd.is_null() {
                let _ = hwnd_tx.send(0);
                tracing::warn!(
                    err = GetLastError(),
                    "Windows şeffaf bildirim penceresi oluşturulamadı"
                );
                return;
            }
            let _ = hwnd_tx.send(hwnd as isize);

            let mut msg: windows_sys::Win32::UI::WindowsAndMessaging::MSG = mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            HUD_STATE.with(|cell| {
                *cell.borrow_mut() = None;
            });
        });
    if spawned.is_err() {
        return 0;
    }

    hwnd_rx.recv().unwrap_or(0)
}

unsafe fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

unsafe fn monitor_dpi_scale(hmon: HMONITOR, screen_dc: HDC) -> f32 {
    if !hmon.is_null() {
        const MDT_EFFECTIVE_DPI: u32 = 0;
        let shcore = to_wide_null("shcore.dll");
        let hmod = LoadLibraryW(shcore.as_ptr());
        if !hmod.is_null() {
            let mut dpi_x: u32 = 0;
            let mut dpi_y: u32 = 0;
            let ok = GetProcAddress(hmod, c"GetDpiForMonitor".as_ptr().cast()).is_some_and(|proc| {
                let func: unsafe extern "system" fn(HMONITOR, u32, *mut u32, *mut u32) -> i32 =
                    mem::transmute(proc);
                func(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) == 0
            });
            FreeLibrary(hmod);
            if ok && dpi_x > 0 {
                return (dpi_x as f32 / 96.0).clamp(1.0, 2.5);
            }
        }
    }

    if screen_dc.is_null() {
        return 1.0;
    }
    let dpi = GetDeviceCaps(screen_dc, LOGPIXELSX as i32);
    if dpi <= 0 {
        1.0
    } else {
        (dpi as f32 / 96.0).clamp(1.0, 2.5)
    }
}

unsafe fn active_monitor_bounds_and_dpi(screen_dc: HDC) -> ((i32, i32, i32, i32), f32) {
    let fg = GetForegroundWindow();
    let hmon = if !fg.is_null() {
        MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY)
    } else {
        MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
    };

    let dpi_scale = monitor_dpi_scale(hmon, screen_dc);

    let mut mi: MONITORINFO = mem::zeroed();
    mi.cbSize = mem::size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(hmon, &mut mi) == 0 {
        return ((0, 0, 1920, 1080), dpi_scale);
    }

    // Tam ekran / kenarlıksız oyun ön plandaysa görev çubuğu boşluğu olmadan tüm monitör köşesini kullan.
    // Masaüstü kabuğu (Progman / WorkerW / Shell_TrayWnd) tam ekran oyun sayılmaz.
    let mut use_full_monitor = false;
    if !fg.is_null() {
        let cls = window_class_name(fg);
        if !is_desktop_shell_class(&cls) {
            let mut fg_rect: RECT = mem::zeroed();
            if GetWindowRect(fg, &mut fg_rect) != 0 {
                let m = mi.rcMonitor;
                use_full_monitor = fg_rect.left <= m.left + 2
                    && fg_rect.top <= m.top + 2
                    && fg_rect.right >= m.right - 2
                    && fg_rect.bottom >= m.bottom - 2;
            }
        }
    }

    let r = if use_full_monitor {
        mi.rcMonitor
    } else {
        mi.rcWork
    };
    ((r.left, r.top, r.right, r.bottom), dpi_scale)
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

unsafe fn create_ui_font(font_px: i32, weight: i32) -> windows_sys::Win32::Graphics::Gdi::HFONT {
    let face = to_wide_null("Segoe UI");
    CreateFontW(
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
        ANTIALIASED_QUALITY as u32,
        (DEFAULT_PITCH | FF_SWISS) as u32,
        face.as_ptr(),
    )
}

unsafe fn measure_text_width(hdc: HDC, text: &str, font_px: i32, weight: i32) -> i32 {
    if text.is_empty() {
        return 0;
    }
    let hfont = create_ui_font(font_px, weight);
    let old_font = if !hfont.is_null() {
        SelectObject(hdc, hfont as _)
    } else {
        ptr::null_mut()
    };

    let wide: Vec<u16> = text.encode_utf16().collect();
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    DrawTextW(
        hdc,
        wide.as_ptr(),
        wide.len() as i32,
        &mut rc,
        DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
    );

    if !old_font.is_null() {
        SelectObject(hdc, old_font);
    }
    if !hfont.is_null() {
        DeleteObject(hfont as _);
    }
    (rc.right - rc.left).max(0)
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
    if text.is_empty() {
        return Vec::new();
    }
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
    let hfont = create_ui_font(font_px, weight);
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

    // GDI komut kuyruğunu boşalt ki DIB belleğindeki pikseller kesin olarak yazılmış olsun.
    GdiFlush();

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
        mask[i] = ((u16::from(r) + u16::from(g) + u16::from(b)) / 3) as u8;
    }

    DeleteObject(hbm as _);
    mask
}

unsafe fn render_and_show_toast(hwnd: HWND, req: &ToastRequest) {
    let screen_dc = GetDC(ptr::null_mut());
    let (bounds, dpi_scale) = active_monitor_bounds_and_dpi(screen_dc);
    let hdc = CreateCompatibleDC(screen_dc);
    if hdc.is_null() {
        if !screen_dc.is_null() {
            ReleaseDC(ptr::null_mut(), screen_dc);
        }
        return;
    }

    let has_sub = req.subtitle.is_some();
    let probe = HudMetrics::compute(req.style.size, dpi_scale, has_sub, 0, 0);
    let title_w = measure_text_width(hdc, &req.title, probe.title_font_px, FW_SEMIBOLD as i32);
    let sub_w = req
        .subtitle
        .as_deref()
        .map(|s| measure_text_width(hdc, s, probe.sub_font_px, FW_NORMAL as i32))
        .unwrap_or(0);
    let metrics = HudMetrics::compute(req.style.size, dpi_scale, has_sub, title_w, sub_w);
    let width = metrics.width;
    let height = metrics.height;

    let (screen_x, screen_y) = compute_origin(bounds, req.style.position, width, height, metrics.margin);

    let (hbm, bits) = create_dib_32(hdc, width, height);
    if hbm.is_null() || bits.is_null() {
        if !hbm.is_null() {
            DeleteObject(hbm as _);
        }
        DeleteDC(hdc);
        if !screen_dc.is_null() {
            ReleaseDC(ptr::null_mut(), screen_dc);
        }
        return;
    }

    let total_bytes = (width as usize) * (height as usize) * 4;
    let pixels = std::slice::from_raw_parts_mut(bits, total_bytes);
    render_pill_card_bgra(pixels, &metrics, req.kind, req.style.opacity);

    let title_rect = RECT {
        left: metrics.text_left,
        top: metrics.title_top,
        right: metrics.text_right,
        bottom: metrics.title_bottom,
    };
    let title_mask = render_text_mask(
        hdc,
        width,
        height,
        &req.title,
        metrics.title_font_px,
        FW_SEMIBOLD as i32,
        title_rect,
    );
    composite_text_mask_bgra(
        pixels,
        &title_mask,
        245,
        245,
        247,
        title_alpha_for_opacity(req.style.opacity),
    );

    if let Some(sub) = req.subtitle.as_deref() {
        let sub_rect = RECT {
            left: metrics.text_left,
            top: metrics.sub_top,
            right: metrics.text_right,
            bottom: metrics.sub_bottom,
        };
        let sub_mask = render_text_mask(
            hdc,
            width,
            height,
            sub,
            metrics.sub_font_px,
            FW_NORMAL as i32,
            sub_rect,
        );
        composite_text_mask_bgra(
            pixels,
            &sub_mask,
            160,
            160,
            171,
            subtitle_alpha_for_opacity(req.style.opacity),
        );
    }

    let old_bm = SelectObject(hdc, hbm as _);
    GdiFlush();
    let surface = HudSurface {
        hdc,
        hbm,
        old_bm,
        width,
        height,
    };

    let duration_ms = req.style.duration_ms.clamp(1000, 10_000);
    // İlk kareyi sıfır yerine ilk animasyon adımıyla (~27%) çizerek anlık görünürlük sağla;
    // sonraki 16ms zamanlayıcı adımları aynı DIB yüzeyiyle 255'e kadar pürüzsüzce açılır.
    let initial_alpha =
        compute_window_alpha(u64::from(TICK_INTERVAL_MS), duration_ms).unwrap_or(255);
    let pt_dst = POINT {
        x: screen_x,
        y: screen_y,
    };
    let size = SIZE {
        cx: surface.width,
        cy: surface.height,
    };
    let pt_src = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: initial_alpha,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let ok = UpdateLayeredWindow(
        hwnd,
        screen_dc,
        &pt_dst,
        &size,
        surface.hdc,
        &pt_src,
        0,
        &blend,
        ULW_ALPHA,
    );
    if ok == 0 {
        tracing::warn!(
            err = GetLastError(),
            width = surface.width,
            height = surface.height,
            screen_x,
            screen_y,
            "UpdateLayeredWindow şeffaf bildirimi çizemedi"
        );
    }

    if !screen_dc.is_null() {
        ReleaseDC(ptr::null_mut(), screen_dc);
    }

    // Odağı asla çalmadan en üst katmana (HWND_TOPMOST) yerleştir ve göster.
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        screen_x,
        screen_y,
        surface.width,
        surface.height,
        SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOOWNERZORDER,
    );

    let shown_at = Instant::now()
        .checked_sub(Duration::from_millis(u64::from(TICK_INTERVAL_MS)))
        .unwrap_or_else(Instant::now);
    HUD_STATE.with(|cell| {
        *cell.borrow_mut() = Some(HudState {
            surface,
            screen_x,
            screen_y,
            duration_ms,
            shown_at,
            last_alpha: initial_alpha,
            update_error_logged: false,
        });
    });

    SetTimer(hwnd, TIMER_HUD_TICK, TICK_INTERVAL_MS, None);
}

unsafe fn tick_hud(hwnd: HWND) {
    HUD_STATE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let Some(state) = slot.as_mut() else {
            KillTimer(hwnd, TIMER_HUD_TICK);
            return;
        };

        let elapsed_ms = state.shown_at.elapsed().as_millis() as u64;
        let Some(next_alpha) = compute_window_alpha(elapsed_ms, state.duration_ms) else {
            *slot = None;
            KillTimer(hwnd, TIMER_HUD_TICK);
            ShowWindow(hwnd, SW_HIDE);
            return;
        };

        if next_alpha != state.last_alpha {
            state.last_alpha = next_alpha;
            let pt_dst = POINT {
                x: state.screen_x,
                y: state.screen_y,
            };
            let size = SIZE {
                cx: state.surface.width,
                cy: state.surface.height,
            };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: next_alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let ok = UpdateLayeredWindow(
                hwnd,
                ptr::null_mut(),
                &pt_dst,
                &size,
                state.surface.hdc,
                &pt_src,
                0,
                &blend,
                ULW_ALPHA,
            );
            if ok == 0 && !state.update_error_logged {
                state.update_error_logged = true;
                tracing::warn!(
                    err = GetLastError(),
                    next_alpha,
                    "UpdateLayeredWindow bildirim opaklığını güncelleyemedi"
                );
            }
        }
    });
}

unsafe extern "system" fn hud_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        // Fare olaylarını ve tıklamaları %100 arka plandaki oyuna geçir.
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        WM_HUD_SHOW => {
            let pending = PENDING_TOAST
                .get_or_init(|| Mutex::new(None))
                .lock()
                .ok()
                .and_then(|mut g| g.take());
            if let Some(req) = pending {
                render_and_show_toast(hwnd, &req);
            }
            0
        }
        WM_HUD_QUIT => {
            KillTimer(hwnd, TIMER_HUD_TICK);
            HUD_STATE.with(|cell| {
                *cell.borrow_mut() = None;
            });
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_HUD_TICK);
            HUD_STATE.with(|cell| {
                *cell.borrow_mut() = None;
            });
            if let Some(slot) = HUD_HWND.get() {
                if let Ok(mut guard) = slot.lock() {
                    if *guard == hwnd as isize {
                        *guard = 0;
                    }
                }
            }
            PostQuitMessage(0);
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
