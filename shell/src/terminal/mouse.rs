//! Mouse reporting (X10/normal and SGR encodings). GPUI-free so it can be unit tested.

use super::keys::Mods;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
    /// Motion with no button held (any-event tracking).
    None,
    WheelUp,
    WheelDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Press,
    Release,
    Motion,
}

/// Encode one mouse event at zero-based cell (`col`, `line`). Returns `None` when the position
/// cannot be expressed in the legacy encoding.
pub fn encode(button: Button, kind: Kind, col: usize, line: usize, mods: Mods, sgr: bool) -> Option<Vec<u8>> {
    let mut code: u32 = match button {
        Button::Left => 0,
        Button::Middle => 1,
        Button::Right => 2,
        Button::None => 3,
        Button::WheelUp => 64,
        Button::WheelDown => 65,
    };
    if kind == Kind::Motion {
        code += 32;
    }
    if mods.shift {
        code += 4;
    }
    if mods.alt {
        code += 8;
    }
    if mods.ctrl {
        code += 16;
    }
    if sgr {
        let end = if kind == Kind::Release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{};{}{end}", col + 1, line + 1).into_bytes());
    }
    if kind == Kind::Release {
        // The legacy encoding cannot say which button went up.
        code = (code & !3) | 3;
    }
    let (x, y) = (col + 1 + 32, line + 1 + 32);
    if x > 255 || y > 255 {
        return None;
    }
    Some(vec![0x1b, b'[', b'M', (32 + code) as u8, x as u8, y as u8])
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods { ctrl: false, alt: false, shift: false };

    #[test]
    fn sgr_press_release_and_drag() {
        assert_eq!(encode(Button::Left, Kind::Press, 0, 0, NONE, true).unwrap(), b"\x1b[<0;1;1M");
        assert_eq!(encode(Button::Left, Kind::Release, 9, 4, NONE, true).unwrap(), b"\x1b[<0;10;5m");
        assert_eq!(encode(Button::Left, Kind::Motion, 2, 3, NONE, true).unwrap(), b"\x1b[<32;3;4M");
        assert_eq!(encode(Button::Right, Kind::Press, 0, 0, Mods { ctrl: true, ..NONE }, true).unwrap(), b"\x1b[<18;1;1M");
    }

    #[test]
    fn wheel() {
        assert_eq!(encode(Button::WheelUp, Kind::Press, 4, 4, NONE, true).unwrap(), b"\x1b[<64;5;5M");
        assert_eq!(encode(Button::WheelDown, Kind::Press, 0, 0, NONE, false).unwrap(), vec![0x1b, b'[', b'M', 32 + 65, 33, 33]);
    }

    #[test]
    fn legacy_encoding_and_limits() {
        assert_eq!(encode(Button::Middle, Kind::Press, 0, 0, NONE, false).unwrap(), vec![0x1b, b'[', b'M', 33, 33, 33]);
        assert_eq!(encode(Button::Left, Kind::Release, 0, 0, NONE, false).unwrap(), vec![0x1b, b'[', b'M', 35, 33, 33]);
        assert_eq!(encode(Button::Left, Kind::Press, 300, 0, NONE, false), None);
    }
}
