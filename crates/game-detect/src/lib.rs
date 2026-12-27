//! Active window detection and offline game resolution (Steam, Epic, built-in dictionary, custom aliases).

#[cfg(unix)]
pub mod hyprland;
pub mod launchers;
pub mod steam;
pub mod window;
#[cfg(windows)]
pub mod windows;
#[cfg(unix)]
pub mod x11;

use std::path::{Path, PathBuf};

use rustrec_core::{sanitize_name, GameAliasRule, GameInfo};
pub use launchers::{
    default_epic_manifest_dirs, load_epic_manifests, lookup_builtin_game_name,
    lookup_epic_game_name, match_custom_alias, normalize_exe_stem, parse_epic_item_manifest,
    parse_legendary_installed_json, EpicManifestEntry,
};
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

fn resolve_game_info_full_with_exe(
    window: Option<&ActiveWindow>,
    exe_path: Option<&Path>,
    steam_roots: &[PathBuf],
    epic_manifest_dirs: &[PathBuf],
    custom_aliases: &[GameAliasRule],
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

    let exe_stem = exe_path
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str());

    let steam_app_id = win
        .class
        .as_deref()
        .and_then(steam::extract_steam_app_id_from_class)
        .or_else(|| win.pid.and_then(steam::find_steam_app_id_for_pid));

    // Öncelik sırası:
    // 1. custom_aliases
    // 2. Steam manifest
    // 3. Epic çevrimdışı manifest
    // 4. Yerleşik sözlük
    // 5. pick_program_name(win)
    let name = launchers::match_custom_alias(win, exe_stem, custom_aliases)
        .or_else(|| steam_app_id.and_then(|id| steam::lookup_steam_game_name_in_roots(id, steam_roots)))
        .or_else(|| launchers::lookup_epic_game_name(win, exe_path, epic_manifest_dirs))
        .or_else(|| launchers::lookup_builtin_game_name(win, exe_stem))
        .unwrap_or_else(|| pick_program_name(win));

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

/// Verilen aktif pencereyi (1) özel takma adlar, (2) Steam manifesti,
/// (3) Epic/Legendary çevrimdışı manifesti, (4) yerleşik sözlük ve
/// (5) `pick_program_name` öncelik sırasıyla çözer.
pub fn resolve_game_info_full(
    window: Option<&ActiveWindow>,
    steam_roots: &[PathBuf],
    epic_manifest_dirs: &[PathBuf],
    custom_aliases: &[GameAliasRule],
) -> GameInfo {
    let exe_path = window
        .and_then(|win| win.pid)
        .and_then(launchers::query_exe_path_for_pid);
    resolve_game_info_full_with_exe(
        window,
        exe_path.as_deref(),
        steam_roots,
        epic_manifest_dirs,
        custom_aliases,
    )
}

/// Şu an odaklanmış pencereden (Hyprland / Sway / X11) oyun veya program bilgisini algılar.
pub fn detect_current_game() -> GameInfo {
    let window = detect_active_window();
    let steam_roots = steam::default_steam_roots();
    resolve_game_info_with_roots(window.as_ref(), &steam_roots)
}

/// Şu an odaklanmış pencereden özel takma ad kuralları, Steam, Epic ve yerleşik sözlük
/// desteğiyle çevrimdışı oyun bilgisini algılar.
pub fn detect_current_game_with_aliases(custom_aliases: &[GameAliasRule]) -> GameInfo {
    let window = detect_active_window();
    let steam_roots = steam::default_steam_roots();
    let epic_dirs = launchers::default_epic_manifest_dirs();
    resolve_game_info_full(window.as_ref(), &steam_roots, &epic_dirs, custom_aliases)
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

    #[test]
    fn resolve_full_respects_priority_custom_then_steam_then_epic_then_builtin_then_fallback() {
        let steam_dir = TempDir::new().unwrap();
        let steamapps = steam_dir.path().join("steamapps");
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

        let epic_dir = TempDir::new().unwrap();
        fs::write(
            epic_dir.path().join("fn.item"),
            r#"{
                "DisplayName": "Fortnite (Epic Manifest)",
                "InstallLocation": "C:\\Games\\Fortnite",
                "LaunchExecutable": "FortniteClient-Win64-Shipping.exe"
            }"#,
        )
        .unwrap();

        let steam_roots = [steam_dir.path().to_path_buf()];
        let epic_dirs = [epic_dir.path().to_path_buf()];

        // 1. Custom alias overrides Steam manifest
        let cs_win = ActiveWindow {
            class: Some("steam_app_730".to_string()),
            title: Some("CS2".to_string()),
            pid: None,
        };
        let cs_aliases = [GameAliasRule {
            pattern: "steam_app_730".to_string(),
            display_name: "CS2 Custom".to_string(),
        }];
        let info = resolve_game_info_full(Some(&cs_win), &steam_roots, &epic_dirs, &cs_aliases);
        assert_eq!(info.steam_app_id, Some(730));
        assert_eq!(info.name, "CS2 Custom");
        assert_eq!(info.folder_name, "CS2 Custom");

        // 1b. Custom alias overrides built-in dictionary
        let val_win = ActiveWindow {
            class: Some("VALORANT-Win64-Shipping.exe".to_string()),
            title: Some("VALORANT".to_string()),
            pid: None,
        };
        let val_aliases = [GameAliasRule {
            pattern: "valorant".to_string(),
            display_name: "Valo Ranked".to_string(),
        }];
        let info = resolve_game_info_full(Some(&val_win), &steam_roots, &epic_dirs, &val_aliases);
        assert_eq!(info.name, "Valo Ranked");

        // 2. Steam manifest beats Epic and built-in
        let info = resolve_game_info_full(Some(&cs_win), &steam_roots, &epic_dirs, &[]);
        assert_eq!(info.steam_app_id, Some(730));
        assert_eq!(info.name, "Counter-Strike 2");

        // 3. Epic manifest beats built-in dictionary
        let fn_win = ActiveWindow {
            class: Some("FortniteClient-Win64-Shipping.exe".to_string()),
            title: Some("Fortnite".to_string()),
            pid: None,
        };
        let info = resolve_game_info_full_with_exe(
            Some(&fn_win),
            Some(Path::new(r"C:\Games\Fortnite\FortniteClient-Win64-Shipping.exe")),
            &steam_roots,
            &epic_dirs,
            &[],
        );
        assert_eq!(info.name, "Fortnite (Epic Manifest)");

        // 4. Built-in dictionary used when no alias/steam/epic matches
        let info = resolve_game_info_full(Some(&val_win), &steam_roots, &epic_dirs, &[]);
        assert_eq!(info.name, "VALORANT");

        // 5. Fallback to pick_program_name
        let browser = ActiveWindow {
            class: Some("org.mozilla.firefox".to_string()),
            title: Some("Docs".to_string()),
            pid: None,
        };
        let info = resolve_game_info_full(Some(&browser), &steam_roots, &epic_dirs, &[]);
        assert_eq!(info.name, "firefox");
    }
}
