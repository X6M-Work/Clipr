//! Push-to-Talk (PTT) léger via `GetAsyncKeyState`.
//!
//! Aucun hook clavier/souris global (`SetWindowsHookEx`) : compatible anti-cheat,
//! prend en charge les touches clavier (lettres, chiffres, F1-F24, modificateurs,
//! CapsLock, Tab, Space…) ainsi que les boutons latéraux de souris (Mouse4/Mouse5).

use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

/// Vrai si la touche virtuelle Win32 `vk` est actuellement enfoncée.
pub fn is_vk_down(vk: i32) -> bool {
    if vk <= 0 {
        return false;
    }
    // SAFETY: appel Win32 lecture seule sur un code de touche virtuelle.
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

/// Convertit un nom lisible (ex. `"V"`, `"Mouse4"`, `"CapsLock"`, `"LeftAlt"`, `"F13"`)
/// en code Virtual-Key Win32.
pub fn parse_vk(name: &str) -> Option<i32> {
    let s = name.trim();
    if s.is_empty() {
        return None;
    }
    let up = s.to_ascii_uppercase();
    if up.len() == 1 {
        let b = up.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Some(b as i32);
        }
    }
    if let Some(rest) = up.strip_prefix("KEY") {
        if rest.len() == 1 && rest.as_bytes()[0].is_ascii_uppercase() {
            return Some(rest.as_bytes()[0] as i32);
        }
    }
    if let Some(rest) = up.strip_prefix("DIGIT") {
        if rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit() {
            return Some(rest.as_bytes()[0] as i32);
        }
    }
    if let Some(rest) = up.strip_prefix('F') {
        if let Ok(n) = rest.parse::<i32>() {
            if (1..=24).contains(&n) {
                return Some(0x70 + (n - 1)); // VK_F1..VK_F24
            }
        }
    }
    match up.as_str() {
        "MOUSE3" | "MIDDLEMOUSE" | "MBUTTON" => Some(0x04),
        "MOUSE4" | "XBUTTON1" => Some(0x05),
        "MOUSE5" | "XBUTTON2" => Some(0x06),
        "TAB" => Some(0x09),
        "SHIFT" => Some(0x10),
        "LSHIFT" | "LEFTSHIFT" => Some(0xA0),
        "RSHIFT" | "RIGHTSHIFT" => Some(0xA1),
        "CTRL" | "CONTROL" => Some(0x11),
        "LCTRL" | "LEFTCTRL" | "LEFTCONTROL" => Some(0xA2),
        "RCTRL" | "RIGHTCTRL" | "RIGHTCONTROL" => Some(0xA3),
        "ALT" => Some(0x12),
        "LALT" | "LEFTALT" => Some(0xA4),
        "RALT" | "RIGHTALT" => Some(0xA5),
        "CAPSLOCK" | "CAPS" => Some(0x14),
        "SPACE" => Some(0x20),
        "INSERT" => Some(0x2D),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        "PAGEUP" => Some(0x21),
        "PAGEDOWN" => Some(0x22),
        "BACKTICK" | "GRAVE" | "`" => Some(0xC0),
        "MINUS" | "-" => Some(0xBD),
        "EQUALS" | "=" => Some(0xBB),
        "LEFTBRACKET" | "[" => Some(0xDB),
        "RIGHTBRACKET" | "]" => Some(0xDD),
        "SEMICOLON" | ";" => Some(0xBA),
        "QUOTE" | "'" => Some(0xDE),
        "COMMA" | "," => Some(0xBC),
        "PERIOD" | "." => Some(0xBE),
        "SLASH" | "/" => Some(0xBF),
        "BACKSLASH" | "\\" => Some(0xDC),
        "NUMPAD0" => Some(0x60),
        "NUMPAD1" => Some(0x61),
        "NUMPAD2" => Some(0x62),
        "NUMPAD3" => Some(0x63),
        "NUMPAD4" => Some(0x64),
        "NUMPAD5" => Some(0x65),
        "NUMPAD6" => Some(0x66),
        "NUMPAD7" => Some(0x67),
        "NUMPAD8" => Some(0x68),
        "NUMPAD9" => Some(0x69),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_vk;

    #[test]
    fn parses_common_ptt_keys() {
        assert_eq!(parse_vk(""), None);
        assert_eq!(parse_vk("V"), Some(b'V' as i32));
        assert_eq!(parse_vk("v"), Some(b'V' as i32));
        assert_eq!(parse_vk("KeyT"), Some(b'T' as i32));
        assert_eq!(parse_vk("Mouse4"), Some(0x05));
        assert_eq!(parse_vk("Mouse5"), Some(0x06));
        assert_eq!(parse_vk("LeftAlt"), Some(0xA4));
        assert_eq!(parse_vk("CapsLock"), Some(0x14));
        assert_eq!(parse_vk("F13"), Some(0x7C));
        assert_eq!(parse_vk("F24"), Some(0x87));
        assert_eq!(parse_vk("F25"), None);
    }
}
