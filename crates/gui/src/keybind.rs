use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

/// `gdk::Key` + modifier bilgisini `rustrec_daemon::hotkeys::parse_hotkey` uyumlu
/// metne çevirir (`Alt+F10`, `Ctrl+Shift+S`, `Super+F9`, `Print`).
/// Yalnızca modifier tuşuna basıldıysa `None` döner.
pub fn format_gdk_key(keyval: gdk::Key, mods: gdk::ModifierType) -> Option<String> {
    if matches!(
        keyval,
        gdk::Key::Control_L
            | gdk::Key::Control_R
            | gdk::Key::Alt_L
            | gdk::Key::Alt_R
            | gdk::Key::Shift_L
            | gdk::Key::Shift_R
            | gdk::Key::Super_L
            | gdk::Key::Super_R
            | gdk::Key::Meta_L
            | gdk::Key::Meta_R
            | gdk::Key::Caps_Lock
            | gdk::Key::Num_Lock
    ) {
        return None;
    }

    let key_name = match keyval {
        gdk::Key::F1 => "F1".to_string(),
        gdk::Key::F2 => "F2".to_string(),
        gdk::Key::F3 => "F3".to_string(),
        gdk::Key::F4 => "F4".to_string(),
        gdk::Key::F5 => "F5".to_string(),
        gdk::Key::F6 => "F6".to_string(),
        gdk::Key::F7 => "F7".to_string(),
        gdk::Key::F8 => "F8".to_string(),
        gdk::Key::F9 => "F9".to_string(),
        gdk::Key::F10 => "F10".to_string(),
        gdk::Key::F11 => "F11".to_string(),
        gdk::Key::F12 => "F12".to_string(),
        gdk::Key::Print => "Print".to_string(),
        gdk::Key::Insert => "Insert".to_string(),
        gdk::Key::Pause => "Pause".to_string(),
        gdk::Key::Home => "Home".to_string(),
        gdk::Key::End => "End".to_string(),
        gdk::Key::Delete => "Delete".to_string(),
        gdk::Key::Page_Up => "Page_Up".to_string(),
        gdk::Key::Page_Down => "Page_Down".to_string(),
        gdk::Key::idotless | gdk::Key::Iabovedot => "I".to_string(),
        _ => {
            let ch = keyval.to_unicode()?;
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_uppercase().to_string()
            } else {
                return None;
            }
        }
    };

    let mut parts = Vec::new();
    if mods.contains(gdk::ModifierType::CONTROL_MASK) {
        parts.push("Ctrl");
    }
    if mods.contains(gdk::ModifierType::ALT_MASK) {
        parts.push("Alt");
    }
    if mods.contains(gdk::ModifierType::SHIFT_MASK) {
        parts.push("Shift");
    }
    if mods.contains(gdk::ModifierType::SUPER_MASK) || mods.contains(gdk::ModifierType::META_MASK) {
        parts.push("Super");
    }
    parts.push(&key_name);
    Some(parts.join("+"))
}

/// Görsel kısayol yakalayıcı satırı (`Tuşlara basın…`).
pub fn build_keybind_row(
    title: &str,
    initial: &str,
    value: Rc<RefCell<String>>,
) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle("Atamak için butona tıklayıp tuş kombinasyonuna basın.")
        .build();

    let btn = gtk4::Button::builder()
        .label(if initial.trim().is_empty() {
            "Atanmadı"
        } else {
            initial
        })
        .valign(gtk4::Align::Center)
        .css_classes(["keybind-btn"])
        .build();

    let capturing = Rc::new(Cell::new(false));

    {
        let capturing = Rc::clone(&capturing);
        let value_click = Rc::clone(&value);
        btn.connect_clicked(move |b| {
            let next = !capturing.get();
            capturing.set(next);
            if next {
                b.set_label("Tuşlara basın… (Esc: iptal)");
                b.add_css_class("capturing");
                b.grab_focus();
            } else {
                b.remove_css_class("capturing");
                let cur = value_click.borrow().clone();
                b.set_label(if cur.trim().is_empty() {
                    "Atanmadı"
                } else {
                    &cur
                });
            }
        });
    }

    let key_ctrl = gtk4::EventControllerKey::new();
    key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
    {
        let capturing_focus = Rc::clone(&capturing);
        let value_focus = Rc::clone(&value);
        btn.connect_has_focus_notify(move |b| {
            if !b.has_focus() && capturing_focus.get() {
                capturing_focus.set(false);
                b.remove_css_class("capturing");
                let cur = value_focus.borrow().clone();
                b.set_label(if cur.trim().is_empty() {
                    "Atanmadı"
                } else {
                    &cur
                });
            }
        });
        let capturing = Rc::clone(&capturing);
        let value = Rc::clone(&value);
        let btn_ref = btn.clone();
        key_ctrl.connect_key_pressed(move |_, keyval, _, mods| {
            if !capturing.get() {
                return glib::Propagation::Proceed;
            }
            if keyval == gdk::Key::Escape {
                capturing.set(false);
                btn_ref.remove_css_class("capturing");
                let cur = value.borrow().clone();
                btn_ref.set_label(if cur.trim().is_empty() {
                    "Atanmadı"
                } else {
                    &cur
                });
                return glib::Propagation::Stop;
            }
            if let Some(formatted) = format_gdk_key(keyval, mods) {
                *value.borrow_mut() = formatted.clone();
                btn_ref.set_label(&formatted);
                btn_ref.remove_css_class("capturing");
                capturing.set(false);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Stop
        });
    }
    btn.add_controller(key_ctrl);

    row.add_suffix(&btn);
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_gdk_key_matches_daemon_parser() {
        assert_eq!(
            format_gdk_key(gdk::Key::F10, gdk::ModifierType::ALT_MASK).as_deref(),
            Some("Alt+F10")
        );
        assert_eq!(
            format_gdk_key(
                gdk::Key::s,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            )
            .as_deref(),
            Some("Ctrl+Shift+S")
        );
        assert_eq!(
            format_gdk_key(gdk::Key::F9, gdk::ModifierType::SUPER_MASK).as_deref(),
            Some("Super+F9")
        );
        assert_eq!(
            format_gdk_key(gdk::Key::Shift_L, gdk::ModifierType::SHIFT_MASK),
            None
        );
        assert_eq!(
            format_gdk_key(gdk::Key::idotless, gdk::ModifierType::ALT_MASK).as_deref(),
            Some("Alt+I")
        );
        assert_eq!(
            format_gdk_key(gdk::Key::Iabovedot, gdk::ModifierType::CONTROL_MASK).as_deref(),
            Some("Ctrl+I")
        );
        assert!(rustrec_daemon::hotkeys::parse_hotkey(
            &format_gdk_key(gdk::Key::F10, gdk::ModifierType::ALT_MASK).unwrap()
        )
        .is_ok());
    }
}
