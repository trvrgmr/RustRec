use std::env;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, Keycode, ModMask};
use x11rb::protocol::Event;

use crate::hotkeys::parse_hotkey;
use crate::service::DaemonService;

const NUM_LOCK_MASK: u16 = 0x10;
const CAPS_LOCK_MASK: u16 = 0x02;

#[derive(Clone, Copy)]
enum X11Action {
    SaveClip,
    ToggleReplay,
    ToggleMicMute,
    ToggleManualRecord,
}

/// X11 oturumlarında `x11rb` `GrabKey` ile global kısayol dinleyicisi başlatır.
/// Wayland oturumlarında veya `DISPLAY` yoksa hiçbir şey yapmadan döner.
pub fn spawn_x11_hotkeys(service: Arc<DaemonService>) {
    let has_display = env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let is_wayland = env::var("XDG_SESSION_TYPE")
        .is_ok_and(|v| v.eq_ignore_ascii_case("wayland"))
        || env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());

    if !has_display || is_wayland {
        return;
    }

    thread::spawn(move || {
        if let Err(err) = run_x11_hotkey_loop(service) {
            tracing::warn!(error = %err, "X11 global kısayol dinleyicisi durdu");
        }
    });
}

fn find_keycodes_for_keysym(
    min_keycode: u8,
    keysyms_per_keycode: u8,
    keysyms: &[u32],
    target: u32,
) -> Vec<Keycode> {
    let stride = keysyms_per_keycode as usize;
    if stride == 0 {
        return Vec::new();
    }

    let mut found = Vec::new();
    for (idx, chunk) in keysyms.chunks(stride).enumerate() {
        if chunk.iter().take(2).any(|&sym| sym == target) {
            if let Ok(kc) = u8::try_from(usize::from(min_keycode) + idx) {
                found.push(kc);
            }
        }
    }
    found
}

const LOCK_VARIANTS: [u16; 4] = [
    0u16,
    NUM_LOCK_MASK,
    CAPS_LOCK_MASK,
    NUM_LOCK_MASK | CAPS_LOCK_MASK,
];

fn grab_hotkeys<C: Connection>(
    conn: &C,
    root: u32,
    min_kc: u8,
    keysyms_per_keycode: u8,
    keysyms: &[u32],
    hotkeys: &rustrec_core::HotkeyConfig,
    registered: &mut Vec<(Keycode, u16, X11Action)>,
) {
    let bindings = [
        (&hotkeys.save_clip, X11Action::SaveClip),
        (&hotkeys.toggle_replay, X11Action::ToggleReplay),
        (&hotkeys.toggle_mic_mute, X11Action::ToggleMicMute),
        (&hotkeys.toggle_manual_record, X11Action::ToggleManualRecord),
    ];

    for (raw, action) in bindings {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(spec) = parse_hotkey(trimmed) else {
            continue;
        };
        let Some(keysym) = spec.x11_keysym() else {
            tracing::warn!(hotkey = %trimmed, "X11 keysym karşılığı bulunamadı");
            continue;
        };
        let base_mod = spec.x11_mod_mask();
        let keycodes = find_keycodes_for_keysym(min_kc, keysyms_per_keycode, keysyms, keysym);
        for kc in keycodes {
            if registered.iter().any(|(k, m, _)| *k == kc && *m == base_mod) {
                continue;
            }
            for lock in LOCK_VARIANTS {
                let _ = conn.grab_key(
                    false,
                    root,
                    ModMask::from(base_mod | lock),
                    kc,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                );
            }
            registered.push((kc, base_mod, action));
        }
    }
}

fn ungrab_hotkeys<C: Connection>(
    conn: &C,
    root: u32,
    registered: &mut Vec<(Keycode, u16, X11Action)>,
) {
    for (kc, base_mod, _) in registered.drain(..) {
        for lock in LOCK_VARIANTS {
            let _ = conn.ungrab_key(kc, root, ModMask::from(base_mod | lock));
        }
    }
}

fn run_x11_hotkey_loop(service: Arc<DaemonService>) -> Result<(), String> {
    let (conn, screen_num) = x11rb::connect(None).map_err(|e| format!("X11 bağlantı hatası: {e}"))?;
    let setup = conn.setup();
    let root = setup
        .roots
        .get(screen_num)
        .ok_or_else(|| "X11 ekranı bulunamadı".to_string())?
        .root;

    let min_kc = setup.min_keycode;
    let max_kc = setup.max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let mapping = conn
        .get_keyboard_mapping(min_kc, count)
        .map_err(|e| format!("get_keyboard_mapping hatası: {e}"))?
        .reply()
        .map_err(|e| format!("get_keyboard_mapping yanıt hatası: {e}"))?;

    let cfg = service.config_snapshot();
    let mut registered: Vec<(Keycode, u16, X11Action)> = Vec::new();
    grab_hotkeys(
        &conn,
        root,
        min_kc,
        mapping.keysyms_per_keycode,
        &mapping.keysyms,
        &cfg.hotkeys,
        &mut registered,
    );
    conn.flush().map_err(|e| format!("X11 flush hatası: {e}"))?;

    let shutdown_rx = service.subscribe_shutdown();
    let mut config_rx = service.subscribe_config();
    let mut last_hotkeys = cfg.hotkeys.clone();
    let ignored_locks = !(NUM_LOCK_MASK | CAPS_LOCK_MASK);

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        if config_rx.has_changed().unwrap_or(false) {
            let updated = config_rx.borrow_and_update().clone();
            if updated.hotkeys != last_hotkeys {
                ungrab_hotkeys(&conn, root, &mut registered);
                grab_hotkeys(
                    &conn,
                    root,
                    min_kc,
                    mapping.keysyms_per_keycode,
                    &mapping.keysyms,
                    &updated.hotkeys,
                    &mut registered,
                );
                let _ = conn.flush();
                last_hotkeys = updated.hotkeys;
            }
        }

        loop {
            match conn.poll_for_event() {
                Ok(Some(Event::KeyPress(ev))) => {
                    let clean_state = u16::from(ev.state) & ignored_locks;
                    if let Some((_, _, action)) = registered
                        .iter()
                        .find(|(kc, m, _)| *kc == ev.detail && *m == clean_state)
                    {
                        let svc = Arc::clone(&service);
                        let action = *action;
                        thread::spawn(move || match action {
                            X11Action::SaveClip => {
                                if let Err(err) = svc.save_clip(None) {
                                    tracing::error!(error = %err, "X11 kısayoluyla klip kaydedilemedi");
                                }
                            }
                            X11Action::ToggleReplay => {
                                if let Err(err) = svc.toggle_replay() {
                                    tracing::error!(error = %err, "X11 kısayoluyla replay değiştirilemedi");
                                }
                            }
                            X11Action::ToggleMicMute => {
                                if let Err(err) = svc.toggle_mic_mute() {
                                    tracing::error!(error = %err, "X11 kısayoluyla mikrofon durumu değiştirilemedi");
                                }
                            }
                            X11Action::ToggleManualRecord => {
                                if let Err(err) = svc.toggle_manual_record() {
                                    tracing::error!(error = %err, "X11 kısayoluyla uzun kayıt değiştirilemedi");
                                }
                            }
                        });
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(err) => return Err(format!("X11 olay okuma hatası: {err}")),
            }
        }
        thread::sleep(Duration::from_millis(60));
    }

    ungrab_hotkeys(&conn, root, &mut registered);
    let _ = conn.flush();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_keycodes_for_keysym_matches_shifted_and_unshifted() {
        let keysyms = vec![0x61, 0x41, 0, 0, 0x73, 0x53, 0, 0];
        assert_eq!(find_keycodes_for_keysym(8, 4, &keysyms, 0x73), vec![9]);
        assert_eq!(find_keycodes_for_keysym(8, 0, &keysyms, 0x73), Vec::<Keycode>::new());
    }
}
