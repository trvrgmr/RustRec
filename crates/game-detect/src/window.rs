#[cfg(unix)]
use std::env;
#[cfg(unix)]
use std::process::Command;

use rustrec_core::sanitize_name;
#[cfg(unix)]
use serde_json::Value;

#[cfg(unix)]
use crate::{hyprland, x11};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveWindow {
    pub class: Option<String>,
    pub title: Option<String>,
    pub pid: Option<u32>,
}

/// Çalışan masaüstü ortamına göre aktif pencereyi algılar.
/// Linux: Hyprland -> Sway -> X11 (`x11rb`). Windows: Win32 `GetForegroundWindow`.
#[cfg(unix)]
pub fn detect_active_window() -> Option<ActiveWindow> {
    let is_hyprland = env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
        || env::var("XDG_CURRENT_DESKTOP")
            .is_ok_and(|v| v.to_ascii_lowercase().contains("hyprland"));

    if is_hyprland {
        // Hyprland yanıt verdiyse (boş masaüstünde `Some(None)` dahil) XWayland X11 yedeğine düşme.
        if let Some(win_opt) = hyprland::query_hyprland_window() {
            return win_opt;
        }
    }

    if env::var_os("SWAYSOCK").is_some_and(|v| !v.is_empty()) {
        if let Some(win) = detect_sway_window() {
            return Some(win);
        }
    }

    if env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
        if let Some(win) = x11::detect_x11_window() {
            return Some(win);
        }
    }

    None
}

#[cfg(windows)]
pub fn detect_active_window() -> Option<ActiveWindow> {
    crate::windows::detect_windows_window()
}

#[cfg(not(any(unix, windows)))]
pub fn detect_active_window() -> Option<ActiveWindow> {
    None
}

#[cfg(unix)]
fn detect_sway_window() -> Option<ActiveWindow> {
    let output = Command::new("swaymsg")
        .args(["-t", "get_tree"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let root: Value = serde_json::from_slice(&output.stdout).ok()?;
    find_sway_focused(&root)
}

#[cfg(unix)]
fn find_sway_focused(node: &Value) -> Option<ActiveWindow> {
    if node.get("focused").and_then(Value::as_bool) == Some(true) {
        let app_id = node
            .get("app_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                node.get("window_properties")
                    .and_then(|wp| wp.get("class"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            });
        let title = node
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let pid = node
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok())
            .filter(|&p| p > 0);
        if app_id.is_some() || title.is_some() || pid.is_some() {
            return Some(ActiveWindow {
                class: app_id,
                title,
                pid,
            });
        }
        return None;
    }

    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(Value::as_array) {
            for child in children {
                if let Some(found) = find_sway_focused(child) {
                    return Some(found);
                }
            }
        }
    }

    None
}

/// Aktif pencereden klasör ve dosya adında kullanılacak sade program adını seçer.
pub fn pick_program_name(window: &ActiveWindow) -> String {
    if let Some(class) = window.class.as_deref() {
        let trimmed = class.trim();
        if !trimmed.is_empty() {
            let simplified = simplify_class_name(trimmed);
            let sanitized = sanitize_name(&simplified);
            if sanitized != "Desktop" {
                return sanitized;
            }
        }
    }

    if let Some(title) = window.title.as_deref() {
        let sanitized = sanitize_name(title);
        if sanitized != "Desktop" {
            return sanitized;
        }
    }

    "Desktop".to_string()
}

pub(crate) fn simplify_class_name(class: &str) -> String {
    let base = if class.matches('.').count() >= 2 {
        class.rsplit('.').next().unwrap_or(class)
    } else {
        class
    };

    if let Some(stripped) = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
    {
        if !stripped.trim().is_empty() {
            return stripped.to_string();
        }
    }

    // Büyük/küçük harf duyarsız `.exe` kontrolü (ör. `.Exe`)
    if base.len() > 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
        let stripped = &base[..base.len() - 4];
        if !stripped.trim().is_empty() {
            return stripped.to_string();
        }
    }

    base.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_program_name_simplifies_reverse_dns_and_exe() {
        let win = ActiveWindow {
            class: Some("org.mozilla.firefox".to_string()),
            title: Some("Some Page".to_string()),
            pid: None,
        };
        assert_eq!(pick_program_name(&win), "firefox");

        let win2 = ActiveWindow {
            class: Some("com.obsproject.Studio".to_string()),
            title: None,
            pid: None,
        };
        assert_eq!(pick_program_name(&win2), "Studio");

        let win3 = ActiveWindow {
            class: Some("EldenRing.exe".to_string()),
            title: None,
            pid: None,
        };
        assert_eq!(pick_program_name(&win3), "EldenRing");

        let win4 = ActiveWindow {
            class: Some("VALORANT.EXE".to_string()),
            title: None,
            pid: None,
        };
        assert_eq!(pick_program_name(&win4), "VALORANT");
    }

    #[test]
    fn pick_program_name_falls_back_to_title_then_desktop() {
        let win = ActiveWindow {
            class: Some("   ".to_string()),
            title: Some("Hollow Knight".to_string()),
            pid: None,
        };
        assert_eq!(pick_program_name(&win), "Hollow Knight");

        let empty = ActiveWindow {
            class: None,
            title: None,
            pid: None,
        };
        assert_eq!(pick_program_name(&empty), "Desktop");
    }
}
