use std::path::Path;
use std::process::Command;

/// Seçilen klip dosyasını Windows panosuna `CF_HDROP` olarak kopyalar
/// (Discord, Telegram, Slack vb. uygulamalarda doğrudan `Ctrl+V` ile yapıştırılabilir).
#[cfg(windows)]
pub fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    use std::ffi::c_void;
    use std::mem;
    use std::ptr;
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows_sys::Win32::UI::Shell::DROPFILES;

    const CF_HDROP: u32 = 15;

    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // Strip Windows verbatim prefix (`\\?\UNC\server\share` -> `\\server\share`, `\\?\C:\...` -> `C:\...`)
    // so Explorer/Discord accept the path.
    let raw_str = abs.to_string_lossy();
    let clean_owned = if let Some(rest) = raw_str.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        raw_str
            .strip_prefix(r"\\?\")
            .unwrap_or(&raw_str)
            .to_string()
    };
    let mut wide: Vec<u16> = clean_owned.encode_utf16().collect();
    // Double null terminator for DROPFILES list.
    wide.push(0);
    wide.push(0);

    let header_size = mem::size_of::<DROPFILES>();
    let total_bytes = header_size + wide.len() * 2;

    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, total_bytes);
        if hmem.is_null() {
            return Err("Pano belleği ayrılamadı".to_string());
        }
        let ptr_mem = GlobalLock(hmem).cast::<u8>();
        if ptr_mem.is_null() {
            GlobalFree(hmem);
            return Err("Pano belleği kilitlenemedi".to_string());
        }

        let df = DROPFILES {
            pFiles: header_size as u32,
            pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
            fNC: 0,
            fWide: 1,
        };
        ptr::copy_nonoverlapping(
            (&df as *const DROPFILES).cast::<u8>(),
            ptr_mem,
            header_size,
        );
        ptr::copy_nonoverlapping(
            wide.as_ptr().cast::<u8>(),
            ptr_mem.add(header_size),
            wide.len() * 2,
        );
        GlobalUnlock(hmem);

        if OpenClipboard(ptr::null_mut()) == 0 {
            GlobalFree(hmem);
            return Err("Windows panosu açılamadı".to_string());
        }
        EmptyClipboard();
        let res = SetClipboardData(CF_HDROP, hmem.cast::<c_void>());
        CloseClipboard();
        if res.is_null() {
            GlobalFree(hmem);
            return Err("Dosya panoya kopyalanamadı".to_string());
        }
    }

    Ok(())
}

#[cfg(not(windows))]
pub fn copy_file_to_clipboard(_path: &Path) -> Result<(), String> {
    Err("Dosya panoya kopyalama yalnızca Windows'ta desteklenir".to_string())
}

pub fn reveal_in_file_manager(path: &Path) {
    #[cfg(windows)]
    {
        let _ = Command::new("explorer.exe")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    }
    #[cfg(not(windows))]
    {
        if let Some(parent) = path.parent() {
            let _ = Command::new("xdg-open").arg(parent).spawn();
        }
    }
}

pub fn open_external_player(path: &Path) {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        rustrec_core::configure_background_command(&mut cmd);
        let _ = cmd.args(["/C", "start", ""]).arg(path).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("xdg-open").arg(path).spawn();
    }
}
