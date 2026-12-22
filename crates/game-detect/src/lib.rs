//! Active window detection and offline Steam App ID resolution.

#[cfg(unix)]
pub mod hyprland;
pub mod steam;
pub mod window;
#[cfg(windows)]
pub mod windows;
#[cfg(unix)]
pub mod x11;

use std::path::PathBuf;

use rustrec_core::{sanitize_name, GameInfo};
pub use window::{detect_active_window, pick_program_name, ActiveWindow};

/// Verilen aktif pencere bilgisini ve Steam kök dizinlerini kullanarak
/// tamamen çevrimdışı `GameInfo` üretir.
pub fn resolve_game_info_with_roots(
    window: Option<&ActiveWindow>,
    steam_roots: &[PathBuf],
) -> GameInfo {
    let Some(win) = window else {
        return GameInfo {
            name: "Desktop".to_string(),
            folder_name: "Desktop".to_string(),
            steam_app_id: None,
            window_class: None,
            window_title: None,
            pid: None,
        };
    };

    let steam_app_id = win
        .class
        .as_deref()
        .and_then(steam::extract_steam_app_id_from_class)
        .or_else(|| win.pid.and_then(steam::find_steam_app_id_for_pid));

    let name = if let Some(app_id) = steam_app_id {
        steam::lookup_steam_game_name_in_roots(app_id, steam_roots)
            .or_else(|| {
                win.title
                    .as_deref()
                    .map(sanitize_name)
                    .filter(|t| t != "Desktop")
            })
            .unwrap_or_else(|| pick_program_name(win))
    } else {
        pick_program_name(win)
    };

    let folder_name = sanitize_name(&name);

    GameInfo {
        name,
        folder_name,
        steam_app_id,
        window_class: win.class.clone(),
        window_title: win.title.clone(),
        pid: win.pid,
    }
}

/// Şu an odaklanmış pencereden (Hyprland / Sway / X11) oyun veya program bilgisini algılar.
pub fn detect_current_game() -> GameInfo {
    let window = detect_active_window();
    let steam_roots = steam::default_steam_roots();
    resolve_game_info_with_roots(window.as_ref(), &steam_roots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn resolve_none_window_returns_desktop() {
        let info = resolve_game_info_with_roots(None, &[]);
        assert_eq!(info.name, "Desktop");
        assert_eq!(info.folder_name, "Desktop");
        assert_eq!(info.steam_app_id, None);
    }

    #[test]
    fn resolve_steam_window_uses_manifest_name() {
        let temp = TempDir::new().unwrap();
        let steamapps = temp.path().join("steamapps");
        fs::create_dir_all(&steamapps).unwrap();
        fs::write(
            steamapps.join("appmanifest_730.acf"),
            r#"
"AppState"
{
    "appid" "730"
    "name"  "Counter-Strike 2"
}
"#,
        )
        .unwrap();

        let win = ActiveWindow {
            class: Some("steam_app_730".to_string()),
            title: Some("cs2".to_string()),
            pid: Some(999999),
        };
        let info = resolve_game_info_with_roots(Some(&win), &[temp.path().to_path_buf()]);
        assert_eq!(info.steam_app_id, Some(730));
        assert_eq!(info.name, "Counter-Strike 2");
        assert_eq!(info.folder_name, "Counter-Strike 2");
    }

    #[test]
    fn resolve_non_steam_window_uses_simple_program_name() {
        let win = ActiveWindow {
            class: Some("org.mozilla.firefox".to_string()),
            title: Some("YouTube - Mozilla Firefox".to_string()),
            pid: None,
        };
        let info = resolve_game_info_with_roots(Some(&win), &[]);
        assert_eq!(info.steam_app_id, None);
        assert_eq!(info.name, "firefox");
        assert_eq!(info.folder_name, "firefox");
    }
}
