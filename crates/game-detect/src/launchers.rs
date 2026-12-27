use std::fs;
use std::path::{Path, PathBuf};

use rustrec_core::GameAliasRule;
use serde_json::Value;

use crate::window::{simplify_class_name, ActiveWindow};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpicManifestEntry {
    pub display_name: String,
    pub install_location: Option<String>,
    pub launch_executable: Option<String>,
}

const BUILTIN_GAMES: &[(&str, &str)] = &[
    // Riot
    ("valorant-win64-shipping", "VALORANT"),
    ("valorant", "VALORANT"),
    ("league of legends", "League of Legends"),
    ("leagueclientux", "League of Legends"),
    ("2xko", "2XKO"),
    // Battle.net
    ("overwatch", "Overwatch 2"),
    ("wow", "World of Warcraft"),
    ("wowclassic", "World of Warcraft"),
    ("diablo iv", "Diablo IV"),
    ("hearthstone", "Hearthstone"),
    ("cod", "Call of Duty"),
    ("blackops6", "Call of Duty"),
    // EA
    ("r5apex", "Apex Legends"),
    ("r5apex_dx12", "Apex Legends"),
    ("fc25", "EA SPORTS FC 25"),
    ("fc24", "EA SPORTS FC 24"),
    ("bf2042", "Battlefield 2042"),
    ("ts4_x64", "The Sims 4"),
    // Ubisoft
    ("rainbowsix", "Rainbow Six Siege"),
    ("rainbowsix_vulkan", "Rainbow Six Siege"),
    ("rainbowsix_dx11", "Rainbow Six Siege"),
    ("acmirage", "Assassin's Creed Mirage"),
    ("trackmania", "Trackmania"),
    // Epic / Standalone
    ("fortniteclient-win64-shipping", "Fortnite"),
    ("rocketleague", "Rocket League"),
    ("genshinimpact", "Genshin Impact"),
    ("minecraft", "Minecraft"),
    ("robloxplayerbeta", "Roblox"),
    ("escapefromtarkov", "Escape from Tarkov"),
    ("starcitizen", "Star Citizen"),
];

/// Çalıştırılabilir dosya adı, pencere sınıfı veya yol sonundan `.exe` uzantısını
/// temizleyip küçük harfe çevirir.
pub fn normalize_exe_stem(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .trim();
    let stripped = if base.len() > 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
        &base[..base.len() - 4]
    } else {
        base
    };
    stripped.trim().to_ascii_lowercase()
}

fn normalize_path_for_prefix(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

/// Platforma göre varsayılan Epic Games `.item` manifest dizinlerini ve
/// Legendary/Heroic `installed.json` dosyalarını döndürür.
#[cfg(windows)]
pub fn default_epic_manifest_dirs() -> Vec<PathBuf> {
    vec![PathBuf::from(
        r"C:\ProgramData\Epic\EpicGamesLauncher\Data\Manifests",
    )]
}

#[cfg(unix)]
pub fn default_epic_manifest_dirs() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    vec![
        home.join(".config/heroic/legendaryConfig/legendary/installed.json"),
        home.join(".config/legendary/installed.json"),
        home.join(
            ".var/app/com.heroicgameslauncher.hgl/config/heroic/legendaryConfig/legendary/installed.json",
        ),
        home.join(".local/share/Epic/EpicGamesLauncher/Data/Manifests"),
    ]
}

#[cfg(not(any(unix, windows)))]
pub fn default_epic_manifest_dirs() -> Vec<PathBuf> {
    Vec::new()
}

/// Verilen PID'ye ait çalıştırılabilir dosya yolunu çevrimdışı olarak sorgular.
#[cfg(windows)]
pub(crate) fn query_exe_path_for_pid(pid: u32) -> Option<PathBuf> {
    crate::windows::query_process_exe_path(pid)
}

#[cfg(unix)]
pub(crate) fn query_exe_path_for_pid(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn query_exe_path_for_pid(_pid: u32) -> Option<PathBuf> {
    None
}

fn non_empty_trimmed(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Tek bir Epic Games `.item` JSON manifest dosyasını ayrıştırır.
pub fn parse_epic_item_manifest(content: &str) -> Option<EpicManifestEntry> {
    let value: Value = serde_json::from_str(content).ok()?;
    let display_name = non_empty_trimmed(value.get("DisplayName"))?;
    let install_location = non_empty_trimmed(value.get("InstallLocation"));
    let launch_executable = non_empty_trimmed(value.get("LaunchExecutable"));
    Some(EpicManifestEntry {
        display_name,
        install_location,
        launch_executable,
    })
}

/// Heroic / Legendary `installed.json` dosyasını ayrıştırır.
pub fn parse_legendary_installed_json(content: &str) -> Vec<EpicManifestEntry> {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(content) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for item in map.values() {
        let display_name = non_empty_trimmed(item.get("title"))
            .or_else(|| non_empty_trimmed(item.get("DisplayName")));
        let Some(display_name) = display_name else {
            continue;
        };
        let install_location = non_empty_trimmed(item.get("install_path"))
            .or_else(|| non_empty_trimmed(item.get("InstallLocation")));
        let launch_executable = non_empty_trimmed(item.get("executable"))
            .or_else(|| non_empty_trimmed(item.get("LaunchExecutable")));
        entries.push(EpicManifestEntry {
            display_name,
            install_location,
            launch_executable,
        });
    }
    entries
}

/// Verilen dizin veya JSON dosyası yollarından Epic/Legendary manifest kayıtlarını yükler.
pub fn load_epic_manifests(manifest_dirs: &[PathBuf]) -> Vec<EpicManifestEntry> {
    let mut entries = Vec::new();

    for path in manifest_dirs {
        if path.is_file() {
            load_epic_manifest_file(path, &mut entries);
            continue;
        }
        let Ok(read_dir) = fs::read_dir(path) else {
            continue;
        };
        for dir_entry in read_dir.filter_map(Result::ok) {
            let file_path = dir_entry.path();
            if file_path.is_file() {
                load_epic_manifest_file(&file_path, &mut entries);
            }
        }
    }

    entries
}

fn load_epic_manifest_file(path: &Path, out: &mut Vec<EpicManifestEntry>) {
    let is_item = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("item"));
    let is_installed_json = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("installed.json"));

    if !is_item && !is_installed_json {
        return;
    }
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    if is_item {
        if let Some(entry) = parse_epic_item_manifest(&content) {
            out.push(entry);
        }
    } else {
        out.extend(parse_legendary_installed_json(&content));
    }
}

/// Aktif pencere ve isteğe bağlı çalıştırılabilir dosya yolunu Epic/Legendary manifestleri ile eşleştirir.
pub fn lookup_epic_game_name(
    window: &ActiveWindow,
    exe_path: Option<&Path>,
    manifest_dirs: &[PathBuf],
) -> Option<String> {
    if manifest_dirs.is_empty() {
        return None;
    }
    let entries = load_epic_manifests(manifest_dirs);
    if entries.is_empty() {
        return None;
    }

    let exe_norm = exe_path
        .map(|p| p.to_string_lossy().into_owned())
        .map(|s| normalize_path_for_prefix(&s));
    let exe_stem = exe_path
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(normalize_exe_stem)
        .filter(|s| !s.is_empty());
    let class_stem = window
        .class
        .as_deref()
        .map(simplify_class_name)
        .map(|s| normalize_exe_stem(&s))
        .filter(|s| !s.is_empty());
    let raw_class_stem = window
        .class
        .as_deref()
        .map(normalize_exe_stem)
        .filter(|s| !s.is_empty());
    let title_lower = window
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    // 1. Tam kurulum yolu öneki eşleşmesi (en güçlü sinyal).
    if let Some(ref exe_path_norm) = exe_norm {
        for entry in &entries {
            let Some(ref install_loc) = entry.install_location else {
                continue;
            };
            let install_norm = normalize_path_for_prefix(install_loc);
            if install_norm.len() < 3 {
                continue;
            }
            let prefix = format!("{install_norm}/");
            if exe_path_norm == &install_norm || exe_path_norm.starts_with(&prefix) {
                return Some(entry.display_name.clone());
            }
        }
    }

    // 2. LaunchExecutable dosya adı kökü eşleşmesi.
    for entry in &entries {
        let Some(ref launch_exe) = entry.launch_executable else {
            continue;
        };
        let launch_stem = normalize_exe_stem(launch_exe);
        if launch_stem.is_empty() {
            continue;
        }
        if exe_stem.as_deref() == Some(launch_stem.as_str())
            || class_stem.as_deref() == Some(launch_stem.as_str())
            || raw_class_stem.as_deref() == Some(launch_stem.as_str())
        {
            return Some(entry.display_name.clone());
        }
    }

    // 3. Pencere başlığı ile büyük/küçük harf duyarsız tam eşleşme.
    if let Some(ref title) = title_lower {
        for entry in &entries {
            if entry.display_name.trim().to_ascii_lowercase() == *title {
                return Some(entry.display_name.clone());
            }
        }
    }

    None
}

/// Kullanıcının özel `GameAliasRule` kurallarını pencere sınıfı, normalize edilmiş exe kökü
/// veya pencere başlığı üzerinde büyük/küçük harf duyarsız eşleştirir.
pub fn match_custom_alias(
    window: &ActiveWindow,
    exe_stem: Option<&str>,
    custom_aliases: &[GameAliasRule],
) -> Option<String> {
    if custom_aliases.is_empty() {
        return None;
    }

    let raw_class = window
        .class
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let class_stem = window
        .class
        .as_deref()
        .map(simplify_class_name)
        .map(|s| normalize_exe_stem(&s))
        .filter(|s| !s.is_empty());
    let norm_exe = exe_stem
        .map(normalize_exe_stem)
        .filter(|s| !s.is_empty());
    let title_lower = window
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    for rule in custom_aliases {
        let display_name = rule.display_name.trim();
        if display_name.is_empty() {
            continue;
        }
        let pattern = normalize_exe_stem(&rule.pattern);
        if pattern.is_empty() {
            continue;
        }

        let matched = raw_class.as_deref().is_some_and(|c| c.contains(&pattern))
            || class_stem.as_deref().is_some_and(|c| c.contains(&pattern))
            || norm_exe.as_deref().is_some_and(|e| e.contains(&pattern))
            || title_lower.as_deref().is_some_and(|t| t.contains(&pattern));

        if matched {
            return Some(display_name.to_string());
        }
    }

    None
}

fn lookup_builtin_key(normalized: &str) -> Option<&'static str> {
    BUILTIN_GAMES
        .iter()
        .find(|(key, _)| *key == normalized)
        .map(|(_, display)| *display)
}

/// Yerleşik çevrimdışı başlatıcı/oyun sözlüğünden oyun adını çözer.
pub fn lookup_builtin_game_name(window: &ActiveWindow, exe_stem: Option<&str>) -> Option<String> {
    let norm_exe = exe_stem
        .map(normalize_exe_stem)
        .filter(|s| !s.is_empty());
    let raw_class_stem = window
        .class
        .as_deref()
        .map(normalize_exe_stem)
        .filter(|s| !s.is_empty());
    let class_stem = window
        .class
        .as_deref()
        .map(simplify_class_name)
        .map(|s| normalize_exe_stem(&s))
        .filter(|s| !s.is_empty());
    let title_stem = window
        .title
        .as_deref()
        .map(normalize_exe_stem)
        .filter(|s| !s.is_empty());
    let title_lower = window
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    // Minecraft (javaw / java + başlıkta "minecraft")
    let is_java = matches!(norm_exe.as_deref(), Some("javaw" | "java"))
        || matches!(class_stem.as_deref(), Some("javaw" | "java"))
        || matches!(raw_class_stem.as_deref(), Some("javaw" | "java"));
    if is_java && title_lower.as_deref().is_some_and(|t| t.contains("minecraft")) {
        return Some("Minecraft".to_string());
    }

    for candidate in [
        norm_exe.as_deref(),
        raw_class_stem.as_deref(),
        class_stem.as_deref(),
        title_stem.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(name) = lookup_builtin_key(candidate) {
            return Some(name.to_string());
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn epic_item_manifest_parses_and_matches_exe_path_stem_and_title() {
        let temp = TempDir::new().unwrap();
        let manifest_json = r#"{
            "DisplayName": "Alan Wake 2",
            "InstallLocation": "C:\\Program Files\\Epic Games\\AlanWake2",
            "LaunchExecutable": "AlanWake2.exe"
        }"#;
        fs::write(temp.path().join("abc123.item"), manifest_json).unwrap();

        let parsed = parse_epic_item_manifest(manifest_json).unwrap();
        assert_eq!(parsed.display_name, "Alan Wake 2");
        assert_eq!(
            parsed.install_location.as_deref(),
            Some(r"C:\Program Files\Epic Games\AlanWake2")
        );
        assert_eq!(parsed.launch_executable.as_deref(), Some("AlanWake2.exe"));

        // Match via install path prefix
        let win_unreal = ActiveWindow {
            class: Some("UnrealWindow".to_string()),
            title: Some("Game".to_string()),
            pid: None,
        };
        let exe = Path::new(r"C:\Program Files\Epic Games\AlanWake2\AlanWake2.exe");
        assert_eq!(
            lookup_epic_game_name(&win_unreal, Some(exe), &[temp.path().to_path_buf()]).as_deref(),
            Some("Alan Wake 2")
        );

        // Match via launch executable stem against window class
        let win_class = ActiveWindow {
            class: Some("alanwake2.EXE".to_string()),
            title: None,
            pid: None,
        };
        assert_eq!(
            lookup_epic_game_name(&win_class, None, &[temp.path().to_path_buf()]).as_deref(),
            Some("Alan Wake 2")
        );

        // Match via exact case-insensitive window title
        let win_title = ActiveWindow {
            class: Some("UnrealWindow".to_string()),
            title: Some("alan wake 2".to_string()),
            pid: None,
        };
        assert_eq!(
            lookup_epic_game_name(&win_title, None, &[temp.path().to_path_buf()]).as_deref(),
            Some("Alan Wake 2")
        );
    }

    #[test]
    fn legendary_installed_json_parses_and_matches() {
        let temp = TempDir::new().unwrap();
        let installed = temp.path().join("installed.json");
        fs::write(
            &installed,
            r#"{
                "Sugar": {
                    "title": "Rocket League",
                    "install_path": "/home/user/Games/Heroic/rocketleague",
                    "executable": "Binaries/Win64/RocketLeague.exe"
                }
            }"#,
        )
        .unwrap();

        let win = ActiveWindow {
            class: Some("RocketLeague.exe".to_string()),
            title: Some("Rocket League (64-bit, DX11)".to_string()),
            pid: None,
        };
        assert_eq!(
            lookup_epic_game_name(&win, None, &[installed]).as_deref(),
            Some("Rocket League")
        );
    }

    #[test]
    fn builtin_dictionary_matches_major_launchers_and_games() {
        let cases: &[(&str, Option<&str>, Option<&str>, &str)] = &[
            // Riot
            ("VALORANT-Win64-Shipping.exe", None, None, "VALORANT"),
            ("VALORANT", None, None, "VALORANT"),
            ("League of Legends.exe", None, None, "League of Legends"),
            ("LeagueClientUx", None, None, "League of Legends"),
            ("2XKO.exe", None, None, "2XKO"),
            // Battle.net
            ("Overwatch.exe", None, None, "Overwatch 2"),
            ("Wow.exe", None, None, "World of Warcraft"),
            ("WowClassic", None, None, "World of Warcraft"),
            ("Diablo IV.exe", None, None, "Diablo IV"),
            ("Hearthstone", None, None, "Hearthstone"),
            ("cod.exe", None, None, "Call of Duty"),
            ("BlackOps6.exe", None, None, "Call of Duty"),
            // EA
            ("r5apex.exe", None, None, "Apex Legends"),
            ("r5apex_dx12.EXE", None, None, "Apex Legends"),
            ("FC25.exe", None, None, "EA SPORTS FC 25"),
            ("FC24.exe", None, None, "EA SPORTS FC 24"),
            ("bf2042.exe", None, None, "Battlefield 2042"),
            ("TS4_x64.exe", None, None, "The Sims 4"),
            // Ubisoft
            ("RainbowSix.exe", None, None, "Rainbow Six Siege"),
            ("RainbowSix_Vulkan", None, None, "Rainbow Six Siege"),
            ("RainbowSix_DX11.exe", None, None, "Rainbow Six Siege"),
            ("ACMirage.exe", None, None, "Assassin's Creed Mirage"),
            ("Trackmania.exe", None, None, "Trackmania"),
            // Epic / Standalone
            ("FortniteClient-Win64-Shipping.exe", None, None, "Fortnite"),
            ("RocketLeague.exe", None, None, "Rocket League"),
            ("GenshinImpact.exe", None, None, "Genshin Impact"),
            ("Minecraft.exe", None, None, "Minecraft"),
            ("javaw.exe", Some("Minecraft 1.21.4 - Singleplayer"), None, "Minecraft"),
            ("java", Some("Minecraft* 1.20.1"), None, "Minecraft"),
            ("RobloxPlayerBeta.exe", None, None, "Roblox"),
            ("EscapeFromTarkov.exe", None, None, "Escape from Tarkov"),
            ("StarCitizen.exe", None, None, "Star Citizen"),
            // exe_stem takes effect even when window class is generic
            ("UnrealWindow", None, Some("FortniteClient-Win64-Shipping.exe"), "Fortnite"),
        ];

        for (class, title, exe_stem, expected) in cases {
            let win = ActiveWindow {
                class: Some((*class).to_string()),
                title: title.map(ToOwned::to_owned),
                pid: None,
            };
            assert_eq!(
                lookup_builtin_game_name(&win, *exe_stem).as_deref(),
                Some(*expected),
                "class={class:?} title={title:?} exe={exe_stem:?}"
            );
        }

        // java without Minecraft title should not match Minecraft
        let non_mc_java = ActiveWindow {
            class: Some("java".to_string()),
            title: Some("IntelliJ IDEA".to_string()),
            pid: None,
        };
        assert_eq!(lookup_builtin_game_name(&non_mc_java, None), None);
    }

    #[test]
    fn custom_alias_matches_class_exe_stem_and_title_case_insensitively() {
        let rules = vec![
            GameAliasRule {
                pattern: "mycustom.exe".to_string(),
                display_name: "My Custom Game".to_string(),
            },
            GameAliasRule {
                pattern: "Special Title".to_string(),
                display_name: "Renamed Title".to_string(),
            },
            GameAliasRule {
                pattern: "bin_stem".to_string(),
                display_name: "Stem Match".to_string(),
            },
        ];

        let win_class = ActiveWindow {
            class: Some("MyCustom.EXE".to_string()),
            title: None,
            pid: None,
        };
        assert_eq!(
            match_custom_alias(&win_class, None, &rules).as_deref(),
            Some("My Custom Game")
        );

        let win_title = ActiveWindow {
            class: Some("GenericWindow".to_string()),
            title: Some("Playing special title now".to_string()),
            pid: None,
        };
        assert_eq!(
            match_custom_alias(&win_title, None, &rules).as_deref(),
            Some("Renamed Title")
        );

        let win_exe = ActiveWindow {
            class: Some("Other".to_string()),
            title: None,
            pid: None,
        };
        assert_eq!(
            match_custom_alias(&win_exe, Some("my_bin_stem_64.exe"), &rules).as_deref(),
            Some("Stem Match")
        );
    }
}
