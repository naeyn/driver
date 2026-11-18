//! One terminal: a shell on a PTY, keyboard and mouse translation, selection and clipboard, and a
//! custom element that paints the grid.
//!
//! Text typed on the keyboard (including AltGr and IME commits) arrives through the platform text
//! input path ([`EntityInputHandler::replace_text_in_range`]). Keys that need translation
//! (Enter, arrows, Ctrl and Alt combinations, function keys) are encoded in `on_key_down` and
//! stop propagation, which on Windows also keeps the platform from producing a character for them.

use std::ops::Range;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use alacritty_terminal::event::Event as TermEvent;
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::index::{Column, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{TermMode, point_to_viewport, viewport_to_point};
use alacritty_terminal::vte::ansi::{Color as AnsiColor, CursorShape, NamedColor, Rgb};
use futures::StreamExt as _;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::colors::{self, Palette};
use super::frame::{CellIn, FrameBuilder, Style as CellStyle, Underline, style_of};
use super::keys::{self, Mods, Modes};
use super::mouse::{self, Button, Kind};
use super::pty::{GridSize, Pty};
use crate::actions::{TermCopy, TermPaste};

const FONT_SIZE: f32 = 13.;
const LINE_HEIGHT: f32 = 1.3;
const PAD_X: f32 = 8.;
const PAD_Y: f32 = 4.;

pub enum TerminalEvent {
    TitleChanged,
    Exited,
    CloseRequested,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The shell ended; the exit code when the platform reported one.
    Code(Option<i32>),
    SpawnFailed(String),
}

/// Where the grid was last painted, for mapping mouse positions to cells.
#[derive(Clone, Copy, Debug)]
struct Geometry {
    origin: Point<Pixels>,
    cell: Size<Pixels>,
    cols: usize,
    rows: usize,
}

pub struct TerminalView {
    focus: FocusHandle,
    pty: Option<Pty>,
    /// Title set by the program (OSC 0/2).
    title: Option<SharedString>,
    exit: Option<Exit>,
    geometry: Option<Geometry>,
    cursor_bounds: Option<Bounds<Pixels>>,
    palette: Palette,
    selecting: bool,
    /// Button held while the program has mouse reporting on.
    held: Option<Button>,
    last_cell: Option<(usize, usize)>,
    scroll_lines: f32,
    _tasks: Vec<Task<()>>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<TerminalEvent> for TerminalView {}

fn rgb_of(h: Hsla) -> Rgb {
    let c = Rgba::from(h);
    let f = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
    Rgb { r: f(c.r), g: f(c.g), b: f(c.b) }
}

fn hsla_of(c: Rgb) -> Hsla {
    Rgba { r: c.r as f32 / 255., g: c.g as f32 / 255., b: c.b as f32 / 255., a: 1. }.into()
}

fn mods_of(m: &Modifiers) -> Mods {
    Mods { ctrl: m.control, alt: m.alt, shift: m.shift }
}

fn button_of(b: MouseButton) -> Option<Button> {
    match b {
        MouseButton::Left => Some(Button::Left),
        MouseButton::Middle => Some(Button::Middle),
        MouseButton::Right => Some(Button::Right),
        _ => None,
    }
}

/// Cascadia Mono when installed (the Windows Terminal font), else the theme's monospace font.
fn terminal_font_family(cx: &App) -> SharedString {
    static CASCADIA: OnceLock<bool> = OnceLock::new();
    let has = *CASCADIA.get_or_init(|| cx.text_system().all_font_names().iter().any(|n| n == "Cascadia Mono"));
    if has { "Cascadia Mono".into() } else { cx.theme().mono_font_family.clone() }
}

fn palette_for(cx: &App) -> Palette {
    let t = cx.theme();
    Palette::new(t.is_dark(), rgb_of(t.foreground), rgb_of(t.background))
}

impl TerminalView {
    pub fn new(cwd: &Path, cmd: Option<&str>, size: GridSize, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        let mut tasks = Vec::new();
        let (pty, exit) = match Pty::spawn(cwd, cmd, size) {
            Ok((pty, mut rx)) => {
                tasks.push(cx.spawn(async move |this, cx| {
                    while let Some(first) = rx.next().await {
                        let mut batch = vec![first];
                        while let Ok(ev) = rx.try_recv() {
                            batch.push(ev);
                        }
                        if this.update(cx, |this, cx| this.on_events(batch, cx)).is_err() {
                            break;
                        }
                        // Coalesce redraws while output streams (at most ~120 per second).
                        cx.background_executor().timer(Duration::from_millis(8)).await;
                    }
                }));
                (Some(pty), None)
            }
            Err(e) => (None, Some(Exit::SpawnFailed(e.to_string()))),
        };
        let subs = vec![
            cx.on_focus(&focus, window, |this, _, cx| this.focus_changed(true, cx)),
            cx.on_blur(&focus, window, |this, _, cx| this.focus_changed(false, cx)),
        ];
        Self {
            focus,
            pty,
            title: None,
            exit,
            geometry: None,
            cursor_bounds: None,
            palette: palette_for(cx),
            selecting: false,
            held: None,
            last_cell: None,
            scroll_lines: 0.,
            _tasks: tasks,
            _subs: subs,
        }
    }

    pub fn title(&self) -> Option<&SharedString> {
        self.title.as_ref()
    }

    pub fn exit(&self) -> Option<&Exit> {
        self.exit.as_ref()
    }

    pub fn grid_size(&self) -> Option<GridSize> {
        self.pty.as_ref().map(|p| p.size())
    }

    fn mode(&self) -> TermMode {
        self.pty.as_ref().map(|p| *p.term.lock().mode()).unwrap_or(TermMode::empty())
    }

    fn on_events(&mut self, events: Vec<TermEvent>, cx: &mut Context<Self>) {
        let was_running = self.exit.is_none();
        let mut redraw = false;
        for ev in events {
            match ev {
                TermEvent::Wakeup | TermEvent::MouseCursorDirty | TermEvent::CursorBlinkingChange => redraw = true,
                TermEvent::Title(t) => {
                    self.title = Some(t.into());
                    cx.emit(TerminalEvent::TitleChanged);
                }
                TermEvent::ResetTitle => {
                    self.title = None;
                    cx.emit(TerminalEvent::TitleChanged);
                }
                TermEvent::ClipboardStore(_, text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
                TermEvent::ClipboardLoad(_, format) => {
                    let text = cx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default();
                    self.write(format(&text).into_bytes());
                }
                TermEvent::ColorRequest(index, format) => {
                    if let Some(pty) = &self.pty {
                        let rgb = colors::for_index(index, pty.term.lock().colors(), &self.palette);
                        self.write(format(rgb).into_bytes());
                    }
                }
                TermEvent::PtyWrite(text) => self.write(text.into_bytes()),
                TermEvent::TextAreaSizeRequest(format) => {
                    if let Some(pty) = &self.pty {
                        let reply = format(pty.size().into());
                        self.write(reply.into_bytes());
                    }
                }
                TermEvent::Bell => {}
                TermEvent::ChildExit(status) => self.exit = Some(Exit::Code(status.code())),
                TermEvent::Exit => {
                    if self.exit.is_none() {
                        self.exit = Some(Exit::Code(None));
                    }
                }
            }
        }
        if was_running && self.exit.is_some() {
            cx.emit(TerminalEvent::Exited);
            redraw = true;
        }
        if redraw {
            cx.notify();
        }
    }

    /// Bytes generated by the terminal itself (replies to queries).
    fn write(&self, bytes: Vec<u8>) {
        if let Some(pty) = &self.pty {
            pty.write(bytes);
        }
    }

    /// User input: jumps back to the live screen and drops the selection, like other terminals.
    fn input(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if self.exit.is_some() {
            return;
        }
        let Some(pty) = &self.pty else { return };
        {
            let mut term = pty.term.lock();
            if term.grid().display_offset() != 0 {
                term.scroll_display(Scroll::Bottom);
            }
            term.selection = None;
        }
        pty.write(bytes);
        cx.notify();
    }

    fn has_selection(&self) -> bool {
        self.pty.as_ref().is_some_and(|p| p.term.lock().selection.as_ref().is_some_and(|s| !s.is_empty()))
    }

    /// Copy the selection to the clipboard and clear it. False when nothing is selected.
    pub fn copy(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(pty) = &self.pty else { return false };
        let text = {
            let mut term = pty.term.lock();
            let text = term.selection_to_string();
            term.selection = None;
            text
        };
        match text.filter(|t| !t.is_empty()) {
            Some(t) => {
                cx.write_to_clipboard(ClipboardItem::new_string(t));
                cx.notify();
                true
            }
            None => false,
        }
    }

    pub fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) else { return };
        let bracketed = self.mode().contains(TermMode::BRACKETED_PASTE);
        self.input(keys::paste_bytes(&text, bracketed), cx);
    }

    fn focus_changed(&mut self, focused: bool, cx: &mut Context<Self>) {
        if let Some(pty) = &self.pty {
            let report = {
                let mut term = pty.term.lock();
                term.is_focused = focused;
                term.mode().contains(TermMode::FOCUS_IN_OUT)
            };
            if report && self.exit.is_none() {
                pty.write(if focused { b"\x1b[I".to_vec() } else { b"\x1b[O".to_vec() });
            }
        }
        cx.notify();
    }

    fn on_key_down(&mut self, e: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let ks = &e.keystroke;
        let m = ks.modifiers;
        // Windows key combos belong to the OS; AltGr characters come through text input.
        if m.platform || m.function || e.prefer_character_input {
            return;
        }
        if self.exit.is_some() {
            if ks.key == "enter" {
                cx.emit(TerminalEvent::CloseRequested);
                cx.stop_propagation();
            }
            return;
        }
        let Some(pty) = &self.pty else { return };
        let key = ks.key.as_str();
        // Alt+F4 still closes the window.
        if m.alt && key == "f4" {
            return;
        }
        if m.shift && !m.control && !m.alt && (key == "pageup" || key == "pagedown") {
            pty.term.lock().scroll_display(if key == "pageup" { Scroll::PageUp } else { Scroll::PageDown });
            cx.notify();
            cx.stop_propagation();
            return;
        }
        // Windows Terminal conventions: Ctrl+C copies when there is a selection, Ctrl+V pastes.
        if m.control && !m.alt && !m.shift {
            if key == "c" && self.has_selection() {
                self.copy(cx);
                cx.stop_propagation();
                return;
            }
            if key == "v" {
                self.paste(cx);
                cx.stop_propagation();
                return;
            }
        }
        let modes = Modes { app_cursor: self.mode().contains(TermMode::APP_CURSOR) };
        if let Some(bytes) = keys::encode(key, ks.key_char.as_deref(), mods_of(&m), modes) {
            self.input(bytes, cx);
            cx.stop_propagation();
        }
    }

    /// Viewport cell under `pos`, clamped to the grid, and the half of the cell it is in.
    fn cell_at(&self, pos: Point<Pixels>) -> Option<(usize, usize, Side)> {
        let g = self.geometry?;
        let x = (pos.x - g.origin.x).as_f32() / g.cell.width.as_f32();
        let y = (pos.y - g.origin.y).as_f32() / g.cell.height.as_f32();
        let col = (x.max(0.).floor() as usize).min(g.cols.saturating_sub(1));
        let line = (y.max(0.).floor() as usize).min(g.rows.saturating_sub(1));
        let side = if x < 0. {
            Side::Left
        } else if x >= g.cols as f32 || x.fract() >= 0.5 {
            Side::Right
        } else {
            Side::Left
        };
        Some((col, line, side))
    }

    fn report(&self, button: Button, kind: Kind, col: usize, line: usize, mods: Mods, mode: TermMode) {
        if let Some(bytes) = mouse::encode(button, kind, col, line, mods, mode.contains(TermMode::SGR_MOUSE)) {
            self.write(bytes);
        }
    }

    fn mouse_down(&mut self, e: &MouseDownEvent, cx: &mut Context<Self>) {
        if self.pty.is_none() || self.exit.is_some() {
            return;
        }
        let Some((col, line, side)) = self.cell_at(e.position) else { return };
        let mode = self.mode();
        // Shift bypasses mouse reporting so text can always be selected.
        if mode.intersects(TermMode::MOUSE_MODE) && !e.modifiers.shift {
            if let Some(button) = button_of(e.button) {
                self.held = Some(button);
                self.last_cell = Some((col, line));
                self.report(button, Kind::Press, col, line, mods_of(&e.modifiers), mode);
            }
            return;
        }
        match e.button {
            MouseButton::Left => {
                let pty = self.pty.as_ref().expect("checked above");
                let mut term = pty.term.lock();
                let point = viewport_to_point(term.grid().display_offset(), GridPoint::new(line, Column(col)));
                let ty = match e.click_count {
                    0 | 1 => SelectionType::Simple,
                    2 => SelectionType::Semantic,
                    _ => SelectionType::Lines,
                };
                match term.selection.as_mut() {
                    Some(sel) if e.modifiers.shift && ty == SelectionType::Simple => sel.update(point, side),
                    _ => term.selection = Some(Selection::new(ty, point, side)),
                }
                drop(term);
                self.selecting = true;
                cx.notify();
            }
            // Right click: copy the selection, or paste when there is none (Windows Terminal).
            MouseButton::Right
                if !self.copy(cx) => {
                    self.paste(cx);
                }
            _ => {}
        }
    }

    fn mouse_move(&mut self, e: &MouseMoveEvent, hovered: bool, cx: &mut Context<Self>) {
        let Some(pty) = &self.pty else { return };
        if self.selecting {
            if e.pressed_button != Some(MouseButton::Left) {
                self.selecting = false;
                return;
            }
            let Some(g) = self.geometry else { return };
            let Some((col, line, side)) = self.cell_at(e.position) else { return };
            let mut term = pty.term.lock();
            // Dragging past the top or bottom edge scrolls the scrollback.
            if e.position.y < g.origin.y {
                term.scroll_display(Scroll::Delta(1));
            } else if e.position.y > g.origin.y + g.cell.height * g.rows as f32 {
                term.scroll_display(Scroll::Delta(-1));
            }
            let point = viewport_to_point(term.grid().display_offset(), GridPoint::new(line, Column(col)));
            if let Some(sel) = term.selection.as_mut() {
                sel.update(point, side);
            }
            drop(term);
            cx.notify();
            return;
        }
        let mode = self.mode();
        if !mode.intersects(TermMode::MOUSE_MODE) {
            return;
        }
        let button = match self.held {
            Some(b) if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) => b,
            None if hovered && mode.contains(TermMode::MOUSE_MOTION) => Button::None,
            _ => return,
        };
        let Some((col, line, _)) = self.cell_at(e.position) else { return };
        if self.last_cell == Some((col, line)) {
            return;
        }
        self.last_cell = Some((col, line));
        self.report(button, Kind::Motion, col, line, mods_of(&e.modifiers), mode);
    }

    fn mouse_up(&mut self, e: &MouseUpEvent, cx: &mut Context<Self>) {
        let Some(pty) = &self.pty else { return };
        if self.selecting {
            self.selecting = false;
            let mut term = pty.term.lock();
            if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
                term.selection = None;
            }
            drop(term);
            cx.notify();
            return;
        }
        if let Some(button) = self.held.take() {
            let mode = self.mode();
            if mode.intersects(TermMode::MOUSE_MODE) {
                if let Some((col, line, _)) = self.cell_at(e.position) {
                    self.report(button, Kind::Release, col, line, mods_of(&e.modifiers), mode);
                }
            }
        }
    }

    fn scroll(&mut self, e: &ScrollEvent, cx: &mut Context<Self>) {
        let Some(g) = self.geometry else { return };
        let Some(pty) = &self.pty else { return };
        let lh = g.cell.height;
        self.scroll_lines += e.delta.pixel_delta(lh).y.as_f32() / lh.as_f32();
        let lines = self.scroll_lines.trunc() as i32;
        if lines == 0 {
            return;
        }
        self.scroll_lines -= lines as f32;
        let mode = self.mode();
        let up = lines > 0;
        if mode.intersects(TermMode::MOUSE_MODE) && !e.modifiers.shift && self.exit.is_none() {
            let Some((col, line, _)) = self.cell_at(e.position) else { return };
            let button = if up { Button::WheelUp } else { Button::WheelDown };
            for _ in 0..lines.abs() {
                self.report(button, Kind::Press, col, line, mods_of(&e.modifiers), mode);
            }
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) && !e.modifiers.shift {
            // Full-screen programs without mouse support get arrow keys (less, man, editors).
            let app = mode.contains(TermMode::APP_CURSOR);
            let seq: &[u8] = match (up, app) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            self.write(seq.repeat(lines.unsigned_abs() as usize));
        } else {
            pty.term.lock().scroll_display(Scroll::Delta(lines));
            cx.notify();
        }
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(&mut self, _: Range<usize>, _: &mut Option<Range<usize>>, _: &mut Window, _: &mut Context<Self>) -> Option<String> {
        None
    }
    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        None
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        None
    }
    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {}
    fn replace_text_in_range(&mut self, _: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        self.input(text.as_bytes().to_vec(), cx);
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        // IME composition is shown by the IME window; only the committed text is sent.
    }
    fn bounds_for_range(&mut self, _: Range<usize>, _: Bounds<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<Bounds<Pixels>> {
        self.cursor_bounds
    }
    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.palette = palette_for(cx);
        let theme = cx.theme();
        let footer = self.exit.as_ref().map(|exit| match exit {
            Exit::Code(Some(code)) => format!("Process exited with code {code}. Press Enter to close this tab."),
            Exit::Code(None) => "Process exited. Press Enter to close this tab.".to_string(),
            Exit::SpawnFailed(err) => format!("Could not start the shell: {err}"),
        });
        let element = TerminalElement {
            view: cx.entity(),
            focus: self.focus.clone(),
            family: terminal_font_family(cx),
            palette: self.palette,
            selection: theme.selection,
        };
        v_flex()
            .id("terminal")
            .key_context("Terminal")
            .track_focus(&self.focus)
            .size_full()
            .bg(theme.background)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(|this, _: &TermCopy, _, cx| {
                this.copy(cx);
            }))
            .on_action(cx.listener(|this, _: &TermPaste, _, cx| this.paste(cx)))
            .child(element)
            .children(footer.map(|text| {
                h_flex()
                    .flex_none()
                    .px_3()
                    .py_1()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(text)
            }))
    }
}

struct TerminalElement {
    view: Entity<TerminalView>,
    focus: FocusHandle,
    family: SharedString,
    palette: Palette,
    selection: Hsla,
}

struct CursorPaint {
    bounds: Bounds<Pixels>,
    shape: CursorShape,
    color: Hsla,
    /// The character under a block cursor, in the cell's background colour.
    text: Option<ShapedLine>,
}

struct PaintState {
    hitbox: Hitbox,
    background: Hsla,
    rects: Vec<(Bounds<Pixels>, Hsla)>,
    lines: Vec<(Point<Pixels>, ShapedLine)>,
    cursor: Option<CursorPaint>,
    line_height: Pixels,
    mouse_mode: bool,
}

impl IntoElement for TerminalElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

fn font_for(family: &SharedString, bold: bool, italic: bool) -> Font {
    let mut f = font(family.clone());
    if bold {
        f.weight = FontWeight::BOLD;
    }
    if italic {
        f.style = FontStyle::Italic;
    }
    f
}

fn text_run(family: &SharedString, style: &CellStyle, len: usize, color: Hsla) -> TextRun {
    let decoration = hsla_of(style.fg);
    TextRun {
        len,
        font: font_for(family, style.bold, style.italic),
        color,
        background_color: None,
        underline: (style.underline != Underline::None).then_some(UnderlineStyle {
            thickness: px(1.),
            color: Some(decoration),
            wavy: style.underline == Underline::Curl,
        }),
        strikethrough: style.strike.then_some(StrikethroughStyle { thickness: px(1.), color: Some(decoration) }),
    }
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = PaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let base = Style::default();
        let style = Style {
            flex_grow: 1.,
            flex_shrink: 1.,
            flex_basis: px(0.).into(),
            size: Size { width: relative(1.).into(), ..base.size },
            min_size: Size { height: px(0.).into(), ..base.min_size },
            ..base
        };
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> PaintState {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let ts = window.text_system().clone();
        let font_size = px(FONT_SIZE);
        let base = font(self.family.clone());
        let font_id = ts.resolve_font(&base);
        let cell_w = ts.advance(font_id, font_size, 'm').map(|s| s.width).unwrap_or(px(FONT_SIZE * 0.6));
        let line_h = (font_size * LINE_HEIGHT).round();
        let origin = bounds.origin + point(px(PAD_X), px(PAD_Y));
        let cols = (((bounds.size.width - px(PAD_X * 2.)).as_f32() / cell_w.as_f32()).floor().max(2.)) as usize;
        let rows = (((bounds.size.height - px(PAD_Y * 2.)).as_f32() / line_h.as_f32()).floor().max(1.)) as usize;
        let scale = window.scale_factor();
        let geometry = Geometry { origin, cell: size(cell_w, line_h), cols, rows };
        let grid = GridSize {
            cols: cols.min(u16::MAX as usize) as u16,
            rows: rows.min(u16::MAX as usize) as u16,
            cell_w: (cell_w.as_f32() * scale).round() as u16,
            cell_h: (line_h.as_f32() * scale).round() as u16,
        };
        let focused = self.focus.is_focused(window);
        let (term, exited) = self.view.update(cx, |v, _| {
            v.geometry = Some(geometry);
            if let Some(pty) = v.pty.as_mut() {
                pty.resize(grid);
            }
            (v.pty.as_ref().map(|p| p.term.clone()), v.exit.is_some())
        });

        let p = self.palette;
        let mut state = PaintState {
            hitbox,
            background: hsla_of(p.bg),
            rects: Vec::new(),
            lines: Vec::new(),
            cursor: None,
            line_height: line_h,
            mouse_mode: false,
        };
        let Some(term) = term else { return state };

        // Copy what is visible under the lock; shape text after releasing it so the reader
        // thread is never blocked on font work.
        let (frame, default_bg, cursor, cursor_color, mode) = {
            let term = term.lock();
            let content = term.renderable_content();
            let offset = content.display_offset;
            let default_bg = colors::resolve(AnsiColor::Named(NamedColor::Background), content.colors, &p);
            let cursor_color = colors::resolve(AnsiColor::Named(NamedColor::Cursor), content.colors, &p);
            let cursor_point = content.cursor.point;
            let cursor_shape = content.cursor.shape;
            let selection = content.selection;
            let mut under_cursor: Option<(String, CellStyle, bool, Rgb)> = None;
            let mut fb = FrameBuilder::new(default_bg);
            for ind in content.display_iter {
                let Some(vp) = point_to_viewport(offset, ind.point) else { continue };
                if vp.line >= rows || vp.column.0 >= cols {
                    continue;
                }
                let cell = ind.cell;
                let (fg, bg) = colors::cell_colors(cell.fg, cell.bg, cell.flags, content.colors, &p);
                let zerowidth = cell.zerowidth().unwrap_or(&[]);
                if ind.point == cursor_point {
                    let mut s = String::new();
                    if cell.c != ' ' && cell.c != '\0' && !cell.flags.contains(Flags::HIDDEN) {
                        s.push(cell.c);
                        s.extend(zerowidth.iter());
                    }
                    under_cursor = Some((s, style_of(fg, cell.flags), cell.flags.contains(Flags::WIDE_CHAR), bg));
                }
                fb.push(CellIn {
                    line: vp.line,
                    col: vp.column.0,
                    c: cell.c,
                    zerowidth,
                    fg,
                    bg,
                    flags: cell.flags,
                    selected: selection.as_ref().is_some_and(|s| s.contains(ind.point)),
                });
            }
            let cursor = point_to_viewport(offset, cursor_point)
                .filter(|vp| vp.line < rows && vp.column.0 < cols && cursor_shape != CursorShape::Hidden)
                .map(|vp| (vp, cursor_shape, under_cursor));
            (fb.finish(), default_bg, cursor, cursor_color, content.mode)
        };

        state.background = hsla_of(default_bg);
        state.mouse_mode = mode.intersects(TermMode::MOUSE_MODE);
        let cell_bounds = |line: usize, col: usize, n: usize| {
            Bounds::new(
                point(origin.x + cell_w * col as f32, origin.y + line_h * line as f32),
                size(cell_w * n as f32, line_h),
            )
        };
        for r in &frame.backgrounds {
            state.rects.push((cell_bounds(r.line, r.col, r.cols), hsla_of(r.color)));
        }
        for r in &frame.selection {
            state.rects.push((cell_bounds(r.line, r.col, r.cols), self.selection));
        }
        for chunk in frame.chunks {
            let run = text_run(&self.family, &chunk.style, chunk.text.len(), hsla_of(chunk.style.fg));
            let force = (!chunk.wide).then_some(cell_w);
            let shaped = ts.shape_line(chunk.text.into(), font_size, &[run], force);
            state.lines.push((cell_bounds(chunk.line, chunk.col, 1).origin, shaped));
        }
        let mut cursor_bounds = None;
        if let Some((vp, shape, under)) = cursor.filter(|_| !exited) {
            let wide = under.as_ref().is_some_and(|u| u.2);
            let bounds = cell_bounds(vp.line, vp.column.0, if wide { 2 } else { 1 });
            cursor_bounds = Some(bounds);
            let block = shape == CursorShape::Block && focused;
            let text = match under {
                Some((s, style, wide, bg)) if block && !s.is_empty() => {
                    let run = text_run(&self.family, &style, s.len(), hsla_of(bg));
                    Some(ts.shape_line(s.into(), font_size, &[run], (!wide).then_some(cell_w)))
                }
                _ => None,
            };
            let shape = if focused || shape == CursorShape::Hidden { shape } else { CursorShape::HollowBlock };
            state.cursor = Some(CursorPaint { bounds, shape, color: hsla_of(cursor_color), text });
        }
        self.view.update(cx, |v, _| v.cursor_bounds = cursor_bounds);
        state
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        state: &mut PaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let line_h = state.line_height;
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            window.paint_quad(fill(bounds, state.background));
            for (b, color) in &state.rects {
                window.paint_quad(fill(*b, *color));
            }
            for (origin, line) in &state.lines {
                let _ = line.paint(*origin, line_h, TextAlign::Left, None, window, cx);
            }
            if let Some(c) = &state.cursor {
                let b = c.bounds;
                match c.shape {
                    CursorShape::Block => {
                        window.paint_quad(fill(b, c.color));
                        if let Some(text) = &c.text {
                            let _ = text.paint(b.origin, line_h, TextAlign::Left, None, window, cx);
                        }
                    }
                    CursorShape::Beam => {
                        window.paint_quad(fill(Bounds::new(b.origin, size(px(2.), b.size.height)), c.color));
                    }
                    CursorShape::Underline => {
                        let y = b.origin.y + b.size.height - px(2.);
                        window.paint_quad(fill(Bounds::new(point(b.origin.x, y), size(b.size.width, px(2.))), c.color));
                    }
                    CursorShape::HollowBlock => {
                        window.paint_quad(outline(b, c.color, BorderStyle::Solid));
                    }
                    CursorShape::Hidden => {}
                }
            }
        });

        let style = if state.mouse_mode { CursorStyle::Arrow } else { CursorStyle::IBeam };
        window.set_cursor_style(style, &state.hitbox);
        window.handle_input(&self.focus, ElementInputHandler::new(bounds, self.view.clone()), cx);

        let (view, hitbox, focus) = (self.view.clone(), state.hitbox.clone(), self.focus.clone());
        window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                return;
            }
            window.focus(&focus, cx);
            view.update(cx, |v, cx| v.mouse_down(e, cx));
            cx.stop_propagation();
        });
        let (view, hitbox) = (self.view.clone(), state.hitbox.clone());
        window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            let hovered = hitbox.is_hovered(window);
            view.update(cx, |v, cx| v.mouse_move(e, hovered, cx));
        });
        let view = self.view.clone();
        window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            view.update(cx, |v, cx| v.mouse_up(e, cx));
        });
        let (view, hitbox) = (self.view.clone(), state.hitbox.clone());
        window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                return;
            }
            view.update(cx, |v, cx| v.scroll(e, cx));
            cx.stop_propagation();
        });
    }
}
