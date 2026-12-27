use std::env;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use futures_util::StreamExt;
use rustrec_core::AppConfig;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;

use crate::hotkeys::parse_hotkey;
use crate::service::DaemonService;

const SHORTCUT_SAVE_CLIP: &str = "save_clip";
const SHORTCUT_TOGGLE_REPLAY: &str = "toggle_replay";
const SHORTCUT_TOGGLE_MIC_MUTE: &str = "toggle_mic_mute";
const SHORTCUT_TOGGLE_MANUAL: &str = "toggle_manual_record";
const PORTAL_APP_ID: &str = "org.local.RustRec";
const SOCKET2_RECONNECT_INITIAL: Duration = Duration::from_secs(1);
const SOCKET2_RECONNECT_MAX: Duration = Duration::from_secs(15);
const CONFIG_RELOAD_DEBOUNCE: Duration = Duration::from_millis(250);

const HYPRLAND_LUA_CLEAR_SCRIPT: &str = "_G.__rustrec_binds = _G.__rustrec_binds or {}\nfor _, b in ipairs(_G.__rustrec_binds) do pcall(function() b:remove() end) end\n_G.__rustrec_binds = {}";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HyprlandBackend {
    LuaEval,
    LegacyKeyword,
}

fn escape_lua_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

fn build_hyprland_lua_apply_script(entries: &[(String, String, &str)]) -> String {
    let mut lines = vec![HYPRLAND_LUA_CLEAR_SCRIPT.to_string()];
    for (key, cmd, desc) in entries {
        lines.push(format!(
            "table.insert(_G.__rustrec_binds, hl.bind(\"{}\", hl.dsp.exec_cmd(\"{}\"), {{ description = \"{}\", dont_inhibit = true }}))",
            escape_lua_string(key),
            escape_lua_string(cmd),
            escape_lua_string(desc),
        ));
    }
    lines.join("\n")
}

fn hyprctl_eval(lua_code: &str) -> Result<bool, String> {
    let output = Command::new("hyprctl")
        .args(["eval", lua_code])
        .output()
        .map_err(|e| format!("hyprctl çalıştırılamadı: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout_lower = stdout.to_ascii_lowercase();
    let stderr_lower = stderr.to_ascii_lowercase();

    if !output.status.success()
        || stdout_lower.contains("unknown request")
        || stdout_lower.contains("error")
        || stderr_lower.contains("error")
    {
        tracing::debug!(
            status = ?output.status.code(),
            stdout = %stdout.trim(),
            stderr = %stderr.trim(),
            "hyprctl eval başarısız"
        );
        return Ok(false);
    }
    Ok(true)
}

fn apply_hyprland_lua_binds(cfg: &AppConfig, exe: &str) -> Result<bool, String> {
    let candidates = [
        (cfg.hotkeys.save_clip.as_str(), "save", "RustRec: Klip Kaydet"),
        (
            cfg.hotkeys.toggle_replay.as_str(),
            "toggle",
            "RustRec: Replay Başlat/Durdur",
        ),
        (
            cfg.hotkeys.toggle_mic_mute.as_str(),
            "mute-mic",
            "RustRec: Mikrofonu Sustur / Aç",
        ),
        (
            cfg.hotkeys.toggle_manual_record.as_str(),
            "record toggle",
            "RustRec: Uzun Kaydı Başlat/Bitir",
        ),
    ];

    let mut entries: Vec<(String, String, &str)> = Vec::new();
    for (raw, subcmd, desc) in candidates {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(spec) = parse_hotkey(trimmed) else {
            tracing::warn!(hotkey = %trimmed, "Geçersiz kısayol atlandı");
            continue;
        };
        let lua_key = spec.to_hyprland_lua_key();
        if entries.iter().any(|(k, _, _)| k == &lua_key) {
            tracing::warn!(hotkey = %trimmed, "Aynı kısayol birden fazla eyleme atanmış, tekrar bağlanmadı");
            continue;
        }
        let cmd = format!("{exe} {subcmd}");
        entries.push((lua_key, cmd, desc));
    }

    let script = build_hyprland_lua_apply_script(&entries);
    let ok = hyprctl_eval(&script)?;
    if ok && !entries.is_empty() {
        tracing::info!(
            save = %cfg.hotkeys.save_clip,
            toggle = %cfg.hotkeys.toggle_replay,
            count = entries.len(),
            "Hyprland Lua global kısayolları bağlandı"
        );
    }
    Ok(ok)
}

fn format_hyprland_bind(mods: &str, key: &str, exe: &str, subcmd: &str) -> String {
    format!("{mods}, {key}, exec, {exe} {subcmd}")
}

fn format_hyprland_unbind(mods: &str, key: &str) -> String {
    format!("{mods}, {key}")
}

fn hyprctl_keyword(keyword: &str, value: &str) -> Result<bool, String> {
    let output = Command::new("hyprctl")
        .args(["keyword", keyword, value])
        .output()
        .map_err(|e| format!("hyprctl çalıştırılamadı: {e}"))?;
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.trim().is_empty() || stdout.to_ascii_lowercase().contains("ok") {
            return Ok(true);
        }
        tracing::warn!(keyword, value, reply = %stdout.trim(), "hyprctl beklenmeyen yanıt");
        Ok(false)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        tracing::warn!(
            keyword,
            value,
            stderr = %stderr.trim(),
            stdout = %stdout.trim(),
            "hyprctl keyword başarısız"
        );
        Ok(false)
    }
}

fn unbind_all_hyprland(active: &mut Vec<(String, String)>) {
    for (mods, key) in active.drain(..) {
        let arg = format_hyprland_unbind(&mods, &key);
        let _ = hyprctl_keyword("unbind", &arg);
    }
}

/// Yapılandırmadaki kısayolları Hyprland'a dinamik olarak bağlar.
/// `hyprctl` başlatılamazsa `Err` döner (çağıran taraf portal yedeğine düşer).
fn apply_hyprland_binds(
    cfg: &AppConfig,
    exe: &str,
    active: &mut Vec<(String, String)>,
    unbind_existing: bool,
) -> Result<(), String> {
    if unbind_existing {
        unbind_all_hyprland(active);
    } else {
        active.clear();
    }

    let bindings = [
        (cfg.hotkeys.save_clip.as_str(), "save"),
        (cfg.hotkeys.toggle_replay.as_str(), "toggle"),
        (cfg.hotkeys.toggle_mic_mute.as_str(), "mute-mic"),
        (cfg.hotkeys.toggle_manual_record.as_str(), "record toggle"),
    ];

    for (raw, subcmd) in bindings {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(spec) = parse_hotkey(trimmed) else {
            tracing::warn!(hotkey = %trimmed, "Geçersiz kısayol atlandı");
            continue;
        };
        let (mods, key) = spec.to_hyprland_bind_key();
        if active.iter().any(|(m, k)| m == &mods && k == &key) {
            tracing::warn!(hotkey = %trimmed, "Aynı kısayol birden fazla eyleme atanmış, tekrar bağlanmadı");
            continue;
        }
        let bind_arg = format_hyprland_bind(&mods, &key, exe, subcmd);
        if hyprctl_keyword("bind", &bind_arg)? {
            active.push((mods, key));
        }
    }

    if !active.is_empty() {
        tracing::info!(
            save = %cfg.hotkeys.save_clip,
            toggle = %cfg.hotkeys.toggle_replay,
            count = active.len(),
            "Hyprland global kısayolları bağlandı"
        );
    }
    Ok(())
}

fn hyprland_socket2_path(signature: &str) -> Option<PathBuf> {
    let runtime = env::var_os("XDG_RUNTIME_DIR")?;
    Some(
        PathBuf::from(runtime)
            .join("hypr")
            .join(signature)
            .join(".socket2.sock"),
    )
}

fn next_reconnect_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(SOCKET2_RECONNECT_MAX)
}

async fn apply_hyprland_lua_binds_async(cfg: AppConfig, exe: String) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || apply_hyprland_lua_binds(&cfg, &exe))
        .await
        .map_err(|e| format!("Hyprland Lua görev hatası: {e}"))?
}

async fn apply_hyprland_legacy_binds_async(
    cfg: AppConfig,
    exe: String,
    mut active: Vec<(String, String)>,
    unbind_existing: bool,
) -> Result<Vec<(String, String)>, String> {
    tokio::task::spawn_blocking(move || {
        apply_hyprland_binds(&cfg, &exe, &mut active, unbind_existing)?;
        Ok(active)
    })
    .await
    .map_err(|e| format!("Hyprland keyword görev hatası: {e}"))?
}

async fn run_hyprland_hotkeys(service: Arc<DaemonService>, signature: String) -> bool {
    let exe = env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "rustrec".to_string());

    let mut shutdown_rx = service.subscribe_shutdown();
    let mut config_rx = service.subscribe_config();
    let mut last_cfg = service.config_snapshot();
    let mut active_binds: Vec<(String, String)> = Vec::new();

    let backend = match apply_hyprland_lua_binds_async(last_cfg.clone(), exe.clone()).await {
        Ok(true) => HyprlandBackend::LuaEval,
        Ok(false) => {
            match apply_hyprland_legacy_binds_async(
                last_cfg.clone(),
                exe.clone(),
                Vec::new(),
                false,
            )
            .await
            {
                Ok(binds) => {
                    active_binds = binds;
                    HyprlandBackend::LegacyKeyword
                }
                Err(err) => {
                    tracing::info!(
                        error = %err,
                        "Hyprland yerel kısayol bağlantısı kullanılamadı; GlobalShortcuts portalı denenecek"
                    );
                    return false;
                }
            }
        }
        Err(err) => {
            tracing::info!(
                error = %err,
                "Hyprland yerel kısayol bağlantısı kullanılamadı; GlobalShortcuts portalı denenecek"
            );
            return false;
        }
    };

    let socket2_path = hyprland_socket2_path(&signature);
    let mut socket_lines = match &socket2_path {
        Some(path) => match UnixStream::connect(path).await {
            Ok(stream) => Some(BufReader::new(stream).lines()),
            Err(err) => {
                tracing::debug!(error = %err, path = %path.display(), "Hyprland socket2 bağlantısı açılamadı, yeniden denenecek");
                None
            }
        },
        None => None,
    };
    let mut reconnect_backoff = SOCKET2_RECONNECT_INITIAL;
    let mut needs_reapply_on_reconnect = false;
    let mut last_reload_apply = Instant::now() - CONFIG_RELOAD_DEBOUNCE;

    loop {
        let should_reconnect = socket_lines.is_none() && socket2_path.is_some();

        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            changed = config_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let updated = config_rx.borrow_and_update().clone();
                if updated.hotkeys != last_cfg.hotkeys {
                    last_cfg = updated;
                    match backend {
                        HyprlandBackend::LuaEval => {
                            let _ = apply_hyprland_lua_binds_async(last_cfg.clone(), exe.clone()).await;
                        }
                        HyprlandBackend::LegacyKeyword => {
                            if let Ok(binds) = apply_hyprland_legacy_binds_async(
                                last_cfg.clone(),
                                exe.clone(),
                                std::mem::take(&mut active_binds),
                                true,
                            )
                            .await
                            {
                                active_binds = binds;
                            }
                        }
                    }
                }
            }
            _ = async {
                if should_reconnect {
                    tokio::time::sleep(reconnect_backoff).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Some(path) = &socket2_path {
                    match UnixStream::connect(path).await {
                        Ok(stream) => {
                            tracing::debug!(path = %path.display(), "Hyprland socket2 yeniden bağlandı");
                            socket_lines = Some(BufReader::new(stream).lines());
                            reconnect_backoff = SOCKET2_RECONNECT_INITIAL;
                            if needs_reapply_on_reconnect {
                                needs_reapply_on_reconnect = false;
                                match backend {
                                    HyprlandBackend::LuaEval => {
                                        let _ = apply_hyprland_lua_binds_async(last_cfg.clone(), exe.clone()).await;
                                    }
                                    HyprlandBackend::LegacyKeyword => {
                                        if let Ok(binds) = apply_hyprland_legacy_binds_async(
                                            last_cfg.clone(),
                                            exe.clone(),
                                            std::mem::take(&mut active_binds),
                                            false,
                                        )
                                        .await
                                        {
                                            active_binds = binds;
                                        }
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            tracing::debug!(
                                error = %err,
                                retry_secs = reconnect_backoff.as_secs(),
                                "Hyprland socket2 yeniden bağlanamadı"
                            );
                            reconnect_backoff = next_reconnect_backoff(reconnect_backoff);
                        }
                    }
                }
            }
            line_res = async {
                if let Some(lines) = socket_lines.as_mut() {
                    lines.next_line().await
                } else {
                    std::future::pending().await
                }
            } => {
                match line_res {
                    Ok(Some(line)) => {
                        if line.starts_with("configreloaded>>")
                            && last_reload_apply.elapsed() >= CONFIG_RELOAD_DEBOUNCE
                        {
                            last_reload_apply = Instant::now();
                            tracing::debug!("Hyprland yapılandırması yenilendi; kısayollar tekrar bağlanıyor");
                            match backend {
                                HyprlandBackend::LuaEval => {
                                    let _ = apply_hyprland_lua_binds_async(last_cfg.clone(), exe.clone()).await;
                                }
                                HyprlandBackend::LegacyKeyword => {
                                    if let Ok(binds) = apply_hyprland_legacy_binds_async(
                                        last_cfg.clone(),
                                        exe.clone(),
                                        std::mem::take(&mut active_binds),
                                        false,
                                    )
                                    .await
                                    {
                                        active_binds = binds;
                                    }
                                }
                            }
                        }
                    }
                    Ok(None) | Err(_) => {
                        tracing::debug!("Hyprland socket2 bağlantısı kapandı, yeniden bağlanılacak");
                        socket_lines = None;
                        needs_reapply_on_reconnect = true;
                        reconnect_backoff = SOCKET2_RECONNECT_INITIAL;
                    }
                }
            }
        }
    }

    match backend {
        HyprlandBackend::LuaEval => {
            let _ = tokio::task::spawn_blocking(|| hyprctl_eval(HYPRLAND_LUA_CLEAR_SCRIPT)).await;
        }
        HyprlandBackend::LegacyKeyword => {
            let _ = tokio::task::spawn_blocking(move || unbind_all_hyprland(&mut active_binds)).await;
        }
    }
    true
}

/// Wayland oturumlarında Hyprland yerel kısayollarını (varsa), aksi halde
/// `xdg-desktop-portal` GlobalShortcuts arayüzünü dinler.
pub async fn run_wayland_hotkeys(service: Arc<DaemonService>) {
    if let Ok(sig) = env::var("HYPRLAND_INSTANCE_SIGNATURE") {
        let trimmed = sig.trim().to_string();
        if !trimmed.is_empty() && run_hyprland_hotkeys(Arc::clone(&service), trimmed).await {
            return;
        }
    }

    run_portal_hotkeys(service).await;
}

async fn run_portal_hotkeys(service: Arc<DaemonService>) {
    if let Ok(app_id) = ashpd::AppID::try_from(PORTAL_APP_ID) {
        if let Err(err) = ashpd::register_host_app(app_id).await {
            tracing::debug!(error = %err, "Portal host app kaydı atlandı");
        }
    }

    let mut shutdown_rx = service.subscribe_shutdown();
    let mut config_rx = service.subscribe_config();

    loop {
        let cfg = service.config_snapshot();
        let save_trigger = parse_hotkey(&cfg.hotkeys.save_clip)
            .map(|h| h.to_xdg_trigger())
            .unwrap_or_else(|_| "<Alt>F10".to_string());
        let toggle_trigger = parse_hotkey(&cfg.hotkeys.toggle_replay)
            .map(|h| h.to_xdg_trigger())
            .unwrap_or_else(|_| "<Alt>F9".to_string());

        let portal = match GlobalShortcuts::new().await {
            Ok(p) => p,
            Err(err) => {
                tracing::info!(
                    error = %err,
                    "Wayland GlobalShortcuts portalı kullanılamıyor; masaüstü kısayoluna `rustrec save` komutunu bağlayabilirsiniz"
                );
                return;
            }
        };

        let session = match portal.create_session().await {
            Ok(s) => s,
            Err(err) => {
                tracing::info!(
                    error = %err,
                    "GlobalShortcuts oturumu açılamadı; masaüstü kısayoluna `rustrec save` bağlayabilirsiniz"
                );
                return;
            }
        };

        let mut shortcuts = vec![
            NewShortcut::new(SHORTCUT_SAVE_CLIP, "RustRec: Klip Kaydet")
                .preferred_trigger(Some(save_trigger.as_str())),
            NewShortcut::new(SHORTCUT_TOGGLE_REPLAY, "RustRec: Replay Başlat/Durdur")
                .preferred_trigger(Some(toggle_trigger.as_str())),
        ];
        let mute_trigger = if !cfg.hotkeys.toggle_mic_mute.trim().is_empty() {
            parse_hotkey(&cfg.hotkeys.toggle_mic_mute)
                .ok()
                .map(|h| h.to_xdg_trigger())
        } else {
            None
        };
        if let Some(ref trig) = mute_trigger {
            shortcuts.push(
                NewShortcut::new(SHORTCUT_TOGGLE_MIC_MUTE, "RustRec: Mikrofonu Sustur / Aç")
                    .preferred_trigger(Some(trig.as_str())),
            );
        }
        let manual_trigger = if !cfg.hotkeys.toggle_manual_record.trim().is_empty() {
            parse_hotkey(&cfg.hotkeys.toggle_manual_record)
                .ok()
                .map(|h| h.to_xdg_trigger())
        } else {
            None
        };
        if let Some(ref trig) = manual_trigger {
            shortcuts.push(
                NewShortcut::new(SHORTCUT_TOGGLE_MANUAL, "RustRec: Uzun Kaydı Başlat/Bitir")
                    .preferred_trigger(Some(trig.as_str())),
            );
        }

        if let Err(err) = portal.bind_shortcuts(&session, &shortcuts, None).await {
            tracing::info!(
                error = %err,
                "GlobalShortcuts bağlanamadı; masaüstü kısayoluna `rustrec save` bağlayabilirsiniz"
            );
            return;
        }

        let mut activated = match portal.receive_activated().await {
            Ok(stream) => stream,
            Err(err) => {
                tracing::warn!(error = %err, "GlobalShortcuts olay akışı dinlenemedi");
                return;
            }
        };

        tracing::info!(
            save = %save_trigger,
            toggle = %toggle_trigger,
            "Wayland global kısayolları etkinleştirildi"
        );

        let last_hotkeys = cfg.hotkeys.clone();

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                }
                changed = config_rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let updated = config_rx.borrow_and_update().clone();
                    if updated.hotkeys != last_hotkeys {
                        break;
                    }
                }
                maybe_event = activated.next() => {
                    let Some(event) = maybe_event else {
                        return;
                    };
                    let id = event.shortcut_id().to_string();
                    let svc = Arc::clone(&service);
                    tokio::task::spawn_blocking(move || match id.as_str() {
                        SHORTCUT_SAVE_CLIP => {
                            if let Err(err) = svc.save_clip(None) {
                                tracing::error!(error = %err, "Global kısayolla klip kaydedilemedi");
                            }
                        }
                        SHORTCUT_TOGGLE_REPLAY => {
                            if let Err(err) = svc.toggle_replay() {
                                tracing::error!(error = %err, "Global kısayolla replay değiştirilemedi");
                            }
                        }
                        SHORTCUT_TOGGLE_MIC_MUTE => {
                            if let Err(err) = svc.toggle_mic_mute() {
                                tracing::error!(error = %err, "Global kısayolla mikrofon durumu değiştirilemedi");
                            }
                        }
                        SHORTCUT_TOGGLE_MANUAL => {
                            if let Err(err) = svc.toggle_manual_record() {
                                tracing::error!(error = %err, "Global kısayolla uzun kayıt değiştirilemedi");
                            }
                        }
                        _ => {}
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hyprland_bind_and_unbind_format() {
        assert_eq!(
            format_hyprland_bind("ALT", "S", "/usr/bin/rustrec", "save"),
            "ALT, S, exec, /usr/bin/rustrec save"
        );
        assert_eq!(format_hyprland_unbind("ALT", "S"), "ALT, S");
    }

    #[test]
    fn hyprland_lua_apply_script_escapes_and_binds() {
        let entries = vec![
            (
                "ALT + S".to_string(),
                "/home/user/\"rustrec\" save".to_string(),
                "RustRec: Klip Kaydet",
            ),
            (
                "ALT + F9".to_string(),
                "/home/user/rustrec toggle".to_string(),
                "RustRec: Replay Başlat/Durdur",
            ),
        ];
        let script = build_hyprland_lua_apply_script(&entries);
        assert!(script.contains("b:remove()"));
        assert!(script.contains(
            "hl.bind(\"ALT + S\", hl.dsp.exec_cmd(\"/home/user/\\\"rustrec\\\" save\"), { description = \"RustRec: Klip Kaydet\", dont_inhibit = true })"
        ));
        assert!(script.contains(
            "hl.bind(\"ALT + F9\", hl.dsp.exec_cmd(\"/home/user/rustrec toggle\"), { description = \"RustRec: Replay Başlat/Durdur\", dont_inhibit = true })"
        ));
    }

    #[test]
    fn socket2_reconnect_backoff_doubles_and_caps() {
        assert_eq!(
            next_reconnect_backoff(Duration::from_secs(1)),
            Duration::from_secs(2)
        );
        assert_eq!(
            next_reconnect_backoff(Duration::from_secs(8)),
            Duration::from_secs(15)
        );
        assert_eq!(
            next_reconnect_backoff(Duration::from_secs(15)),
            Duration::from_secs(15)
        );
    }
}
