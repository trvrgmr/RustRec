use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
const MAX_PARENT_TRAVERSAL: usize = 8;

/// Pencere sınıfından (`steam_app_<id>`) Steam App ID çıkarır.
pub fn extract_steam_app_id_from_class(class: &str) -> Option<u32> {
    let lower = class.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("steam_app_")?;
    let id = rest.parse::<u32>().ok()?;
    (id > 0).then_some(id)
}

/// `/proc/<pid>/environ` içeriğinden Steam App ID değerini okur.
pub fn parse_steam_app_id_from_environ(bytes: &[u8]) -> Option<u32> {
    const KEYS: [&str; 3] = ["SteamAppId=", "SteamGameId=", "STEAM_COMPAT_APP_ID="];

    for entry in bytes.split(|&b| b == 0) {
        let Ok(text) = std::str::from_utf8(entry) else {
            continue;
        };
        for key in KEYS {
            if let Some(val) = text.strip_prefix(key) {
                if let Ok(id) = val.trim().parse::<u32>() {
                    if id > 0 {
                        return Some(id);
                    }
                }
            }
        }
    }
    None
}

/// `/proc/<pid>/stat` içeriğinden üst süreç kimliğini (`ppid`) ayrıştırır.
/// Süreç adı boşluk veya parantez içerebileceğinden son `')'` karakterinden sonra okur.
pub fn parse_ppid_from_proc_stat(stat: &str) -> Option<u32> {
    let after_comm = stat.rsplit_once(')')?.1;
    let ppid_str = after_comm.split_whitespace().nth(1)?;
    let ppid = ppid_str.parse::<u32>().ok()?;
    (ppid > 0).then_some(ppid)
}

/// Verilen PID'den başlayıp Steam App ID arar.
/// Linux'ta `/proc/<pid>/environ` üst süreç taraması, Windows'ta exe yolu -> Steam manifest eşleşmesi kullanılır.
#[cfg(unix)]
pub fn find_steam_app_id_for_pid(pid: u32) -> Option<u32> {
    let mut current = pid;
    let mut visited = HashSet::new();

    for _ in 0..MAX_PARENT_TRAVERSAL {
        if current <= 1 || !visited.insert(current) {
            break;
        }

        let environ_path = format!("/proc/{current}/environ");
        if let Ok(bytes) = fs::read(&environ_path) {
            if let Some(id) = parse_steam_app_id_from_environ(&bytes) {
                return Some(id);
            }
        }

        let stat_path = format!("/proc/{current}/stat");
        let Ok(stat) = fs::read_to_string(&stat_path) else {
            break;
        };
        let Some(ppid) = parse_ppid_from_proc_stat(&stat) else {
            break;
        };
        current = ppid;
    }

    None
}

#[cfg(windows)]
pub fn find_steam_app_id_for_pid(pid: u32) -> Option<u32> {
    let exe_path = crate::windows::query_process_exe_path(pid)?;
    let exe_norm = exe_path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    let roots = default_steam_roots();
    for lib in collect_steam_libraries(&roots) {
        let steamapps = lib.join("steamapps");
        let Ok(entries) = fs::read_dir(&steamapps) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.starts_with("appmanifest_") || !name_str.ends_with(".acf") {
                continue;
            }
            let Ok(content) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let Some(installdir) = parse_vdf_key_values(&content, "installdir")
                .into_iter()
                .next()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let game_dir = steamapps.join("common").join(&installdir);
            let game_norm = game_dir
                .to_string_lossy()
                .replace('/', "\\")
                .to_ascii_lowercase();
            let prefix = if game_norm.ends_with('\\') {
                game_norm
            } else {
                format!("{game_norm}\\")
            };
            if exe_norm.starts_with(&prefix) {
                if let Some(id_str) = parse_vdf_key_values(&content, "appid").into_iter().next() {
                    if let Ok(id) = id_str.trim().parse::<u32>() {
                        if id > 0 {
                            return Some(id);
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(not(any(unix, windows)))]
pub fn find_steam_app_id_for_pid(_pid: u32) -> Option<u32> {
    None
}

fn parse_vdf_key_values(content: &str, target_key: &str) -> Vec<String> {
    let mut results = Vec::new();

    for line in content.lines() {
        let mut tokens = Vec::new();
        let mut chars = line.chars().peekable();

        while let Some(ch) = chars.next() {
            if ch == '"' {
                let mut val = String::new();
                while let Some(inner) = chars.next() {
                    if inner == '\\' {
                        if let Some(escaped) = chars.next() {
                            val.push(escaped);
                        }
                    } else if inner == '"' {
                        break;
                    } else {
                        val.push(inner);
                    }
                }
                tokens.push(val);
            }
        }

        if tokens.len() >= 2 && tokens[0].eq_ignore_ascii_case(target_key) {
            results.push(tokens[1].clone());
        }
    }

    results
}

/// Steam `libraryfolders.vdf` dosyasından tüm kütüphane yollarını okur.
pub fn parse_library_folders_vdf(content: &str) -> Vec<PathBuf> {
    parse_vdf_key_values(content, "path")
        .into_iter()
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Steam `appmanifest_<id>.acf` dosyasından oyun adını okur.
pub fn parse_appmanifest_name(content: &str) -> Option<String> {
    parse_vdf_key_values(content, "name")
        .into_iter()
        .map(|s| s.trim().to_string())
        .find(|s| !s.is_empty())
}

#[cfg(unix)]
pub fn default_steam_roots() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    vec![
        home.join(".local/share/Steam"),
        home.join(".steam/steam"),
        home.join(".steam/root"),
        home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
    ]
}

#[cfg(windows)]
pub fn default_steam_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(path) = read_windows_steam_path() {
        roots.push(path);
    }
    roots.push(PathBuf::from(r"C:\Program Files (x86)\Steam"));
    roots.push(PathBuf::from(r"C:\Program Files\Steam"));
    roots
}

#[cfg(windows)]
fn read_windows_steam_path() -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

    let subkey: Vec<u16> = "Software\\Valve\\Steam\0".encode_utf16().collect();
    let value: Vec<u16> = "SteamPath\0".encode_utf16().collect();
    let mut buf = vec![0u16; 512];
    let mut byte_len = (buf.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut byte_len,
        )
    };
    if status != ERROR_SUCCESS || byte_len < 2 {
        return None;
    }
    let char_len = (byte_len as usize / 2).saturating_sub(1);
    let raw = String::from_utf16_lossy(&buf[..char_len]).trim().to_string();
    (!raw.is_empty()).then(|| PathBuf::from(raw.replace('/', "\\")))
}

#[cfg(not(any(unix, windows)))]
pub fn default_steam_roots() -> Vec<PathBuf> {
    Vec::new()
}

fn collect_steam_libraries(steam_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut libraries = Vec::new();
    let mut seen = HashSet::new();

    for root in steam_roots {
        if !root.exists() {
            continue;
        }
        let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        if !seen.insert(canonical_root.clone()) {
            continue;
        }
        libraries.push(canonical_root.clone());

        let vdf_path = canonical_root.join("steamapps").join("libraryfolders.vdf");
        if let Ok(vdf) = fs::read_to_string(vdf_path) {
            for lib in parse_library_folders_vdf(&vdf) {
                if !lib.exists() {
                    continue;
                }
                let canonical_lib = fs::canonicalize(&lib).unwrap_or(lib);
                if seen.insert(canonical_lib.clone()) {
                    libraries.push(canonical_lib);
                }
            }
        }
    }
    libraries
}

/// Verilen Steam kökleri ve içlerindeki `libraryfolders.vdf` kütüphanelerinde
/// `steamapps/appmanifest_<app_id>.acf` dosyasını arayarak çevrimdışı oyun adını çözer.
pub fn lookup_steam_game_name_in_roots(app_id: u32, steam_roots: &[PathBuf]) -> Option<String> {
    let libraries = collect_steam_libraries(steam_roots);

    let manifest_name = format!("appmanifest_{app_id}.acf");
    for lib in libraries {
        let manifest_path = Path::new(&lib).join("steamapps").join(&manifest_name);
        if let Ok(content) = fs::read_to_string(manifest_path) {
            if let Some(name) = parse_appmanifest_name(&content) {
                return Some(name);
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn extract_steam_app_id_from_class_cases() {
        assert_eq!(extract_steam_app_id_from_class("steam_app_730"), Some(730));
        assert_eq!(extract_steam_app_id_from_class("STEAM_APP_1091500"), Some(1091500));
        assert_eq!(extract_steam_app_id_from_class("steam_app_0"), None);
        assert_eq!(extract_steam_app_id_from_class("firefox"), None);
    }

    #[test]
    fn parse_steam_app_id_from_environ_skips_zero() {
        let bytes = b"PATH=/usr/bin\0SteamAppId=0\0SteamGameId=1245620\0HOME=/home/user\0";
        assert_eq!(parse_steam_app_id_from_environ(bytes), Some(1245620));
        assert_eq!(
            parse_steam_app_id_from_environ(b"STEAM_COMPAT_APP_ID=730\0"),
            Some(730)
        );
        assert_eq!(parse_steam_app_id_from_environ(b"SteamAppId=0\0"), None);
    }

    #[test]
    fn parse_ppid_handles_spaces_and_parens_in_comm() {
        let stat = "4242 (My (Weird) Game) S 1234 4242 4242 0 -1 4194304";
        assert_eq!(parse_ppid_from_proc_stat(stat), Some(1234));
    }

    #[test]
    fn lookup_steam_game_name_across_multiple_libraries() {
        let primary = TempDir::new().unwrap();
        let secondary = TempDir::new().unwrap();

        let primary_apps = primary.path().join("steamapps");
        let secondary_apps = secondary.path().join("steamapps");
        fs::create_dir_all(&primary_apps).unwrap();
        fs::create_dir_all(&secondary_apps).unwrap();

        let vdf = format!(
            r#""libraryfolders"
{{
    "0"
    {{
        "path" "{}"
    }}
    "1"
    {{
        "path" "{}"
    }}
}}"#,
            primary.path().display(),
            secondary.path().display()
        );
        fs::write(primary_apps.join("libraryfolders.vdf"), vdf).unwrap();

        fs::write(
            secondary_apps.join("appmanifest_1245620.acf"),
            r#""AppState"
{
    "appid" "1245620"
    "name"  "ELDEN RING"
}"#,
        )
        .unwrap();

        let found = lookup_steam_game_name_in_roots(1245620, &[primary.path().to_path_buf()]);
        assert_eq!(found.as_deref(), Some("ELDEN RING"));
        assert_eq!(
            lookup_steam_game_name_in_roots(999999, &[primary.path().to_path_buf()]),
            None
        );
    }
}
