//! Terminal colour resolution: the 16 ANSI colours per theme, the 256-colour cube and ramp, and
//! the overrides programs set with OSC 4/10/11. GPUI-free so it can be unit tested.

use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

const fn rgb(hex: u32) -> Rgb {
    Rgb { r: (hex >> 16) as u8, g: (hex >> 8) as u8, b: hex as u8 }
}

/// The colours the terminal draws with when a program does not override them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub ansi: [Rgb; 16],
    pub fg: Rgb,
    pub bg: Rgb,
    pub cursor: Rgb,
}

/// ANSI colours tuned for a dark background (the VS Code terminal set).
const DARK: [Rgb; 16] = [
    rgb(0x000000), rgb(0xcd3131), rgb(0x0dbc79), rgb(0xe5e510),
    rgb(0x2472c8), rgb(0xbc3fbc), rgb(0x11a8cd), rgb(0xe5e5e5),
    rgb(0x666666), rgb(0xf14c4c), rgb(0x23d18b), rgb(0xf5f543),
    rgb(0x3b8eea), rgb(0xd670d6), rgb(0x29b8db), rgb(0xffffff),
];

/// ANSI colours readable on a light background (the VS Code light terminal set).
const LIGHT: [Rgb; 16] = [
    rgb(0x000000), rgb(0xcd3131), rgb(0x107c10), rgb(0x949800),
    rgb(0x0451a5), rgb(0xbc05bc), rgb(0x0598bc), rgb(0x555555),
    rgb(0x666666), rgb(0xcd3131), rgb(0x14ce14), rgb(0xb5ba00),
    rgb(0x0451a5), rgb(0xbc05bc), rgb(0x0598bc), rgb(0xa5a5a5),
];

impl Palette {
    pub fn new(dark: bool, fg: Rgb, bg: Rgb) -> Self {
        Self { ansi: if dark { DARK } else { LIGHT }, fg, bg, cursor: fg }
    }
}

/// Colour `i` of the xterm 256-colour table.
pub fn indexed(i: u8, p: &Palette) -> Rgb {
    match i {
        0..=15 => p.ansi[i as usize],
        16..=231 => {
            let i = i - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            Rgb { r: level(i / 36), g: level((i / 6) % 6), b: level(i % 6) }
        }
        232..=255 => {
            let v = 8 + (i - 232) * 10;
            Rgb { r: v, g: v, b: v }
        }
    }
}

fn dim(c: Rgb) -> Rgb {
    let f = |v: u8| (v as u16 * 2 / 3) as u8;
    Rgb { r: f(c.r), g: f(c.g), b: f(c.b) }
}

/// Resolve a cell colour. `overrides` are the program-set colours of the terminal (OSC 4/10/11).
pub fn resolve(color: Color, overrides: &Colors, p: &Palette) -> Rgb {
    match color {
        Color::Spec(c) => c,
        Color::Indexed(i) => overrides[i as usize].unwrap_or_else(|| indexed(i, p)),
        Color::Named(n) => {
            if let Some(c) = overrides[n] {
                return c;
            }
            let idx = n as usize;
            match n {
                NamedColor::Foreground | NamedColor::BrightForeground => p.fg,
                NamedColor::Background => p.bg,
                NamedColor::Cursor => p.cursor,
                NamedColor::DimForeground => dim(p.fg),
                _ if idx < 16 => p.ansi[idx],
                // DimBlack..DimWhite follow Cursor.
                _ => dim(p.ansi[idx - NamedColor::DimBlack as usize]),
            }
        }
    }
}

/// The colour behind an OSC 4/10/11/12 query index (0-255 table, 256 fg, 257 bg, 258 cursor).
pub fn for_index(index: usize, overrides: &Colors, p: &Palette) -> Rgb {
    match index {
        0..=255 => resolve(Color::Indexed(index as u8), overrides, p),
        256 => resolve(Color::Named(NamedColor::Foreground), overrides, p),
        257 => resolve(Color::Named(NamedColor::Background), overrides, p),
        258 => resolve(Color::Named(NamedColor::Cursor), overrides, p),
        _ => p.fg,
    }
}

/// Foreground and background for a cell after DIM, INVERSE and HIDDEN.
pub fn cell_colors(fg: Color, bg: Color, flags: Flags, overrides: &Colors, p: &Palette) -> (Rgb, Rgb) {
    let mut f = resolve(fg, overrides, p);
    let mut b = resolve(bg, overrides, p);
    if flags.contains(Flags::DIM) {
        f = dim(f);
    }
    if flags.contains(Flags::INVERSE) {
        std::mem::swap(&mut f, &mut b);
    }
    if flags.contains(Flags::HIDDEN) {
        f = b;
    }
    (f, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pal() -> Palette {
        Palette::new(true, rgb(0xdddddd), rgb(0x111111))
    }

    #[test]
    fn cube_and_ramp() {
        let p = pal();
        assert_eq!(indexed(16, &p), rgb(0x000000));
        assert_eq!(indexed(196, &p), rgb(0xff0000));
        assert_eq!(indexed(21, &p), rgb(0x0000ff));
        assert_eq!(indexed(231, &p), rgb(0xffffff));
        assert_eq!(indexed(232, &p), rgb(0x080808));
        assert_eq!(indexed(255, &p), rgb(0xeeeeee));
        assert_eq!(indexed(1, &p), DARK[1]);
    }

    #[test]
    fn named_defaults_and_overrides() {
        let p = pal();
        let mut o = Colors::default();
        assert_eq!(resolve(Color::Named(NamedColor::Foreground), &o, &p), p.fg);
        assert_eq!(resolve(Color::Named(NamedColor::Background), &o, &p), p.bg);
        assert_eq!(resolve(Color::Named(NamedColor::BrightRed), &o, &p), DARK[9]);
        assert_eq!(resolve(Color::Named(NamedColor::DimRed), &o, &p), dim(DARK[1]));
        o[NamedColor::Background] = Some(rgb(0x123456));
        assert_eq!(resolve(Color::Named(NamedColor::Background), &o, &p), rgb(0x123456));
        assert_eq!(resolve(Color::Spec(rgb(0xabcdef)), &o, &p), rgb(0xabcdef));
    }

    #[test]
    fn inverse_and_hidden() {
        let p = pal();
        let o = Colors::default();
        let fg = Color::Named(NamedColor::Foreground);
        let bg = Color::Named(NamedColor::Background);
        assert_eq!(cell_colors(fg, bg, Flags::INVERSE, &o, &p), (p.bg, p.fg));
        assert_eq!(cell_colors(fg, bg, Flags::HIDDEN, &o, &p), (p.bg, p.bg));
    }
}
