use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, MAX_PATH};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
};

use crate::window::ActiveWindow;

/// Windows'ta ön plandaki (foreground) pencerenin başlığını, PID'sini ve `.exe` yolunu okur.
pub fn detect_windows_window() -> Option<ActiveWindow> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return None;
    }

    let title_len = unsafe { GetWindowTextLengthW(hwnd) };
    let title = if title_len > 0 {
        let mut buf = vec![0u16; (title_len as usize) + 1];
        let written = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if written > 0 {
            let s = String::from_utf16_lossy(&buf[..written as usize])
                .trim()
                .to_string();
            (!s.is_empty()).then_some(s)
        } else {
            None
        }
    } else {
        None
    };

    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    let pid_opt = (pid > 0).then_some(pid);

    let exe_path = pid_opt.and_then(query_process_exe_path);
    let class = exe_path
        .as_deref()
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    if class.is_none() && title.is_none() && pid_opt.is_none() {
        return None;
    }

    Some(ActiveWindow {
        class,
        title,
        pid: pid_opt,
    })
}

/// Verilen PID'ye ait tam çalıştırılabilir dosya yolunu döndürür.
pub fn query_process_exe_path(pid: u32) -> Option<PathBuf> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }

    let mut size: u32 = MAX_PATH.max(1024);
    let mut buf = vec![0u16; size as usize];
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) };
    unsafe {
        CloseHandle(handle);
    }

    if ok == 0 || size == 0 {
        return None;
    }
    let path_str = String::from_utf16_lossy(&buf[..size as usize]);
    let trimmed = path_str.trim();
    if trimmed.is_empty() {
        None
    } else {
        let _ = ptr::null::<u8>();
        Some(PathBuf::from(trimmed))
    }
}
