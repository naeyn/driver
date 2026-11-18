//! Keystrokes to PTY bytes, xterm conventions. GPUI-free so it can be unit tested.
//!
//! Printable text (including Shift and AltGr variants and IME commits) does not go through here:
//! it arrives through the platform text input path. This module only encodes keys the terminal
//! has to translate itself: cursor and editing keys, function keys, Ctrl and Alt combinations.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modes {
    /// DECCKM: cursor keys send SS3 sequences.
    pub app_cursor: bool,
}

/// xterm modifier parameter: 1 + shift + 2*alt + 4*ctrl.
fn modifier_param(m: Mods) -> u8 {
    1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.ctrl as u8
}

/// Control byte for Ctrl+`key`, following the classic VT mapping.
fn ctrl_byte(key: &str) -> Option<u8> {
    let mut chars = key.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(match c {
        'a'..='z' => c as u8 - b'a' + 1,
        'A'..='Z' => c as u8 - b'A' + 1,
        '@' | '2' | ' ' => 0x00,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '7' | '-' | '/' => 0x1f,
        '8' | '?' => 0x7f,
        _ => return None,
    })
}

/// Bytes for a key press, or `None` when the key produces plain text that the text input path
/// delivers (or is not something a terminal sends at all).
///
/// `key` is GPUI's key name ("a", "enter", "up", "f5", ...). `key_char` is the character the key
/// would type with the current modifiers, used for Alt+character.
pub fn encode(key: &str, key_char: Option<&str>, mods: Mods, modes: Modes) -> Option<Vec<u8>> {
    let m = modifier_param(mods);
    let modified = m > 1;
    let csi = |s: String| format!("\x1b[{s}").into_bytes();
    let cursor = |c: char| {
        if modified {
            csi(format!("1;{m}{c}"))
        } else if modes.app_cursor {
            format!("\x1bO{c}").into_bytes()
        } else {
            csi(c.to_string())
        }
    };
    let tilde = |n: u8| if modified { csi(format!("{n};{m}~")) } else { csi(format!("{n}~")) };
    let ss3 = |c: char| if modified { csi(format!("1;{m}{c}")) } else { format!("\x1bO{c}").into_bytes() };
    let alt = |bytes: &[u8]| {
        let mut v = Vec::with_capacity(bytes.len() + 1);
        if mods.alt {
            v.push(0x1b);
        }
        v.extend_from_slice(bytes);
        v
    };
    Some(match key {
        "up" => cursor('A'),
        "down" => cursor('B'),
        "right" => cursor('C'),
        "left" => cursor('D'),
        "home" => cursor('H'),
        "end" => cursor('F'),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => ss3('P'),
        "f2" => ss3('Q'),
        "f3" => ss3('R'),
        "f4" => ss3('S'),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        "enter" => alt(b"\r"),
        "tab" if mods.shift => csi("Z".into()),
        "tab" => alt(b"\t"),
        "escape" => alt(b"\x1b"),
        "backspace" if mods.ctrl => alt(b"\x08"),
        "backspace" => alt(b"\x7f"),
        "space" if mods.ctrl => alt(&[0]),
        "space" if mods.alt => b"\x1b ".to_vec(),
        "space" => return None,
        k if mods.ctrl => alt(&[ctrl_byte(k)?]),
        k if mods.alt => {
            // Alt+character: ESC prefix, the character as typed (Shift respected).
            let text = key_char.unwrap_or(k);
            if text.chars().count() != 1 {
                return None;
            }
            let mut v = vec![0x1b];
            v.extend_from_slice(text.as_bytes());
            v
        }
        _ => return None,
    })
}

/// Text pasted into the terminal: bracketed when the application asked for it, otherwise with
/// line endings turned into carriage returns like a typed Enter.
pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        // Strip ESC so pasted text cannot end the bracket early.
        let clean: String = text.chars().filter(|&c| c != '\x1b').collect();
        let mut v = b"\x1b[200~".to_vec();
        v.extend_from_slice(clean.as_bytes());
        v.extend_from_slice(b"\x1b[201~");
        v
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods { ctrl: false, alt: false, shift: false };
    const CTRL: Mods = Mods { ctrl: true, alt: false, shift: false };
    const ALT: Mods = Mods { ctrl: false, alt: true, shift: false };
    const SHIFT: Mods = Mods { ctrl: false, alt: false, shift: true };

    fn enc(key: &str, mods: Mods) -> Option<Vec<u8>> {
        encode(key, None, mods, Modes::default())
    }

    #[test]
    fn plain_text_goes_through_text_input() {
        assert_eq!(enc("a", NONE), None);
        assert_eq!(enc("a", SHIFT), None);
        assert_eq!(enc("space", NONE), None);
        assert_eq!(enc("1", NONE), None);
    }

    #[test]
    fn control_characters() {
        assert_eq!(enc("c", CTRL), Some(vec![3]));
        assert_eq!(enc("a", CTRL), Some(vec![1]));
        assert_eq!(enc("z", CTRL), Some(vec![26]));
        assert_eq!(enc("[", CTRL), Some(vec![0x1b]));
        assert_eq!(enc("space", CTRL), Some(vec![0]));
        assert_eq!(enc("/", CTRL), Some(vec![0x1f]));
        assert_eq!(enc("c", Mods { ctrl: true, alt: true, shift: false }), Some(vec![0x1b, 3]));
        assert_eq!(enc("f13", CTRL), None);
    }

    #[test]
    fn editing_keys() {
        assert_eq!(enc("enter", NONE), Some(b"\r".to_vec()));
        assert_eq!(enc("enter", ALT), Some(b"\x1b\r".to_vec()));
        assert_eq!(enc("backspace", NONE), Some(vec![0x7f]));
        assert_eq!(enc("backspace", CTRL), Some(vec![0x08]));
        assert_eq!(enc("tab", NONE), Some(b"\t".to_vec()));
        assert_eq!(enc("tab", SHIFT), Some(b"\x1b[Z".to_vec()));
        assert_eq!(enc("escape", NONE), Some(b"\x1b".to_vec()));
        assert_eq!(enc("delete", NONE), Some(b"\x1b[3~".to_vec()));
        assert_eq!(enc("pageup", NONE), Some(b"\x1b[5~".to_vec()));
    }

    #[test]
    fn cursor_keys_follow_decckm_and_modifiers() {
        assert_eq!(enc("up", NONE), Some(b"\x1b[A".to_vec()));
        assert_eq!(encode("up", None, NONE, Modes { app_cursor: true }), Some(b"\x1bOA".to_vec()));
        assert_eq!(enc("left", CTRL), Some(b"\x1b[1;5D".to_vec()));
        assert_eq!(enc("right", SHIFT), Some(b"\x1b[1;2C".to_vec()));
        assert_eq!(encode("home", None, NONE, Modes { app_cursor: true }), Some(b"\x1bOH".to_vec()));
        assert_eq!(enc("end", NONE), Some(b"\x1b[F".to_vec()));
    }

    #[test]
    fn function_keys() {
        assert_eq!(enc("f1", NONE), Some(b"\x1bOP".to_vec()));
        assert_eq!(enc("f1", SHIFT), Some(b"\x1b[1;2P".to_vec()));
        assert_eq!(enc("f5", NONE), Some(b"\x1b[15~".to_vec()));
        assert_eq!(enc("f12", CTRL), Some(b"\x1b[24;5~".to_vec()));
    }

    #[test]
    fn alt_characters_use_the_typed_character() {
        assert_eq!(encode("b", Some("b"), ALT, Modes::default()), Some(b"\x1bb".to_vec()));
        assert_eq!(encode("b", Some("B"), Mods { alt: true, shift: true, ctrl: false }, Modes::default()), Some(b"\x1bB".to_vec()));
        assert_eq!(enc("space", ALT), Some(b"\x1b ".to_vec()));
    }

    #[test]
    fn paste_modes() {
        assert_eq!(paste_bytes("a\r\nb\nc", false), b"a\rb\rc".to_vec());
        assert_eq!(paste_bytes("x\x1by", true), b"\x1b[200~xy\x1b[201~".to_vec());
    }
}
