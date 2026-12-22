use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, Window};

use crate::window::ActiveWindow;

/// X11 `WM_CLASS` (`instance\0class\0`) bayt dizisinden öncelikle sınıf adını
/// (`class`), yoksa örnek adını (`instance`) ayıklar.
pub fn parse_wm_class(bytes: &[u8]) -> Option<String> {
    let parts: Vec<&str> = bytes
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .filter_map(|slice| std::str::from_utf8(slice).ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    match parts.as_slice() {
        [_, class, ..] => Some((*class).to_string()),
        [instance] => Some((*instance).to_string()),
        [] => None,
    }
}

fn intern_atom<C: Connection>(conn: &C, name: &[u8]) -> Option<Atom> {
    conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom)
}

fn read_u32_property<C: Connection>(conn: &C, window: Window, property: Atom, ty: Atom) -> Option<u32> {
    let reply = conn
        .get_property(false, window, property, ty, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    let val = reply.value32()?.next();
    val
}

fn read_bytes_property<C: Connection>(
    conn: &C,
    window: Window,
    property: Atom,
    ty: Atom,
) -> Option<Vec<u8>> {
    let reply = conn
        .get_property(false, window, property, ty, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    if reply.value.is_empty() {
        None
    } else {
        Some(reply.value)
    }
}

/// Saf Rust `x11rb` ile X11 aktif penceresinin sınıfını, başlığını ve PID değerini okur.
pub fn detect_x11_window() -> Option<ActiveWindow> {
    let (conn, screen_num) = x11rb::connect(None).ok()?;
    let screen = conn.setup().roots.get(screen_num)?;
    let root = screen.root;

    let net_active = intern_atom(&conn, b"_NET_ACTIVE_WINDOW")?;
    let active_win = read_u32_property(&conn, root, net_active, AtomEnum::WINDOW.into())?;
    if active_win == 0 {
        return None;
    }

    let net_wm_pid = intern_atom(&conn, b"_NET_WM_PID");
    let net_wm_name = intern_atom(&conn, b"_NET_WM_NAME");
    let utf8_string = intern_atom(&conn, b"UTF8_STRING");

    let pid = net_wm_pid
        .and_then(|atom| read_u32_property(&conn, active_win, atom, AtomEnum::CARDINAL.into()))
        .filter(|&p| p > 0);

    let class = read_bytes_property(
        &conn,
        active_win,
        AtomEnum::WM_CLASS.into(),
        AtomEnum::STRING.into(),
    )
    .and_then(|bytes| parse_wm_class(&bytes));

    let title = net_wm_name
        .zip(utf8_string)
        .and_then(|(prop, ty)| read_bytes_property(&conn, active_win, prop, ty))
        .or_else(|| {
            read_bytes_property(
                &conn,
                active_win,
                AtomEnum::WM_NAME.into(),
                AtomEnum::STRING.into(),
            )
        })
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|s| s.trim_matches('\0').trim().to_string())
        .filter(|s| !s.is_empty());

    if class.is_none() && title.is_none() && pid.is_none() {
        return None;
    }

    Some(ActiveWindow { class, title, pid })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_wm_class_prefers_class_over_instance() {
        assert_eq!(
            parse_wm_class(b"cs2\0Counter-Strike 2\0").as_deref(),
            Some("Counter-Strike 2")
        );
        assert_eq!(parse_wm_class(b"only-instance\0").as_deref(), Some("only-instance"));
        assert_eq!(parse_wm_class(b"\0\0"), None);
        assert_eq!(parse_wm_class(b""), None);
    }
}
