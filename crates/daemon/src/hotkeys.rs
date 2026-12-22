#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    pub key: String,
}

pub fn parse_hotkey(raw: &str) -> Result<HotkeySpec, String> {
    let mut spec = HotkeySpec {
        ctrl: false,
        alt: false,
        shift: false,
        super_key: false,
        key: String::new(),
    };

    for part in raw.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => spec.ctrl = true,
            "alt" | "mod1" => spec.alt = true,
            "shift" => spec.shift = true,
            "super" | "meta" | "logo" | "win" | "mod4" => spec.super_key = true,
            _ => {
                if !spec.key.is_empty() {
                    return Err(format!("Birden fazla ana tuş belirtildi: '{raw}'"));
                }
                spec.key = part.to_string();
            }
        }
    }

    if spec.key.is_empty() {
        return Err(format!("Geçerli bir ana tuş bulunamadı: '{raw}'"));
    }

    Ok(spec)
}

impl HotkeySpec {
    /// `xdg-desktop-portal` GlobalShortcuts `preferred_trigger` biçimine çevirir.
    /// Örnek: `Alt+F10` → `<Alt>F10`, `Ctrl+Shift+S` → `<Control><Shift>s`.
    pub fn to_xdg_trigger(&self) -> String {
        let mut out = String::new();
        if self.super_key {
            out.push_str("<Super>");
        }
        if self.ctrl {
            out.push_str("<Control>");
        }
        if self.alt {
            out.push_str("<Alt>");
        }
        if self.shift {
            out.push_str("<Shift>");
        }

        let key_norm = if self.key.len() == 1 {
            self.key.to_ascii_lowercase()
        } else {
            normalize_named_key(&self.key)
        };
        out.push_str(&key_norm);
        out
    }

    /// Hyprland `hyprctl keyword bind` için `(modifierler, tuş)` çiftini döner.
    /// Örnek: `Alt+S` → `("ALT", "S")`, `Ctrl+Shift+S` → `("CTRL SHIFT", "S")`.
    pub fn to_hyprland_bind_key(&self) -> (String, String) {
        let mut mods = Vec::new();
        if self.super_key {
            mods.push("SUPER");
        }
        if self.ctrl {
            mods.push("CTRL");
        }
        if self.alt {
            mods.push("ALT");
        }
        if self.shift {
            mods.push("SHIFT");
        }

        let key_norm = if self.key.len() == 1 {
            self.key.to_ascii_uppercase()
        } else {
            normalize_named_key(&self.key)
        };
        (mods.join(" "), key_norm)
    }

    /// Hyprland 0.57+ Lua `hl.bind(...)` tuş dizesini döner.
    /// Örnek: `Alt+S` → `"ALT + S"`, `Ctrl+Shift+S` → `"CTRL + SHIFT + S"`, `Print` → `"Print"`.
    pub fn to_hyprland_lua_key(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.super_key {
            parts.push("SUPER".to_string());
        }
        if self.ctrl {
            parts.push("CTRL".to_string());
        }
        if self.alt {
            parts.push("ALT".to_string());
        }
        if self.shift {
            parts.push("SHIFT".to_string());
        }

        let key_norm = if self.key.len() == 1 {
            self.key.to_ascii_uppercase()
        } else {
            normalize_named_key(&self.key)
        };
        parts.push(key_norm);
        parts.join(" + ")
    }

    /// X11 keysym karşılığını döner.
    pub fn x11_keysym(&self) -> Option<u32> {
        let lower = self.key.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix('f') {
            if let Ok(num) = rest.parse::<u32>() {
                if (1..=12).contains(&num) {
                    return Some(0xFFBD + num); // F1 = 0xFFBE .. F12 = 0xFFC9
                }
            }
        }

        if lower.len() == 1 {
            let b = lower.as_bytes()[0];
            if b.is_ascii_lowercase() || b.is_ascii_digit() {
                return Some(u32::from(b));
            }
        }

        match lower.as_str() {
            "print" | "sysrq" | "printscreen" => Some(0xFF61),
            "insert" => Some(0xFF63),
            "pause" | "break" => Some(0xFF13),
            "home" => Some(0xFF50),
            "end" => Some(0xFF57),
            "delete" => Some(0xFFFF),
            "page_up" | "pageup" => Some(0xFF55),
            "page_down" | "pagedown" => Some(0xFF56),
            _ => None,
        }
    }

    /// X11 modifier bitmask değeri (`Shift=1`, `Ctrl=4`, `Alt=8`, `Super=64`).
    pub fn x11_mod_mask(&self) -> u16 {
        let mut mask = 0u16;
        if self.shift {
            mask |= 1;
        }
        if self.ctrl {
            mask |= 4;
        }
        if self.alt {
            mask |= 8;
        }
        if self.super_key {
            mask |= 64;
        }
        mask
    }

    /// Win32 `RegisterHotKey` için `(vk_code, mod_flags)` çiftini döner.
    /// `MOD_ALT = 0x1`, `MOD_CONTROL = 0x2`, `MOD_SHIFT = 0x4`, `MOD_WIN = 0x8`.
    pub fn win32_vk_and_mods(&self) -> Option<(u32, u32)> {
        let lower = self.key.to_ascii_lowercase();
        let vk = if let Some(rest) = lower.strip_prefix('f') {
            if let Ok(num) = rest.parse::<u32>() {
                if (1..=12).contains(&num) {
                    0x6F + num // VK_F1 = 0x70 .. VK_F12 = 0x7B
                } else {
                    return None;
                }
            } else {
                return None;
            }
        } else if lower.len() == 1 {
            let b = lower.as_bytes()[0];
            if b.is_ascii_lowercase() {
                u32::from(b.to_ascii_uppercase()) // 'A'..='Z' = 0x41..=0x5A
            } else if b.is_ascii_digit() {
                u32::from(b) // '0'..='9' = 0x30..=0x39
            } else {
                return None;
            }
        } else {
            match lower.as_str() {
                "print" | "printscreen" | "sysrq" => 0x2C, // VK_SNAPSHOT
                "insert" => 0x2D,                          // VK_INSERT
                "delete" => 0x2E,                          // VK_DELETE
                "pause" | "break" => 0x13,                 // VK_PAUSE
                "home" => 0x24,                            // VK_HOME
                "end" => 0x23,                             // VK_END
                "page_up" | "pageup" => 0x21,              // VK_PRIOR
                "page_down" | "pagedown" => 0x22,          // VK_NEXT
                _ => return None,
            }
        };

        let mut mods = 0u32;
        if self.alt {
            mods |= 0x0001;
        }
        if self.ctrl {
            mods |= 0x0002;
        }
        if self.shift {
            mods |= 0x0004;
        }
        if self.super_key {
            mods |= 0x0008;
        }
        Some((vk, mods))
    }
}

fn normalize_named_key(key: &str) -> String {
    let lower = key.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('f') {
        if let Ok(num) = rest.parse::<u32>() {
            if (1..=12).contains(&num) {
                return format!("F{num}");
            }
        }
    }
    match lower.as_str() {
        "print" | "printscreen" => "Print".to_string(),
        "insert" => "Insert".to_string(),
        "pause" => "Pause".to_string(),
        "home" => "Home".to_string(),
        "end" => "End".to_string(),
        "delete" => "Delete".to_string(),
        "page_up" | "pageup" => "Page_Up".to_string(),
        "page_down" | "pagedown" => "Page_Down".to_string(),
        _ => key.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_convert_valid_hotkeys() {
        let spec = parse_hotkey("Alt+F10").unwrap();
        assert!(spec.alt && !spec.ctrl && !spec.shift && !spec.super_key);
        assert_eq!(spec.to_xdg_trigger(), "<Alt>F10");
        assert_eq!(spec.x11_keysym(), Some(0xFFC7));
        assert_eq!(spec.x11_mod_mask(), 8);

        let spec2 = parse_hotkey("Ctrl+Shift+S").unwrap();
        assert_eq!(spec2.to_xdg_trigger(), "<Control><Shift>s");
        assert_eq!(spec2.x11_keysym(), Some(u32::from(b's')));
        assert_eq!(spec2.x11_mod_mask(), 5);

        let spec3 = parse_hotkey("Super+f9").unwrap();
        assert_eq!(spec3.to_xdg_trigger(), "<Super>F9");
        assert_eq!(spec3.x11_keysym(), Some(0xFFC6));
        assert_eq!(spec3.x11_mod_mask(), 64);

        let spec4 = parse_hotkey("Print").unwrap();
        assert_eq!(spec4.to_xdg_trigger(), "Print");
        assert_eq!(spec4.x11_keysym(), Some(0xFF61));
        assert_eq!(spec4.x11_mod_mask(), 0);
    }

    #[test]
    fn to_hyprland_bind_key_formats_correctly() {
        assert_eq!(
            parse_hotkey("Alt+S").unwrap().to_hyprland_bind_key(),
            ("ALT".to_string(), "S".to_string())
        );
        assert_eq!(
            parse_hotkey("Ctrl+Shift+S").unwrap().to_hyprland_bind_key(),
            ("CTRL SHIFT".to_string(), "S".to_string())
        );
        assert_eq!(
            parse_hotkey("Super+F9").unwrap().to_hyprland_bind_key(),
            ("SUPER".to_string(), "F9".to_string())
        );
        assert_eq!(
            parse_hotkey("Print").unwrap().to_hyprland_bind_key(),
            (String::new(), "Print".to_string())
        );
        assert_eq!(
            parse_hotkey("Alt+pageup").unwrap().to_hyprland_bind_key(),
            ("ALT".to_string(), "Page_Up".to_string())
        );

        assert_eq!(
            parse_hotkey("Alt+S").unwrap().to_hyprland_lua_key(),
            "ALT + S"
        );
        assert_eq!(
            parse_hotkey("Ctrl+Shift+S").unwrap().to_hyprland_lua_key(),
            "CTRL + SHIFT + S"
        );
        assert_eq!(
            parse_hotkey("Super+F9").unwrap().to_hyprland_lua_key(),
            "SUPER + F9"
        );
        assert_eq!(
            parse_hotkey("Print").unwrap().to_hyprland_lua_key(),
            "Print"
        );
        assert_eq!(
            parse_hotkey("Alt+pageup").unwrap().to_hyprland_lua_key(),
            "ALT + Page_Up"
        );
    }

    #[test]
    fn parse_rejects_empty_or_modifier_only_or_multi_key() {
        assert!(parse_hotkey("").is_err());
        assert!(parse_hotkey("Alt+Ctrl").is_err());
        assert!(parse_hotkey("Alt+F10+F11").is_err());
    }
}
