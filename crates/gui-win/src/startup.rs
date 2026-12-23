#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::fs;
    use std::path::PathBuf;
    use std::ptr;

    use windows_sys::core::{GUID, HRESULT, PCWSTR};
    use windows_sys::Win32::Foundation::{BOOL, ERROR_FILE_NOT_FOUND};
    use windows_sys::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
    };

    const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_VALUE_NAME: &str = "RustRec";
    const SHORTCUT_DESCRIPTION: &str = "RustRec — Yerel Oyun Klibi Yöneticisi";

    const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
    const IID_ISHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
    const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);

    // Doğrulanmış COM vtable indeksleri (xwin SDK: shobjidl_core.h, objidl.h):
    // IUnknown: 0=QueryInterface, 1=AddRef, 2=Release
    // IShellLinkW: 7=SetDescription, 9=SetWorkingDirectory, 17=SetIconLocation, 20=SetPath
    // IPersistFile: 6=Save
    type QueryInterfaceFn =
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
    type SetStrFn = unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT;
    type SetIconLocationFn = unsafe extern "system" fn(*mut c_void, PCWSTR, i32) -> HRESULT;
    type SaveFn = unsafe extern "system" fn(*mut c_void, PCWSTR, BOOL) -> HRESULT;

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn vtable_entry<F: Copy>(obj: *mut c_void, index: usize) -> F {
        let vtbl = *(obj as *const *const *const c_void);
        std::mem::transmute_copy::<*const c_void, F>(&*vtbl.add(index))
    }

    pub fn start_menu_shortcut_path() -> Option<PathBuf> {
        let appdata = std::env::var_os("APPDATA")?;
        Some(
            PathBuf::from(appdata)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs")
                .join("RustRec.lnk"),
        )
    }

    pub fn install_start_menu_shortcut() -> Result<PathBuf, String> {
        let exe_path =
            std::env::current_exe().map_err(|e| format!("Uygulama yolu alınamadı: {e}"))?;
        let work_dir = exe_path
            .parent()
            .ok_or_else(|| "Uygulama klasörü bulunamadı.".to_string())?;
        let lnk_path = start_menu_shortcut_path()
            .ok_or_else(|| "APPDATA klasörü bulunamadı.".to_string())?;

        if let Some(parent) = lnk_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Başlat menüsü klasörü oluşturulamadı: {e}"))?;
        }

        let wide_exe = to_wide(&exe_path.to_string_lossy());
        let wide_dir = to_wide(&work_dir.to_string_lossy());
        let wide_desc = to_wide(SHORTCUT_DESCRIPTION);
        let wide_lnk = to_wide(&lnk_path.to_string_lossy());

        unsafe {
            let com_hr = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
            let should_uninit = com_hr >= 0;

            let result = (|| -> Result<(), String> {
                let mut shell_link: *mut c_void = ptr::null_mut();
                let hr = CoCreateInstance(
                    &CLSID_SHELL_LINK,
                    ptr::null_mut(),
                    CLSCTX_INPROC_SERVER,
                    &IID_ISHELL_LINK_W,
                    &mut shell_link,
                );
                if hr < 0 || shell_link.is_null() {
                    return Err(format!("Başlat menüsü kısayol nesnesi oluşturulamadı (0x{hr:08x})."));
                }

                let release_link: ReleaseFn = vtable_entry(shell_link, 2);
                let set_desc: SetStrFn = vtable_entry(shell_link, 7);
                let set_dir: SetStrFn = vtable_entry(shell_link, 9);
                let set_icon: SetIconLocationFn = vtable_entry(shell_link, 17);
                let set_path: SetStrFn = vtable_entry(shell_link, 20);
                let qi: QueryInterfaceFn = vtable_entry(shell_link, 0);

                let set_res = (|| -> Result<(), String> {
                    if set_path(shell_link, wide_exe.as_ptr()) < 0 {
                        return Err("Kısayol hedef yolu ayarlanamadı.".to_string());
                    }
                    let _ = set_dir(shell_link, wide_dir.as_ptr());
                    let _ = set_icon(shell_link, wide_exe.as_ptr(), 0);
                    let _ = set_desc(shell_link, wide_desc.as_ptr());

                    let mut persist_file: *mut c_void = ptr::null_mut();
                    let qi_hr = qi(shell_link, &IID_IPERSIST_FILE, &mut persist_file);
                    if qi_hr < 0 || persist_file.is_null() {
                        return Err(format!("Kısayol kaydedicisi açılamadı (0x{qi_hr:08x})."));
                    }
                    let save_fn: SaveFn = vtable_entry(persist_file, 6);
                    let release_pf: ReleaseFn = vtable_entry(persist_file, 2);
                    let save_hr = save_fn(persist_file, wide_lnk.as_ptr(), 1);
                    release_pf(persist_file);
                    if save_hr < 0 {
                        return Err(format!("Başlat menüsü kısayolu kaydedilemedi (0x{save_hr:08x})."));
                    }
                    Ok(())
                })();

                release_link(shell_link);
                set_res
            })();

            if should_uninit {
                CoUninitialize();
            }
            result?;
        }

        Ok(lnk_path)
    }

    pub fn remove_start_menu_shortcut() -> Result<(), String> {
        let Some(lnk_path) = start_menu_shortcut_path() else {
            return Ok(());
        };
        if lnk_path.exists() {
            fs::remove_file(&lnk_path)
                .map_err(|e| format!("Başlat menüsü kısayolu silinemedi: {e}"))?;
        }
        Ok(())
    }

    pub fn sync_start_menu_shortcut(enabled: bool) {
        if enabled {
            if let Err(err) = install_start_menu_shortcut() {
                tracing::warn!(error = %err, "Başlat menüsü kısayolu oluşturulamadı");
            }
        }
    }

    pub fn is_windows_startup_enabled() -> bool {
        let subkey = to_wide(RUN_KEY_PATH);
        let value_name = to_wide(RUN_VALUE_NAME);
        unsafe {
            let mut hkey: HKEY = ptr::null_mut();
            if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_QUERY_VALUE, &mut hkey) != 0
            {
                return false;
            }
            let mut data_len: u32 = 0;
            let status = RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut data_len,
            );
            RegCloseKey(hkey);
            status == 0 && data_len > 0
        }
    }

    pub fn set_windows_startup_enabled(enabled: bool) -> Result<(), String> {
        let subkey = to_wide(RUN_KEY_PATH);
        let value_name = to_wide(RUN_VALUE_NAME);
        unsafe {
            let mut hkey: HKEY = ptr::null_mut();
            let open_status =
                RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut hkey);
            if open_status != 0 {
                return Err(format!(
                    "Windows başlangıç kayıt anahtarı açılamadı (kod: {open_status})."
                ));
            }

            let res = if enabled {
                match std::env::current_exe() {
                    Ok(exe_path) => {
                        let cmd = format!("\"{}\" --background", exe_path.to_string_lossy());
                        let wide_cmd = to_wide(&cmd);
                        let byte_len = (wide_cmd.len() * std::mem::size_of::<u16>()) as u32;
                        let status = RegSetValueExW(
                            hkey,
                            value_name.as_ptr(),
                            0,
                            REG_SZ,
                            wide_cmd.as_ptr().cast::<u8>(),
                            byte_len,
                        );
                        if status == 0 {
                            Ok(())
                        } else {
                            Err(format!(
                                "Windows başlangıç kaydı yazılamadı (kod: {status})."
                            ))
                        }
                    }
                    Err(e) => Err(format!("Uygulama yolu alınamadı: {e}")),
                }
            } else {
                let status = RegDeleteValueW(hkey, value_name.as_ptr());
                if status == 0 || status == ERROR_FILE_NOT_FOUND {
                    Ok(())
                } else {
                    Err(format!(
                        "Windows başlangıç kaydı kaldırılamadı (kod: {status})."
                    ))
                }
            };

            RegCloseKey(hkey);
            res
        }
    }

    pub fn sync_windows_startup_if_enabled() {
        if is_windows_startup_enabled() {
            if let Err(err) = set_windows_startup_enabled(true) {
                tracing::warn!(error = %err, "Windows başlangıç yolu güncellenemedi");
            }
        }
    }
}

#[cfg(not(windows))]
mod win {
    use std::path::PathBuf;

    pub fn install_start_menu_shortcut() -> Result<PathBuf, String> {
        Err("Başlat menüsü kısayolu yalnızca Windows sürümünde desteklenir.".to_string())
    }

    pub fn remove_start_menu_shortcut() -> Result<(), String> {
        Ok(())
    }

    pub fn sync_start_menu_shortcut(_enabled: bool) {}

    pub fn is_windows_startup_enabled() -> bool {
        false
    }

    pub fn set_windows_startup_enabled(_enabled: bool) -> Result<(), String> {
        Ok(())
    }

    pub fn sync_windows_startup_if_enabled() {}
}

pub use win::{
    install_start_menu_shortcut, is_windows_startup_enabled, remove_start_menu_shortcut,
    set_windows_startup_enabled, sync_start_menu_shortcut, sync_windows_startup_if_enabled,
};
