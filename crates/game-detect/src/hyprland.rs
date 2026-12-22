use std::env;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;

use crate::window::ActiveWindow;

const HYPR_SOCKET_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_HYPR_REPLY_BYTES: u64 = 128 * 1024;

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct HyprActiveWindow {
    #[serde(default)]
    class: String,
    #[serde(default)]
    initial_class: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    initial_title: String,
    #[serde(default)]
    pid: i64,
}

fn non_empty(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn parse_hyprland_activewindow(json: &str) -> Option<ActiveWindow> {
    let parsed: HyprActiveWindow = serde_json::from_str(json).ok()?;

    let class = non_empty(parsed.class).or_else(|| non_empty(parsed.initial_class));
    let title = non_empty(parsed.title).or_else(|| non_empty(parsed.initial_title));
    let pid = if parsed.pid > 0 {
        u32::try_from(parsed.pid).ok()
    } else {
        None
    };

    if class.is_none() && title.is_none() && pid.is_none() {
        return None;
    }

    Some(ActiveWindow { class, title, pid })
}

fn hyprland_socket_path() -> Option<PathBuf> {
    let runtime = env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty())?;
    let sig = env::var_os("HYPRLAND_INSTANCE_SIGNATURE").filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(runtime)
            .join("hypr")
            .join(sig)
            .join(".socket.sock"),
    )
}

fn query_hyprland_socket_json(socket_path: &Path) -> Option<String> {
    let mut stream = UnixStream::connect(socket_path).ok()?;
    let _ = stream.set_read_timeout(Some(HYPR_SOCKET_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HYPR_SOCKET_TIMEOUT));
    stream.write_all(b"j/activewindow").ok()?;
    let mut buf = String::new();
    stream
        .take(MAX_HYPR_REPLY_BYTES)
        .read_to_string(&mut buf)
        .ok()?;
    Some(buf)
}

/// Hyprland oturumunda aktif pencereyi sorgular.
/// `Some(win_opt)` Hyprland yanıt verdiğini (boş masaüstünde `Some(None)`),
/// `None` ise Hyprland'a ulaşılamadığını belirtir.
pub fn query_hyprland_window() -> Option<Option<ActiveWindow>> {
    if let Some(sock) = hyprland_socket_path() {
        if let Some(json) = query_hyprland_socket_json(&sock) {
            return Some(parse_hyprland_activewindow(&json));
        }
    }

    let output = Command::new("hyprctl")
        .args(["activewindow", "-j"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(parse_hyprland_activewindow(&stdout))
}

pub fn detect_hyprland_window() -> Option<ActiveWindow> {
    query_hyprland_window().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_normal_hyprland_window() {
        let json = r#"{
            "class": "cs2",
            "initialClass": "steam_app_730",
            "title": "Counter-Strike 2",
            "initialTitle": "CS2",
            "pid": 14567
        }"#;
        let win = parse_hyprland_activewindow(json).unwrap();
        assert_eq!(win.class.as_deref(), Some("cs2"));
        assert_eq!(win.title.as_deref(), Some("Counter-Strike 2"));
        assert_eq!(win.pid, Some(14567));
    }

    #[test]
    fn parse_empty_object_returns_none() {
        assert_eq!(parse_hyprland_activewindow("{}"), None);
        assert_eq!(parse_hyprland_activewindow(""), None);
    }

    #[test]
    fn parse_falls_back_to_initial_class_and_title() {
        let json = r#"{
            "class": "",
            "initialClass": "steam_app_1091500",
            "title": "  ",
            "initialTitle": "Cyberpunk 2077",
            "pid": 0
        }"#;
        let win = parse_hyprland_activewindow(json).unwrap();
        assert_eq!(win.class.as_deref(), Some("steam_app_1091500"));
        assert_eq!(win.title.as_deref(), Some("Cyberpunk 2077"));
        assert_eq!(win.pid, None);
    }

    #[test]
    fn direct_hyprland_socket_query_avoids_subprocess() {
        use std::os::unix::net::UnixListener;
        use std::thread;
        use tempfile::TempDir;

        let temp = TempDir::new().unwrap();
        let sock = temp.path().join(".socket.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 32];
            let n = stream.read(&mut req).unwrap();
            assert_eq!(&req[..n], b"j/activewindow");
            stream
                .write_all(br#"{"class":"cs2","title":"Counter-Strike 2","pid":777}"#)
                .unwrap();
        });

        let json = query_hyprland_socket_json(&sock).unwrap();
        let win = parse_hyprland_activewindow(&json).unwrap();
        assert_eq!(win.class.as_deref(), Some("cs2"));
        assert_eq!(win.pid, Some(777));
        handle.join().unwrap();
    }
}
