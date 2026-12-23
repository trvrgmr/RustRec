use std::path::Path;

use rustrec_core::updater::UpdateManifest;

#[derive(Debug, Clone)]
pub enum UpdateInstallStage {
    Downloading(u64, u64),
    Verifying,
    Extracting,
    StoppingDaemon,
    Replacing,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateUiState {
    pub checking: bool,
    pub downloading: bool,
    pub progress: Option<(u64, u64)>,
    pub stage_text: String,
    pub available: Option<UpdateManifest>,
    pub up_to_date: bool,
    pub error: Option<String>,
}

pub fn cleanup_stale_files_near_exe() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            rustrec_core::updater::cleanup_old_update_files(dir);
        }
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::Path;
    use std::ptr;
    use std::thread;
    use std::time::{Duration, Instant};

    use rustrec_core::updater::{
        extract_update_binaries_from_zip, parse_https_url, swap_binaries_with_rollback,
        verify_file_sha256, UpdateManifest, UPDATE_MANIFEST_URL,
    };
    use rustrec_core::IpcRequest;
    use rustrec_daemon::client;
    use windows_sys::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
        WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
        WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
        WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
        WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP, WINHTTP_QUERY_CONTENT_LENGTH,
        WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    use super::UpdateInstallStage;

    const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
    const MAX_DOWNLOAD_BYTES: u64 = 100 * 1024 * 1024;
    const USER_AGENT: &str = concat!("RustRec/", env!("CARGO_PKG_VERSION"));

    struct WinHttpHandle(*mut c_void);

    impl WinHttpHandle {
        fn new(raw: *mut c_void) -> Option<Self> {
            if raw.is_null() {
                None
            } else {
                Some(Self(raw))
            }
        }
        fn as_raw(&self) -> *mut c_void {
            self.0
        }
    }

    impl Drop for WinHttpHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn open_https_get(url: &str) -> Result<(WinHttpHandle, WinHttpHandle, WinHttpHandle, u64), String> {
        let parsed = parse_https_url(url)?;
        let ua = to_wide(USER_AGENT);
        let host = to_wide(&parsed.host);
        let verb = to_wide("GET");
        let path = to_wide(&parsed.path_and_query);

        unsafe {
            let mut raw_session = WinHttpOpen(
                ua.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                ptr::null(),
                ptr::null(),
                0,
            );
            if raw_session.is_null() {
                raw_session = WinHttpOpen(
                    ua.as_ptr(),
                    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                    ptr::null(),
                    ptr::null(),
                    0,
                );
            }
            let session = WinHttpHandle::new(raw_session)
                .ok_or_else(|| "Windows ağ oturumu (WinHTTP) başlatılamadı.".to_string())?;

            let _ = WinHttpSetTimeouts(session.as_raw(), 10_000, 15_000, 15_000, 60_000);
            let redirect_policy = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
            let _ = WinHttpSetOption(
                session.as_raw(),
                WINHTTP_OPTION_REDIRECT_POLICY,
                (&redirect_policy as *const u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );

            let connect = WinHttpHandle::new(WinHttpConnect(
                session.as_raw(),
                host.as_ptr(),
                parsed.port,
                0,
            ))
            .ok_or_else(|| format!("Güncelleme sunucusuna bağlanılamadı ({}).", parsed.host))?;

            let request = WinHttpHandle::new(WinHttpOpenRequest(
                connect.as_raw(),
                verb.as_ptr(),
                path.as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                WINHTTP_FLAG_SECURE,
            ))
            .ok_or_else(|| "HTTPS isteği oluşturulamadı.".to_string())?;

            let _ = WinHttpSetOption(
                request.as_raw(),
                WINHTTP_OPTION_REDIRECT_POLICY,
                (&redirect_policy as *const u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );

            let sent = WinHttpSendRequest(
                request.as_raw(),
                ptr::null(),
                0,
                ptr::null(),
                0,
                0,
                0,
            );
            if sent == 0 {
                return Err("Güncelleme sunucusuna ulaşılamadı. İnternet bağlantınızı kontrol edin.".to_string());
            }

            if WinHttpReceiveResponse(request.as_raw(), ptr::null_mut()) == 0 {
                return Err("Güncelleme sunucusundan yanıt alınamadı.".to_string());
            }

            let mut status_code: u32 = 0;
            let mut status_size: u32 = std::mem::size_of::<u32>() as u32;
            let mut index: u32 = 0;
            if WinHttpQueryHeaders(
                request.as_raw(),
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                ptr::null(),
                (&mut status_code as *mut u32).cast::<c_void>(),
                &mut status_size,
                &mut index,
            ) == 0
            {
                return Err("Sunucu durum kodu okunamadı.".to_string());
            }

            if status_code == 404 {
                return Err(
                    "Sunucuda henüz güncelleme paketi (update-manifest.json) bulunamadı.".to_string(),
                );
            }
            if !(200..300).contains(&status_code) {
                return Err(format!("Güncelleme sunucusu hata döndürdü (HTTP {status_code})."));
            }

            let mut content_len: u32 = 0;
            let mut len_size: u32 = std::mem::size_of::<u32>() as u32;
            let mut len_index: u32 = 0;
            let total_bytes = if WinHttpQueryHeaders(
                request.as_raw(),
                WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
                ptr::null(),
                (&mut content_len as *mut u32).cast::<c_void>(),
                &mut len_size,
                &mut len_index,
            ) != 0
            {
                u64::from(content_len)
            } else {
                0
            };

            Ok((session, connect, request, total_bytes))
        }
    }

    pub fn fetch_manifest() -> Result<UpdateManifest, String> {
        let (_session, _connect, request, _total) = open_https_get(UPDATE_MANIFEST_URL)?;
        let mut body = Vec::new();
        let mut buf = vec![0u8; 16_384];

        unsafe {
            loop {
                let mut available: u32 = 0;
                if WinHttpQueryDataAvailable(request.as_raw(), &mut available) == 0 {
                    return Err("Güncelleme bilgisi okunurken bağlantı kesildi.".to_string());
                }
                if available == 0 {
                    break;
                }
                let to_read = (available as usize).min(buf.len());
                let mut read: u32 = 0;
                if WinHttpReadData(
                    request.as_raw(),
                    buf.as_mut_ptr().cast::<c_void>(),
                    to_read as u32,
                    &mut read,
                ) == 0
                {
                    return Err("Güncelleme bilgisi indirilemedi.".to_string());
                }
                if read == 0 {
                    break;
                }
                if body.len() as u64 + u64::from(read) > MAX_MANIFEST_BYTES {
                    return Err("Güncelleme bilgisi beklenenden büyük.".to_string());
                }
                body.extend_from_slice(&buf[..read as usize]);
            }
        }

        serde_json::from_slice::<UpdateManifest>(&body)
            .map_err(|e| format!("Güncelleme bilgisi çözümlenemedi: {e}"))
    }

    fn download_file_https(
        url: &str,
        dest_path: &Path,
        expected_size: u64,
        on_progress: &impl Fn(u64, u64),
    ) -> Result<(), String> {
        let (_session, _connect, request, header_total) = open_https_get(url)?;
        let total = if header_total > 0 {
            header_total
        } else {
            expected_size
        };

        let mut file =
            File::create(dest_path).map_err(|e| format!("Geçici indirme dosyası açılamadı: {e}"))?;
        let mut downloaded: u64 = 0;
        let mut buf = vec![0u8; 65_536];

        let res = unsafe {
            loop {
                let mut available: u32 = 0;
                if WinHttpQueryDataAvailable(request.as_raw(), &mut available) == 0 {
                    break Err("İndirme sırasında bağlantı kesildi.".to_string());
                }
                if available == 0 {
                    break Ok(());
                }
                let to_read = (available as usize).min(buf.len());
                let mut read: u32 = 0;
                if WinHttpReadData(
                    request.as_raw(),
                    buf.as_mut_ptr().cast::<c_void>(),
                    to_read as u32,
                    &mut read,
                ) == 0
                {
                    break Err("Güncelleme paketi okunamadı.".to_string());
                }
                if read == 0 {
                    break Ok(());
                }
                downloaded = downloaded.saturating_add(u64::from(read));
                if downloaded > MAX_DOWNLOAD_BYTES {
                    break Err("Güncelleme paketi güvenlik sınırını (100 MB) aştı.".to_string());
                }
                if let Err(e) = file.write_all(&buf[..read as usize]) {
                    break Err(format!("İndirilen veri diske yazılamadı: {e}"));
                }
                on_progress(downloaded, total);
            }
        };

        if let Err(e) = res {
            drop(file);
            let _ = fs::remove_file(dest_path);
            return Err(e);
        }
        file.sync_all()
            .map_err(|e| format!("İndirilen dosya diske kaydedilemedi: {e}"))?;
        Ok(())
    }

    pub fn open_url_in_browser(url: &str) {
        let wide_open = to_wide("open");
        let wide_url = to_wide(url);
        unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                wide_open.as_ptr(),
                wide_url.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }

    fn check_install_dir_writable(dir: &Path) -> bool {
        let probe = dir.join(".rustrec-write-test.tmp");
        let ok = File::create(&probe).is_ok();
        let _ = fs::remove_file(&probe);
        ok
    }

    pub fn install_update_and_relaunch(
        manifest: &UpdateManifest,
        socket_path: &Path,
        on_progress: impl Fn(UpdateInstallStage),
    ) -> Result<(), String> {
        let asset = manifest
            .windows_x64
            .as_ref()
            .ok_or_else(|| "Bu sürüm için Windows güncelleme paketi tanımlanmamış.".to_string())?;

        let current_exe =
            std::env::current_exe().map_err(|e| format!("Uygulama konumu bulunamadı: {e}"))?;
        let install_dir = current_exe
            .parent()
            .ok_or_else(|| "Uygulama klasörü belirlenemedi.".to_string())?;
        let gui_exe_name = current_exe
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("rustrec-gui.exe")
            .to_string();

        if !check_install_dir_writable(install_dir) {
            return Err(
                "Uygulama klasörüne yazma izni yok (ör. Program Files). Lütfen güncellemeyi GitHub üzerinden indirin."
                    .to_string(),
            );
        }

        let temp_zip = install_dir.join("rustrec-update.zip.tmp");
        let _ = fs::remove_file(&temp_zip);
        download_file_https(&asset.url, &temp_zip, asset.size_bytes, &|done, total| {
            on_progress(UpdateInstallStage::Downloading(done, total));
        })?;

        on_progress(UpdateInstallStage::Verifying);
        if let Err(err) = verify_file_sha256(&temp_zip, &asset.sha256) {
            let _ = fs::remove_file(&temp_zip);
            return Err(err);
        }

        on_progress(UpdateInstallStage::Extracting);
        let (daemon_new, gui_new) =
            match extract_update_binaries_from_zip(&temp_zip, install_dir, &gui_exe_name) {
                Ok(pair) => {
                    let _ = fs::remove_file(&temp_zip);
                    pair
                }
                Err(err) => {
                    let _ = fs::remove_file(&temp_zip);
                    return Err(err);
                }
            };

        on_progress(UpdateInstallStage::StoppingDaemon);
        let _ = client::send_request(socket_path, &IpcRequest::Shutdown, Duration::from_millis(800));
        let deadline = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < deadline {
            if client::send_request(socket_path, &IpcRequest::Ping, Duration::from_millis(180))
                .is_err()
            {
                break;
            }
            thread::sleep(Duration::from_millis(150));
        }

        on_progress(UpdateInstallStage::Replacing);
        let daemon_target = install_dir.join("rustrec.exe");
        let pairs = [(daemon_new.clone(), daemon_target), (gui_new.clone(), current_exe.clone())];

        let mut last_err = None;
        for attempt in 0..5 {
            match swap_binaries_with_rollback(&pairs) {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 4 {
                        thread::sleep(Duration::from_millis(150));
                    }
                }
            }
        }
        if let Some(err) = last_err {
            let _ = fs::remove_file(&daemon_new);
            let _ = fs::remove_file(&gui_new);
            return Err(err);
        }

        std::process::Command::new(&current_exe)
            .spawn()
            .map_err(|e| format!("Yeni sürüm başlatılamadı: {e}"))?;
        Ok(())
    }
}

#[cfg(not(windows))]
mod win {
    use std::path::Path;
    use rustrec_core::updater::UpdateManifest;
    use super::UpdateInstallStage;

    pub fn fetch_manifest() -> Result<UpdateManifest, String> {
        Err("Uygulama içi güncelleme yalnızca Windows sürümünde desteklenir.".to_string())
    }

    pub fn open_url_in_browser(_url: &str) {}

    pub fn install_update_and_relaunch(
        _manifest: &UpdateManifest,
        _socket_path: &Path,
        _on_progress: impl Fn(UpdateInstallStage),
    ) -> Result<(), String> {
        Err("Uygulama içi güncelleme yalnızca Windows sürümünde desteklenir.".to_string())
    }
}

pub use win::{fetch_manifest, install_update_and_relaunch, open_url_in_browser};
