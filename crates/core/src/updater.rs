use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use flate2::read::DeflateDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::UpdatesConfig;

pub const UPDATE_MANIFEST_URL: &str =
    "https://github.com/trvrgmr/RustRec/releases/latest/download/update-manifest.json";
pub const RELEASES_PAGE_URL: &str = "https://github.com/trvrgmr/RustRec/releases/latest";
pub const AUTO_CHECK_INTERVAL_SECS: i64 = 86_400;

const MAX_ZIP_ENTRY_BYTES: u64 = 100 * 1024 * 1024;
const EOCD_SIG: u32 = 0x0605_4b50;
const CD_SIG: u32 = 0x0201_4b50;
const LFH_SIG: u32 = 0x0403_4b50;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformUpdateAsset {
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub version: String,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub release_url: Option<String>,
    #[serde(default)]
    pub windows_x64: Option<PlatformUpdateAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHttpsUrl {
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

/// Semver metnini (`v0.1.9`, `0.2.0-beta.1`, `1.0.0+build`) `(major, minor, patch)` olarak ayrıştırır.
pub fn parse_semver(s: &str) -> Option<(u64, u64, u64)> {
    let trimmed = s.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let core = stripped
        .split(['-', '+'])
        .next()
        .unwrap_or(stripped)
        .trim();
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

pub fn should_auto_check(cfg: &UpdatesConfig, now_epoch_secs: i64) -> bool {
    if !cfg.auto_check {
        return false;
    }
    match cfg.last_checked_epoch_secs {
        None => true,
        Some(last) => now_epoch_secs.saturating_sub(last) >= AUTO_CHECK_INTERVAL_SECS,
    }
}

pub fn parse_https_url(url: &str) -> Result<ParsedHttpsUrl, String> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .ok_or_else(|| "Yalnızca HTTPS güncelleme adresleri destekleniyor.".to_string())?;

    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => {
            let auth = &rest[..idx];
            let tail = &rest[idx..];
            let pq = if tail.starts_with('?') {
                format!("/{tail}")
            } else {
                tail.to_string()
            };
            (auth, pq)
        }
        None => (rest, "/".to_string()),
    };

    if authority.is_empty() || authority.contains('@') {
        return Err("Geçersiz güncelleme sunucu adresi.".to_string());
    }

    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let end = after_bracket
            .find(']')
            .ok_or_else(|| "Geçersiz IPv6 sunucu adresi.".to_string())?;
        let host_part = &after_bracket[..end];
        let rem = &after_bracket[end + 1..];
        let port = if rem.is_empty() {
            443
        } else if let Some(p) = rem.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| "Geçersiz port numarası.".to_string())?
        } else {
            return Err("Geçersiz sunucu adresi biçimi.".to_string());
        };
        (host_part.to_string(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| "Geçersiz port numarası.".to_string())?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), 443)
    };

    if host.is_empty() {
        return Err("Güncelleme sunucu adı boş.".to_string());
    }

    Ok(ParsedHttpsUrl {
        host,
        port,
        path_and_query,
    })
}

pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), String> {
    let expected = expected_hex.trim();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Manifest içindeki SHA-256 değeri geçersiz.".to_string());
    }

    let mut file = File::open(path).map_err(|e| format!("Dosya açılamadı: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Dosya okunamadı: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected) {
        return Err("İndirilen dosyanın SHA-256 doğrulaması başarısız oldu.".to_string());
    }
    Ok(())
}

fn read_u16_le(data: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = data.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn validate_zip_entry_basename(raw_name: &str) -> Result<Option<String>, String> {
    if raw_name.contains('\0')
        || raw_name.starts_with('/')
        || raw_name.starts_with('\\')
        || raw_name.contains(':')
    {
        return Err(format!("ZIP içinde güvensiz dosya yolu: {raw_name}"));
    }
    for part in raw_name.split(['/', '\\']) {
        if part == ".." {
            return Err(format!("ZIP içinde dizin dışına çıkış tespit edildi: {raw_name}"));
        }
    }
    if raw_name.ends_with('/') || raw_name.ends_with('\\') {
        return Ok(None);
    }
    let base = raw_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw_name)
        .trim();
    if base.is_empty() {
        Ok(None)
    } else {
        Ok(Some(base.to_string()))
    }
}

/// Saf Rust ZIP okuyucu: yalnızca `rustrec.exe` ve `rustrec-gui.exe` ikililerini
/// `<dest_dir>/rustrec.exe.new` ve `<dest_dir>/<gui_exe_name>.new` olarak çıkarır,
/// CRC-32 ve açılmış boyutu doğrular.
pub fn extract_update_binaries_from_zip(
    zip_path: &Path,
    dest_dir: &Path,
    gui_exe_name: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let data = fs::read(zip_path).map_err(|e| format!("Güncelleme paketi okunamadı: {e}"))?;
    if data.len() < 22 {
        return Err("Güncelleme paketi geçersiz veya eksik.".to_string());
    }

    let search_start = data.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (search_start..=data.len() - 22).rev() {
        if read_u32_le(&data, pos) == Some(EOCD_SIG) {
            eocd_pos = Some(pos);
            break;
        }
    }
    let eocd_pos = eocd_pos.ok_or_else(|| "ZIP son kaydı (EOCD) bulunamadı.".to_string())?;
    let entry_count = read_u16_le(&data, eocd_pos + 10)
        .ok_or_else(|| "ZIP kayıt sayısı okunamadı.".to_string())? as usize;
    let cd_offset = read_u32_le(&data, eocd_pos + 16)
        .ok_or_else(|| "ZIP dizin konumu okunamadı.".to_string())? as usize;

    let daemon_out = dest_dir.join("rustrec.exe.new");
    let gui_out = dest_dir.join(format!("{gui_exe_name}.new"));
    let mut got_daemon = false;
    let mut got_gui = false;

    let mut pos = cd_offset;
    for _ in 0..entry_count {
        if read_u32_le(&data, pos) != Some(CD_SIG) {
            return Err("ZIP merkezi dizin kaydı bozuk.".to_string());
        }
        let method =
            read_u16_le(&data, pos + 10).ok_or_else(|| "ZIP sıkıştırma yöntemi eksik.".to_string())?;
        let expected_crc =
            read_u32_le(&data, pos + 16).ok_or_else(|| "ZIP CRC alanı eksik.".to_string())?;
        let compressed_size = read_u32_le(&data, pos + 20)
            .ok_or_else(|| "ZIP sıkıştırılmış boyut eksik.".to_string())? as usize;
        let uncompressed_size = read_u32_le(&data, pos + 24)
            .ok_or_else(|| "ZIP açılmış boyut eksik.".to_string())? as u64;
        let name_len =
            read_u16_le(&data, pos + 28).ok_or_else(|| "ZIP dosya adı uzunluğu eksik.".to_string())?
                as usize;
        let extra_len =
            read_u16_le(&data, pos + 30).ok_or_else(|| "ZIP ek alan uzunluğu eksik.".to_string())?
                as usize;
        let comment_len =
            read_u16_le(&data, pos + 32).ok_or_else(|| "ZIP yorum uzunluğu eksik.".to_string())?
                as usize;
        let local_offset = read_u32_le(&data, pos + 42)
            .ok_or_else(|| "ZIP yerel başlık konumu eksik.".to_string())? as usize;

        let name_bytes = data
            .get(pos + 46..pos + 46 + name_len)
            .ok_or_else(|| "ZIP dosya adı sınır dışı.".to_string())?;
        let entry_name = std::str::from_utf8(name_bytes)
            .map_err(|_| "ZIP dosya adı geçerli UTF-8 değil.".to_string())?;
        pos = pos
            .checked_add(46 + name_len + extra_len + comment_len)
            .ok_or_else(|| "ZIP dizin konumu taştı.".to_string())?;

        let Some(base_name) = validate_zip_entry_basename(entry_name)? else {
            continue;
        };

        let target_out = if base_name.eq_ignore_ascii_case("rustrec.exe") {
            Some((&daemon_out, true))
        } else if base_name.eq_ignore_ascii_case("rustrec-gui.exe") {
            Some((&gui_out, false))
        } else {
            None
        };

        let Some((out_path, is_daemon)) = target_out else {
            continue;
        };

        if uncompressed_size > MAX_ZIP_ENTRY_BYTES {
            return Err(format!("ZIP içindeki {base_name} dosyası beklenenden büyük."));
        }

        if read_u32_le(&data, local_offset) != Some(LFH_SIG) {
            return Err(format!("ZIP yerel başlığı bozuk: {base_name}"));
        }
        let local_name_len = read_u16_le(&data, local_offset + 26)
            .ok_or_else(|| "ZIP yerel ad uzunluğu eksik.".to_string())? as usize;
        let local_extra_len = read_u16_le(&data, local_offset + 28)
            .ok_or_else(|| "ZIP yerel ek alan uzunluğu eksik.".to_string())? as usize;
        let data_start = local_offset
            .checked_add(30 + local_name_len + local_extra_len)
            .ok_or_else(|| "ZIP veri başlangıcı taştı.".to_string())?;
        let data_end = data_start
            .checked_add(compressed_size)
            .ok_or_else(|| "ZIP veri bitişi taştı.".to_string())?;
        let raw_payload = data
            .get(data_start..data_end)
            .ok_or_else(|| format!("ZIP verisi eksik: {base_name}"))?;

        let mut output = Vec::with_capacity(uncompressed_size as usize);
        match method {
            0 => output.extend_from_slice(raw_payload),
            8 => {
                let mut decoder = DeflateDecoder::new(raw_payload).take(MAX_ZIP_ENTRY_BYTES + 1);
                decoder
                    .read_to_end(&mut output)
                    .map_err(|e| format!("ZIP açma hatası ({base_name}): {e}"))?;
            }
            other => {
                return Err(format!(
                    "Desteklenmeyen ZIP sıkıştırma yöntemi ({other}): {base_name}"
                ));
            }
        }

        if output.len() as u64 != uncompressed_size {
            return Err(format!("ZIP boyut doğrulaması başarısız: {base_name}"));
        }
        let actual_crc = crc32fast::hash(&output);
        if actual_crc != expected_crc {
            return Err(format!("ZIP CRC-32 doğrulaması başarısız: {base_name}"));
        }

        fs::create_dir_all(dest_dir)
            .map_err(|e| format!("Hedef klasör oluşturulamadı: {e}"))?;
        let mut out_file =
            File::create(out_path).map_err(|e| format!("Geçici dosya oluşturulamadı: {e}"))?;
        out_file
            .write_all(&output)
            .map_err(|e| format!("Geçici dosya yazılamadı: {e}"))?;
        out_file
            .sync_all()
            .map_err(|e| format!("Geçici dosya diske aktarılamadı: {e}"))?;

        if is_daemon {
            got_daemon = true;
        } else {
            got_gui = true;
        }
    }

    if !got_daemon || !got_gui {
        let _ = fs::remove_file(&daemon_out);
        let _ = fs::remove_file(&gui_out);
        return Err("Güncelleme paketinde rustrec.exe veya rustrec-gui.exe eksik.".to_string());
    }

    Ok((daemon_out, gui_out))
}

fn backup_path_for(target: &Path) -> PathBuf {
    let mut name: OsString = target.file_name().unwrap_or_default().to_os_string();
    name.push(".old");
    target.with_file_name(name)
}

/// Her `(yeni_dosya, hedef_dosya)` çiftini `.old` yedeği alarak atomik değiştirir.
/// Herhangi bir adımda hata olursa daha önce değiştirilen tüm dosyaları geri alır.
pub fn swap_binaries_with_rollback(pairs: &[(PathBuf, PathBuf)]) -> Result<(), String> {
    for (new_path, _) in pairs {
        if !new_path.is_file() {
            return Err(format!(
                "Yeni güncelleme dosyası bulunamadı: {}",
                new_path.display()
            ));
        }
    }

    let mut backed_up: Vec<(PathBuf, Option<PathBuf>)> = Vec::with_capacity(pairs.len());

    for (new_path, target_path) in pairs {
        let backup_opt = if target_path.exists() {
            let old_path = backup_path_for(target_path);
            let _ = fs::remove_file(&old_path);
            if let Err(err) = fs::rename(target_path, &old_path) {
                rollback_swaps(&backed_up);
                return Err(format!(
                    "Eski dosya yeniden adlandırılamadı ({}): {err}",
                    target_path.display()
                ));
            }
            Some(old_path)
        } else {
            None
        };

        if let Err(err) = fs::rename(new_path, target_path) {
            if let Some(ref old_path) = backup_opt {
                let _ = fs::rename(old_path, target_path);
            }
            rollback_swaps(&backed_up);
            return Err(format!(
                "Yeni dosya yerleştirilemedi ({}): {err}",
                target_path.display()
            ));
        }

        backed_up.push((target_path.clone(), backup_opt));
    }

    Ok(())
}

fn rollback_swaps(swapped: &[(PathBuf, Option<PathBuf>)]) {
    for (target_path, backup_opt) in swapped.iter().rev() {
        let _ = fs::remove_file(target_path);
        if let Some(old_path) = backup_opt {
            let _ = fs::rename(old_path, target_path);
        }
    }
}

/// Önceki güncellemeden kalan geçici dosyaları sessizce temizler.
pub fn cleanup_old_update_files(install_dir: &Path) {
    let Ok(entries) = fs::read_dir(install_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.ends_with(".exe.old")
            || name.ends_with(".exe.new")
            || name == "rustrec-update.zip.tmp"
            || name == ".rustrec-write-test.tmp"
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use tempfile::TempDir;

    fn build_test_zip(entries: &[(&str, &[u8], u16, bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for &(name, raw, method, corrupt_crc) in entries {
            let payload = if method == 8 {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(raw).unwrap();
                enc.finish().unwrap()
            } else {
                raw.to_vec()
            };
            let mut crc = crc32fast::hash(raw);
            if corrupt_crc {
                crc ^= 0xffff_ffff;
            }
            let local_offset = out.len() as u32;
            let name_bytes = name.as_bytes();

            // Local file header
            out.extend_from_slice(&LFH_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&payload);

            // Central directory header
            cd.extend_from_slice(&CD_SIG.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);

        // End of central directory
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn semver_comparison_cases() {
        assert_eq!(parse_semver("0.1.8"), Some((0, 1, 8)));
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("V2.0.1-rc.1+abc"), Some((2, 0, 1)));
        assert_eq!(parse_semver("invalid"), None);
        assert_eq!(parse_semver("1.2"), None);
        assert!(is_newer_version("0.1.8", "v0.1.9"));
        assert!(is_newer_version("0.1.9", "0.2.0"));
        assert!(!is_newer_version("0.1.9", "0.1.9"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
    }

    #[test]
    fn should_auto_check_respects_flag_and_24h_window() {
        let mut cfg = UpdatesConfig::default();
        assert!(should_auto_check(&cfg, 1_000));

        cfg.last_checked_epoch_secs = Some(1_000);
        assert!(!should_auto_check(&cfg, 1_000 + AUTO_CHECK_INTERVAL_SECS - 1));
        assert!(should_auto_check(&cfg, 1_000 + AUTO_CHECK_INTERVAL_SECS));

        cfg.auto_check = false;
        assert!(!should_auto_check(&cfg, 1_000 + AUTO_CHECK_INTERVAL_SECS * 10));
    }

    #[test]
    fn parse_https_url_accepts_https_and_rejects_http() {
        let parsed = parse_https_url(UPDATE_MANIFEST_URL).unwrap();
        assert_eq!(parsed.host, "github.com");
        assert_eq!(parsed.port, 443);
        assert_eq!(
            parsed.path_and_query,
            "/trvrgmr/RustRec/releases/latest/download/update-manifest.json"
        );

        let with_port = parse_https_url("https://example.com:8443/a/b?x=1").unwrap();
        assert_eq!(with_port.host, "example.com");
        assert_eq!(with_port.port, 8443);
        assert_eq!(with_port.path_and_query, "/a/b?x=1");

        assert!(parse_https_url("http://github.com/a").is_err());
        assert!(parse_https_url("https://user@github.com/a").is_err());
    }

    #[test]
    fn verify_sha256_accepts_match_and_rejects_mismatch() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("sample.bin");
        fs::write(&path, b"rustrec-update-check").unwrap();
        let expected = hex::encode(Sha256::digest(b"rustrec-update-check"));

        assert!(verify_file_sha256(&path, &expected).is_ok());
        assert!(verify_file_sha256(&path, &expected.to_ascii_uppercase()).is_ok());
        assert!(verify_file_sha256(&path, &"0".repeat(64)).is_err());
        assert!(verify_file_sha256(&path, "short").is_err());
    }

    #[test]
    fn extract_zip_handles_stored_and_deflated_entries_and_checks_crc() {
        let temp = TempDir::new().unwrap();
        let zip_path = temp.path().join("update.zip");
        let dest = temp.path().join("out");

        let zip_bytes = build_test_zip(&[
            ("nested/rustrec.exe", b"DAEMON-STORED-BYTES", 0, false),
            ("rustrec-gui.exe", b"GUI-DEFLATED-BYTES-GUI-DEFLATED-BYTES", 8, false),
            ("README.txt", b"ignored", 0, false),
        ]);
        fs::write(&zip_path, zip_bytes).unwrap();
        let (daemon_new, gui_new) =
            extract_update_binaries_from_zip(&zip_path, &dest, "MyRustRec.exe").unwrap();
        assert_eq!(fs::read(&daemon_new).unwrap(), b"DAEMON-STORED-BYTES");
        assert_eq!(
            gui_new.file_name().and_then(|n| n.to_str()),
            Some("MyRustRec.exe.new")
        );
        assert_eq!(
            fs::read(&gui_new).unwrap(),
            b"GUI-DEFLATED-BYTES-GUI-DEFLATED-BYTES"
        );

        // Bozuk CRC reddedilmeli
        let bad_crc_zip = temp.path().join("bad_crc.zip");
        fs::write(
            &bad_crc_zip,
            build_test_zip(&[
                ("rustrec.exe", b"aaa", 0, true),
                ("rustrec-gui.exe", b"bbb", 0, false),
            ]),
        )
        .unwrap();
        assert!(extract_update_binaries_from_zip(&bad_crc_zip, &dest, "rustrec-gui.exe").is_err());

        // Eksik ikili reddedilmeli
        let missing_zip = temp.path().join("missing.zip");
        fs::write(&missing_zip, build_test_zip(&[("rustrec.exe", b"aaa", 0, false)])).unwrap();
        assert!(extract_update_binaries_from_zip(&missing_zip, &dest, "rustrec-gui.exe").is_err());

        // Dizin dışına çıkış (path traversal) reddedilmeli
        let traversal_zip = temp.path().join("traversal.zip");
        fs::write(
            &traversal_zip,
            build_test_zip(&[("../evil.exe", b"bad", 0, false)]),
        )
        .unwrap();
        assert!(
            extract_update_binaries_from_zip(&traversal_zip, &dest, "rustrec-gui.exe").is_err()
        );
    }

    #[test]
    fn swap_binaries_with_rollback_succeeds_and_rolls_back_on_error() {
        let temp = TempDir::new().unwrap();
        let d_target = temp.path().join("rustrec.exe");
        let g_target = temp.path().join("rustrec-gui.exe");
        let d_new = temp.path().join("rustrec.exe.new");
        let g_new = temp.path().join("rustrec-gui.exe.new");

        fs::write(&d_target, b"old-daemon").unwrap();
        fs::write(&g_target, b"old-gui").unwrap();
        fs::write(&d_new, b"new-daemon").unwrap();

        // İkinci dosya eksik → ilk dosya hiç değiştirilmeden hata döner
        let err = swap_binaries_with_rollback(&[
            (d_new.clone(), d_target.clone()),
            (g_new.clone(), g_target.clone()),
        ]);
        assert!(err.is_err());
        assert_eq!(fs::read(&d_target).unwrap(), b"old-daemon");
        assert_eq!(fs::read(&g_target).unwrap(), b"old-gui");
        assert!(d_new.exists());

        // İkinci hedefin üst klasörü yok → ilk değişiklik geri alınmalı (gerçek rollback)
        fs::write(&g_new, b"new-gui").unwrap();
        let bad_target = temp.path().join("nonexistent-dir").join("rustrec-gui.exe");
        let err2 = swap_binaries_with_rollback(&[
            (d_new.clone(), d_target.clone()),
            (g_new.clone(), bad_target),
        ]);
        assert!(err2.is_err());
        assert_eq!(fs::read(&d_target).unwrap(), b"old-daemon");

        // Gerçek rollback sırasında d_new tüketildi; yeniden yazıp başarılı takası doğrula
        fs::write(&d_new, b"new-daemon").unwrap();
        swap_binaries_with_rollback(&[
            (d_new, d_target.clone()),
            (g_new, g_target.clone()),
        ])
        .unwrap();
        assert_eq!(fs::read(&d_target).unwrap(), b"new-daemon");
        assert_eq!(fs::read(&g_target).unwrap(), b"new-gui");
        assert_eq!(fs::read(temp.path().join("rustrec.exe.old")).unwrap(), b"old-daemon");
        assert_eq!(fs::read(temp.path().join("rustrec-gui.exe.old")).unwrap(), b"old-gui");
    }

    #[test]
    fn cleanup_old_update_files_removes_only_temp_suffixes() {
        let temp = TempDir::new().unwrap();
        let keep_exe = temp.path().join("rustrec-gui.exe");
        let keep_ffmpeg = temp.path().join("ffmpeg.exe");
        let rm_old = temp.path().join("rustrec-gui.exe.old");
        let rm_new = temp.path().join("rustrec.exe.new");
        let rm_zip = temp.path().join("rustrec-update.zip.tmp");
        let rm_test = temp.path().join(".rustrec-write-test.tmp");

        for p in [&keep_exe, &keep_ffmpeg, &rm_old, &rm_new, &rm_zip, &rm_test] {
            fs::write(p, b"x").unwrap();
        }
        cleanup_old_update_files(temp.path());

        assert!(keep_exe.exists());
        assert!(keep_ffmpeg.exists());
        assert!(!rm_old.exists());
        assert!(!rm_new.exists());
        assert!(!rm_zip.exists());
        assert!(!rm_test.exists());
    }
}
