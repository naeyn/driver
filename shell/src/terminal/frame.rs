//! Turns visible cells into paint commands: merged background and selection rectangles and text
//! chunks of uniform style. GPUI-free so it can be unit tested.
//!
//! Chunks break at spaces, style changes and wide characters. Every chunk is painted at its own
//! column, so a glyph from a fallback font with a different advance cannot shift the rest of the
//! line, and a wide (CJK, emoji) glyph always occupies exactly two cells.

use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::Rgb;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Underline {
    None,
    Single,
    Double,
    Curl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    pub fg: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub underline: Underline,
    pub strike: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextChunk {
    pub line: usize,
    pub col: usize,
    pub text: String,
    pub style: Style,
    /// A single double-width character.
    pub wide: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub line: usize,
    pub col: usize,
    pub cols: usize,
    pub color: Rgb,
}

#[derive(Default, Debug)]
pub struct Frame {
    pub backgrounds: Vec<Rect>,
    /// Selected cells (colour unused; painted with the theme's selection colour).
    pub selection: Vec<Rect>,
    pub chunks: Vec<TextChunk>,
}

pub struct FrameBuilder {
    default_bg: Rgb,
    frame: Frame,
    chunk: Option<TextChunk>,
    chunk_end: usize,
    bg: Option<Rect>,
    sel: Option<Rect>,
}

/// One visible cell with colours already resolved.
pub struct CellIn<'a> {
    pub line: usize,
    pub col: usize,
    pub c: char,
    pub zerowidth: &'a [char],
    pub fg: Rgb,
    pub bg: Rgb,
    pub flags: Flags,
    pub selected: bool,
}

fn extend(slot: &mut Option<Rect>, out: &mut Vec<Rect>, line: usize, col: usize, cols: usize, color: Rgb) {
    if let Some(r) = slot {
        if r.line == line && r.col + r.cols == col && r.color == color {
            r.cols += cols;
            return;
        }
        out.push(*r);
    }
    *slot = Some(Rect { line, col, cols, color });
}

pub fn style_of(fg: Rgb, flags: Flags) -> Style {
    let underline = if flags.contains(Flags::UNDERCURL) {
        Underline::Curl
    } else if flags.contains(Flags::DOUBLE_UNDERLINE) {
        Underline::Double
    } else if flags.intersects(Flags::UNDERLINE | Flags::DOTTED_UNDERLINE | Flags::DASHED_UNDERLINE) {
        Underline::Single
    } else {
        Underline::None
    };
    Style {
        fg,
        bold: flags.contains(Flags::BOLD),
        italic: flags.contains(Flags::ITALIC),
        underline,
        strike: flags.contains(Flags::STRIKEOUT),
    }
}

impl FrameBuilder {
    pub fn new(default_bg: Rgb) -> Self {
        Self { default_bg, frame: Frame::default(), chunk: None, chunk_end: 0, bg: None, sel: None }
    }

    fn flush_chunk(&mut self) {
        if let Some(c) = self.chunk.take() {
            self.frame.chunks.push(c);
        }
    }

    /// Cells must arrive in reading order (line by line, left to right).
    pub fn push(&mut self, cell: CellIn<'_>) {
        if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            // Covered by the wide character before it (or blank padding at a line end).
            if cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                self.flush_chunk();
            }
            return;
        }
        let wide = cell.flags.contains(Flags::WIDE_CHAR);
        let width = if wide { 2 } else { 1 };
        if cell.bg != self.default_bg {
            extend(&mut self.bg, &mut self.frame.backgrounds, cell.line, cell.col, width, cell.bg);
        }
        if cell.selected {
            extend(&mut self.sel, &mut self.frame.selection, cell.line, cell.col, width, self.default_bg);
        }

        let style = style_of(cell.fg, cell.flags);
        let blank = (cell.c == ' ' || cell.c == '\t' || cell.c == '\0') && cell.zerowidth.is_empty();
        // Blank cells draw nothing unless a line decoration has to show through them.
        if (blank && style.underline == Underline::None && !style.strike) || cell.flags.contains(Flags::HIDDEN) {
            self.flush_chunk();
            return;
        }
        let ch = if blank { ' ' } else { cell.c };
        let continues = matches!(&self.chunk, Some(c) if !c.wide && c.line == cell.line && self.chunk_end == cell.col && c.style == style);
        if wide || !continues {
            self.flush_chunk();
            self.chunk = Some(TextChunk { line: cell.line, col: cell.col, text: String::new(), style, wide });
        }
        let chunk = self.chunk.as_mut().expect("chunk just ensured");
        chunk.text.push(ch);
        chunk.text.extend(cell.zerowidth.iter());
        self.chunk_end = cell.col + width;
        if wide {
            self.flush_chunk();
        }
    }

    pub fn finish(mut self) -> Frame {
        self.flush_chunk();
        if let Some(r) = self.bg.take() {
            self.frame.backgrounds.push(r);
        }
        if let Some(r) = self.sel.take() {
            self.frame.selection.push(r);
        }
        self.frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BG: Rgb = Rgb { r: 0, g: 0, b: 0 };
    const FG: Rgb = Rgb { r: 200, g: 200, b: 200 };
    const RED: Rgb = Rgb { r: 200, g: 0, b: 0 };

    fn cell(line: usize, col: usize, c: char) -> CellIn<'static> {
        CellIn { line, col, c, zerowidth: &[], fg: FG, bg: BG, flags: Flags::empty(), selected: false }
    }

    fn build(cells: Vec<CellIn<'static>>) -> Frame {
        let mut b = FrameBuilder::new(BG);
        for c in cells {
            b.push(c);
        }
        b.finish()
    }

    fn row(line: usize, s: &str) -> Vec<CellIn<'static>> {
        s.chars().enumerate().map(|(i, c)| cell(line, i, c)).collect()
    }

    #[test]
    fn words_become_chunks_at_their_columns() {
        let f = build(row(0, "ls  -la"));
        let got: Vec<_> = f.chunks.iter().map(|c| (c.col, c.text.as_str())).collect();
        assert_eq!(got, vec![(0, "ls"), (4, "-la")]);
        assert!(f.backgrounds.is_empty());
    }

    #[test]
    fn style_changes_split_chunks_and_lines_never_join() {
        let mut cells = row(0, "ab");
        cells[1].fg = RED;
        cells.extend(row(1, "c"));
        let f = build(cells);
        let got: Vec<_> = f.chunks.iter().map(|c| (c.line, c.col, c.text.clone())).collect();
        assert_eq!(got, vec![(0, 0, "a".into()), (0, 1, "b".into()), (1, 0, "c".into())]);
    }

    #[test]
    fn backgrounds_merge_per_line_and_colour() {
        let mut cells = row(0, "abcd");
        for c in &mut cells[0..3] {
            c.bg = RED;
        }
        let mut next = row(1, "e");
        next[0].bg = RED;
        cells.extend(next);
        let f = build(cells);
        assert_eq!(
            f.backgrounds,
            vec![Rect { line: 0, col: 0, cols: 3, color: RED }, Rect { line: 1, col: 0, cols: 1, color: RED }]
        );
    }

    #[test]
    fn wide_characters_stand_alone_and_cover_two_cells() {
        let mut cells = vec![cell(0, 0, 'a'), cell(0, 1, '漢'), cell(0, 2, ' '), cell(0, 3, 'b')];
        cells[1].flags = Flags::WIDE_CHAR;
        cells[1].bg = RED;
        cells[2].flags = Flags::WIDE_CHAR_SPACER;
        let f = build(cells);
        let got: Vec<_> = f.chunks.iter().map(|c| (c.col, c.text.clone(), c.wide)).collect();
        assert_eq!(got, vec![(0, "a".into(), false), (1, "漢".into(), true), (3, "b".into(), false)]);
        assert_eq!(f.backgrounds, vec![Rect { line: 0, col: 1, cols: 2, color: RED }]);
    }

    #[test]
    fn underlined_spaces_are_drawn_and_selection_is_collected() {
        let mut cells = row(0, "a b");
        for c in &mut cells {
            c.flags = Flags::UNDERLINE;
            c.selected = true;
        }
        let f = build(cells);
        assert_eq!(f.chunks.len(), 1);
        assert_eq!(f.chunks[0].text, "a b");
        assert_eq!(f.selection.len(), 1);
        assert_eq!(f.selection[0].cols, 3);
    }

    #[test]
    fn combining_marks_stay_with_their_base() {
        let mut c = cell(0, 0, 'e');
        c.zerowidth = &['\u{301}'];
        let f = build(vec![c, cell(0, 1, 'x')]);
        assert_eq!(f.chunks[0].text, "e\u{301}x");
    }
}
