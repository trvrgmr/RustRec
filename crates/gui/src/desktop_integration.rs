use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

pub const RUSTREC_ICON_PNG: &[u8] = include_bytes!("../../../assets/rustrec.png");

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn xdg_dir(env_key: &str, fallback_suffix: &str) -> Option<PathBuf> {
    if let Some(val) = std::env::var_os(env_key) {
        let path = PathBuf::from(val);
        if !path.as_os_str().is_empty() && path.is_absolute() {
            return Some(path);
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| !h.as_os_str().is_empty())
        .map(|h| h.join(fallback_suffix))
}

fn data_home() -> Option<PathBuf> {
    xdg_dir("XDG_DATA_HOME", ".local/share")
}

fn config_home() -> Option<PathBuf> {
    xdg_dir("XDG_CONFIG_HOME", ".config")
}

pub fn icon_path_in(data_home: &Path) -> PathBuf {
    data_home
        .join("icons")
        .join("hicolor")
        .join("256x256")
        .join("apps")
        .join("rustrec.png")
}

pub fn desktop_entry_path_in(data_home: &Path) -> PathBuf {
    data_home.join("applications").join("rustrec.desktop")
}

pub fn autostart_entry_path_in(config_home: &Path) -> PathBuf {
    config_home.join("autostart").join("rustrec-daemon.desktop")
}

pub fn autostart_entry_path() -> Option<PathBuf> {
    config_home().map(|c| autostart_entry_path_in(&c))
}

pub fn is_autostart_enabled() -> bool {
    autostart_entry_path().is_some_and(|p| p.is_file())
}

fn desktop_exec_quote(raw: &str) -> String {
    if raw.contains([' ', '\t', '"', '\'', '\\', '$', '`']) {
        let mut out = String::with_capacity(raw.len() + 2);
        out.push('"');
        for ch in raw.chars() {
            if matches!(ch, '"' | '`' | '$' | '\\') {
                out.push('\\');
            }
            out.push(ch);
        }
        out.push('"');
        out
    } else {
        raw.to_string()
    }
}

pub fn render_desktop_entry(gui_exec: &str) -> String {
    let exec = desktop_exec_quote(gui_exec);
    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Name=RustRec\n\
Comment=Yerel ve çevrimdışı oyun klibi yöneticisi\n\
Exec={exec}\n\
Icon=rustrec\n\
Terminal=false\n\
Categories=AudioVideo;Video;Recorder;\n\
StartupWMClass=org.local.RustRec\n\
Keywords=clip;replay;shadowplay;recorder;game;\n"
    )
}

pub fn render_autostart_entry(cli_exec: &str) -> String {
    let exec = desktop_exec_quote(cli_exec);
    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Name=RustRec Arka Plan Servisi\n\
Comment=RustRec anlık klip kaydı arka plan servisi\n\
Exec={exec} daemon\n\
Icon=rustrec\n\
Terminal=false\n\
X-GNOME-Autostart-enabled=true\n\
NoDisplay=true\n"
    )
}

fn resolve_gui_exec() -> String {
    std::env::current_exe()
        .ok()
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rustrec-gui".to_string())
}

fn resolve_cli_exec() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("rustrec")))
        .filter(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rustrec".to_string())
}

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| format!("Geçersiz hedef yol: {}", target.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("Klasör oluşturulamadı ({}): {e}", parent.display()))?;

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, target)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Dosya yazılamadı ({}): {err}", target.display()));
    }
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Dosya silinemedi ({}): {e}", path.display())),
    }
}

fn refresh_desktop_caches(data_home: &Path) {
    let apps_dir = data_home.join("applications");
    let icons_dir = data_home.join("icons").join("hicolor");
    let _ = Command::new("update-desktop-database")
        .arg(&apps_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new("gtk-update-icon-cache")
        .args(["-f", "-t"])
        .arg(&icons_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn write_atomic_if_changed(target: &Path, bytes: &[u8]) -> Result<bool, String> {
    if let Ok(existing) = fs::read(target) {
        if existing == bytes {
            return Ok(false);
        }
    }
    write_atomic(target, bytes)?;
    Ok(true)
}

fn install_desktop_entry_in_tracked(
    data_home: &Path,
    gui_exec: &str,
) -> Result<(PathBuf, bool), String> {
    let icon = icon_path_in(data_home);
    let icon_changed = write_atomic_if_changed(&icon, RUSTREC_ICON_PNG)?;

    let desktop = desktop_entry_path_in(data_home);
    let content = render_desktop_entry(gui_exec);
    let desktop_changed = write_atomic_if_changed(&desktop, content.as_bytes())?;
    Ok((desktop, icon_changed || desktop_changed))
}

pub fn remove_desktop_entry_in(data_home: &Path) -> Result<(), String> {
    remove_if_exists(&desktop_entry_path_in(data_home))?;
    remove_if_exists(&icon_path_in(data_home))?;
    Ok(())
}

pub fn install_autostart_entry_in(config_home: &Path, cli_exec: &str) -> Result<PathBuf, String> {
    let desktop = autostart_entry_path_in(config_home);
    let content = render_autostart_entry(cli_exec);
    write_atomic(&desktop, content.as_bytes())?;
    Ok(desktop)
}

pub fn remove_autostart_entry_in(config_home: &Path) -> Result<(), String> {
    remove_if_exists(&autostart_entry_path_in(config_home))
}

pub fn install_desktop_entry() -> Result<PathBuf, String> {
    let data = data_home().ok_or_else(|| "XDG veri dizini bulunamadı".to_string())?;
    let (path, changed) = install_desktop_entry_in_tracked(&data, &resolve_gui_exec())?;
    if changed {
        std::thread::spawn(move || refresh_desktop_caches(&data));
    }
    Ok(path)
}

pub fn remove_desktop_entry() -> Result<(), String> {
    let data = data_home().ok_or_else(|| "XDG veri dizini bulunamadı".to_string())?;
    remove_desktop_entry_in(&data)?;
    std::thread::spawn(move || refresh_desktop_caches(&data));
    Ok(())
}

pub fn sync_desktop_entry(enabled: bool) {
    if enabled {
        if let Err(err) = install_desktop_entry() {
            tracing::warn!(error = %err, "Uygulama menüsü kısayolu senkronize edilemedi");
        }
    }
}

pub fn install_autostart_entry() -> Result<PathBuf, String> {
    let config = config_home().ok_or_else(|| "XDG ayar dizini bulunamadı".to_string())?;
    install_autostart_entry_in(&config, &resolve_cli_exec())
}

pub fn remove_autostart_entry() -> Result<(), String> {
    let config = config_home().ok_or_else(|| "XDG ayar dizini bulunamadı".to_string())?;
    remove_autostart_entry_in(&config)
}

pub fn set_autostart_enabled(enabled: bool) -> Result<(), String> {
    if enabled {
        install_autostart_entry().map(|_| ())
    } else {
        remove_autostart_entry()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn desktop_and_autostart_install_remove_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("share");
        let config = tmp.path().join("config");

        let (desktop, changed_first) =
            install_desktop_entry_in_tracked(&data, "/opt/my apps/rustrec-gui").unwrap();
        assert!(changed_first);
        let (_, changed_second) =
            install_desktop_entry_in_tracked(&data, "/opt/my apps/rustrec-gui").unwrap();
        assert!(!changed_second);
        let icon = icon_path_in(&data);
        assert!(desktop.is_file());
        assert!(icon.is_file());
        assert_eq!(fs::read(&icon).unwrap(), RUSTREC_ICON_PNG);
        assert!(RUSTREC_ICON_PNG.starts_with(b"\x89PNG\r\n\x1a\n"));

        let desktop_text = fs::read_to_string(&desktop).unwrap();
        assert!(desktop_text.contains("Exec=\"/opt/my apps/rustrec-gui\""));
        assert!(desktop_text.contains("Icon=rustrec"));
        assert!(desktop_text.contains("StartupWMClass=org.local.RustRec"));

        let autostart = install_autostart_entry_in(&config, "/usr/local/bin/rustrec").unwrap();
        assert!(autostart.is_file());
        let autostart_text = fs::read_to_string(&autostart).unwrap();
        assert!(autostart_text.contains("Exec=/usr/local/bin/rustrec daemon"));
        assert!(autostart_text.contains("X-GNOME-Autostart-enabled=true"));

        remove_desktop_entry_in(&data).unwrap();
        assert!(!desktop.exists());
        assert!(!icon.exists());
        // Tekrar silmek hata vermemeli
        remove_desktop_entry_in(&data).unwrap();

        remove_autostart_entry_in(&config).unwrap();
        assert!(!autostart.exists());
        remove_autostart_entry_in(&config).unwrap();
    }
}
