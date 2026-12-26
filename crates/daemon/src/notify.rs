#[cfg(unix)]
use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

#[cfg(unix)]
use zbus::zvariant::Value;

/// Verilen ses dosyası uzantısına göre tercih edilen yerel ses oynatıcı komut adaylarını döndürür.
pub fn select_sound_player_candidates(path: &Path) -> Vec<(&'static str, Vec<String>)> {
    let path_str = path.to_string_lossy().into_owned();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let ffplay_args = vec![
        "-nodisp".to_string(),
        "-vn".to_string(),
        "-autoexit".to_string(),
        "-loglevel".to_string(),
        "quiet".to_string(),
        path_str.clone(),
    ];
    let mpv_args = vec![
        "--no-video".to_string(),
        "--really-quiet".to_string(),
        "--no-config".to_string(),
        "--".to_string(),
        path_str.clone(),
    ];

    match ext.as_str() {
        "mp3" | "m4a" | "aac" | "opus" | "webm" => vec![
            ("ffplay", ffplay_args),
            ("mpv", mpv_args),
            ("pw-play", vec![path_str.clone()]),
            ("paplay", vec![path_str]),
        ],
        "wav" => vec![
            ("pw-play", vec![path_str.clone()]),
            ("paplay", vec![path_str.clone()]),
            ("ffplay", ffplay_args),
            ("mpv", mpv_args),
            ("aplay", vec!["-q".to_string(), path_str]),
        ],
        _ => vec![
            ("pw-play", vec![path_str.clone()]),
            ("paplay", vec![path_str]),
            ("ffplay", ffplay_args),
            ("mpv", mpv_args),
        ],
    }
}

/// Bildirim sesini senkron olarak oynatır; dosya yoksa veya hiçbir oynatıcı başarılı olamazsa `Err` döndürür.
pub fn play_notification_sound(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err(format!("Bildirim ses dosyası bulunamadı: {}", path.display()));
    }

    #[cfg(windows)]
    {
        let is_wav = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"));
        if is_wav {
            use windows_sys::Win32::Media::Audio::{
                PlaySoundW, SND_FILENAME, SND_NODEFAULT, SND_SYNC,
            };
            let wide: Vec<u16> = path
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let ok = unsafe {
                PlaySoundW(
                    wide.as_ptr(),
                    std::ptr::null_mut(),
                    SND_FILENAME | SND_SYNC | SND_NODEFAULT,
                )
            };
            if ok != 0 {
                return Ok(());
            }
        }
    }

    let candidates = select_sound_player_candidates(path);
    let mut errors = Vec::new();

    for (bin, args) in candidates {
        let resolved = rustrec_core::resolve_bundled_binary(bin);
        let mut cmd = Command::new(&resolved);
        rustrec_core::configure_background_command(&mut cmd);
        match cmd
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => {
                errors.push(format!("{bin} çıkış kodu {:?}", status.code()));
            }
            Err(err) => {
                errors.push(format!("{bin}: {err}"));
            }
        }
    }

    Err(format!(
        "Hiçbir ses oynatıcı başarılı olamadı ({}): {}",
        path.display(),
        errors.join("; ")
    ))
}

/// Bildirim sesini daemon veya arayüz iş parçacığını bloklamadan arka planda çalar.
pub fn spawn_notification_sound(path: &Path) {
    let owned = path.to_path_buf();
    thread::spawn(move || {
        if let Err(err) = play_notification_sound(&owned) {
            tracing::warn!(path = %owned.display(), error = %err, "Bildirim sesi çalınamadı");
        }
    });
}

/// `org.freedesktop.Notifications` üzerinden yerel masaüstü bildirimi gönderir.
/// Tokio runtime içinde bloklama veya nested-runtime paniği oluşturmaz.
pub fn send_notification(summary: &str, body: &str, icon: Option<&str>) {
    dispatch_notification(summary, body, icon, false);
}

/// Klip/tekrar kaydedildiğinde masaüstü bildirimi gönderir ve geçerli bir özel ses dosyası varsa oynatır.
pub fn send_clip_saved_notification(
    summary: &str,
    body: &str,
    icon: Option<&str>,
    sound_path: Option<&Path>,
) {
    let valid_sound = match sound_path {
        Some(p) if p.is_file() => Some(p),
        Some(p) => {
            tracing::warn!(
                path = %p.display(),
                "Özel bildirim ses dosyası bulunamadı, varsayılan masaüstü bildirimi kullanılıyor"
            );
            None
        }
        None => None,
    };
    let suppress_sound = valid_sound.is_some();

    dispatch_notification(summary, body, icon, suppress_sound);

    if let Some(path) = valid_sound {
        spawn_notification_sound(path);
    }
}

#[cfg(unix)]
fn dispatch_notification(summary: &str, body: &str, icon: Option<&str>, suppress_sound: bool) {
    let summary = summary.to_string();
    let body = body.to_string();
    let app_icon = icon.unwrap_or("video-x-generic").to_string();

    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            send_notification_async(&summary, &body, &app_icon, suppress_sound).await;
        });
    } else {
        thread::spawn(move || {
            let conn = match zbus::blocking::Connection::session() {
                Ok(c) => c,
                Err(err) => {
                    tracing::debug!(error = %err, "D-Bus oturum bağlantısı açılamadı (bildirim atlandı)");
                    return;
                }
            };
            let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
            if suppress_sound {
                hints.insert("suppress-sound", Value::Bool(true));
            }
            let actions: Vec<&str> = Vec::new();
            if let Err(err) = conn.call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &(
                    "RustRec",
                    0u32,
                    app_icon.as_str(),
                    summary.as_str(),
                    body.as_str(),
                    actions,
                    hints,
                    4000i32,
                ),
            ) {
                tracing::debug!(error = %err, "Masaüstü bildirimi gönderilemedi");
            }
        });
    }
}

#[cfg(windows)]
fn dispatch_notification(summary: &str, body: &str, _icon: Option<&str>, suppress_sound: bool) {
    crate::tray_windows::show_balloon_notification(summary, body, suppress_sound);
}

#[cfg(not(any(unix, windows)))]
fn dispatch_notification(_summary: &str, _body: &str, _icon: Option<&str>, _suppress_sound: bool) {}

#[cfg(unix)]
async fn send_notification_async(
    summary: &str,
    body: &str,
    app_icon: &str,
    suppress_sound: bool,
) {
    let conn = match zbus::Connection::session().await {
        Ok(c) => c,
        Err(err) => {
            tracing::debug!(error = %err, "D-Bus oturum bağlantısı açılamadı (bildirim atlandı)");
            return;
        }
    };

    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    if suppress_sound {
        hints.insert("suppress-sound", Value::Bool(true));
    }
    let actions: Vec<&str> = Vec::new();
    let result = conn
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &("RustRec", 0u32, app_icon, summary, body, actions, hints, 4000i32),
        )
        .await;

    if let Err(err) = result {
        tracing::debug!(error = %err, "Masaüstü bildirimi gönderilemedi");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn select_sound_player_candidates_prefers_ffmpeg_and_mpv_for_compressed_formats() {
        for ext in ["mp3", "MP3", "m4a", "aac", "opus", "webm"] {
            let path = PathBuf::from(format!("/tmp/chime.{ext}"));
            let candidates = select_sound_player_candidates(&path);
            let bins: Vec<&str> = candidates.iter().map(|(b, _)| *b).collect();
            assert_eq!(bins, vec!["ffplay", "mpv", "pw-play", "paplay"], "ext={ext}");
            assert!(candidates[0].1.contains(&path.to_string_lossy().into_owned()));
            assert!(candidates[1].1.contains(&path.to_string_lossy().into_owned()));
        }
    }

    #[test]
    fn select_sound_player_candidates_prefers_pipewire_pulse_for_wav_and_ogg_flac() {
        let wav_path = PathBuf::from("/tmp/chime.wav");
        let wav_bins: Vec<&str> = select_sound_player_candidates(&wav_path)
            .iter()
            .map(|(b, _)| *b)
            .collect();
        assert_eq!(
            wav_bins,
            vec!["pw-play", "paplay", "ffplay", "mpv", "aplay"]
        );

        for ext in ["ogg", "oga", "flac", "bin"] {
            let path = PathBuf::from(format!("/tmp/chime.{ext}"));
            let candidates = select_sound_player_candidates(&path);
            let bins: Vec<&str> = candidates.iter().map(|(b, _)| *b).collect();
            assert_eq!(
                bins,
                vec!["pw-play", "paplay", "ffplay", "mpv"],
                "ext={ext}"
            );
        }
    }

    #[test]
    fn play_notification_sound_returns_error_when_file_is_missing() {
        let missing = Path::new("/tmp/rustrec-definitely-missing-sound-file-12345.wav");
        let err = play_notification_sound(missing).unwrap_err();
        assert!(err.contains("bulunamadı"), "unexpected err: {err}");
    }
}
