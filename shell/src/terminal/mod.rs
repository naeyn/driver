//! The bottom terminal dock: tabs of shells, each bound to a directory (the project root or a
//! session workspace).
//!
//! - `pty`: ConPTY + alacritty_terminal parser thread.
//! - `view`: one terminal (input translation, selection, painting).
//! - `keys`, `mouse`, `colors`, `frame`: pure encoders and paint preparation, unit tested.

mod colors;
mod frame;
mod keys;
mod mouse;
mod pty;
mod view;

use std::path::{Path, PathBuf};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    tooltip::Tooltip,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::actions::{CloseTerminalTab, NextTerminalTab, PrevTerminalTab};
use crate::assets::X;
use view::{Exit, TerminalEvent, TerminalView};

pub fn init(_cx: &mut App) {}

pub enum PaneEvent {
    /// The last tab closed; the dock should hide.
    Empty,
    /// The user asked to hide the dock (tabs keep running).
    Hide,
}

struct Tab {
    id: usize,
    label: SharedString,
    cwd: PathBuf,
    view: Entity<TerminalView>,
    _sub: Subscription,
}

pub struct TerminalPane {
    focus: FocusHandle,
    tabs: Vec<Tab>,
    active: usize,
    next_id: usize,
}

impl EventEmitter<PaneEvent> for TerminalPane {}

fn dir_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

impl TerminalPane {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self { focus: cx.focus_handle(), tabs: Vec::new(), active: 0, next_id: 0 }
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// Start a shell in `cwd` (running `cmd` first when given) and make it the active tab.
    pub fn open_tab(&mut self, cwd: PathBuf, title: String, cmd: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let size = self.tabs.get(self.active).and_then(|t| t.view.read(cx).grid_size()).unwrap_or_default();
        let view = cx.new(|cx| TerminalView::new(&cwd, cmd.as_deref(), size, window, cx));
        let id = self.next_id;
        self.next_id += 1;
        let sub = cx.subscribe_in(&view, window, move |this, _, ev: &TerminalEvent, window, cx| match ev {
            TerminalEvent::TitleChanged => cx.notify(),
            TerminalEvent::Exited => {
                // A clean `exit` closes the tab; failures stay visible until dismissed.
                let clean = this
                    .tabs
                    .iter()
                    .find(|t| t.id == id)
                    .is_some_and(|t| t.view.read(cx).exit() == Some(&Exit::Code(Some(0))));
                if clean {
                    this.close(id, window, cx);
                } else {
                    cx.notify();
                }
            }
            TerminalEvent::CloseRequested => this.close(id, window, cx),
        });
        self.tabs.push(Tab { id, label: title.into(), cwd, view: view.clone(), _sub: sub });
        self.active = self.tabs.len() - 1;
        window.focus(&view.focus_handle(cx), cx);
        cx.notify();
    }

    fn activate(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.iter().position(|t| t.id == id) {
            self.active = ix;
            let h = self.tabs[ix].view.focus_handle(cx);
            window.focus(&h, cx);
            cx.notify();
        }
    }

    fn cycle(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() < 2 {
            return;
        }
        let n = self.tabs.len() as isize;
        let ix = (self.active as isize + delta).rem_euclid(n) as usize;
        let id = self.tabs[ix].id;
        self.activate(id, window, cx);
    }

    /// Close a tab, ending its shell and everything it started.
    fn close(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == id) else { return };
        let had_focus = self.tabs[ix].view.focus_handle(cx).contains_focused(window, cx);
        self.tabs.remove(ix);
        if self.tabs.is_empty() {
            self.active = 0;
            cx.emit(PaneEvent::Empty);
        } else {
            if self.active > ix || self.active >= self.tabs.len() {
                self.active = self.active.saturating_sub(1).min(self.tabs.len() - 1);
            }
            if had_focus {
                let h = self.tabs[self.active].view.focus_handle(cx);
                window.focus(&h, cx);
            }
        }
        cx.notify();
    }

    fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = self.tabs.get(self.active) {
            let id = t.id;
            self.close(id, window, cx);
        }
    }

    fn new_tab_here(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.tabs.get(self.active) else { return };
        let cwd = t.cwd.clone();
        self.open_tab(cwd, "shell".into(), None, window, cx);
    }

    fn render_tab(&self, ix: usize, tab: &Tab, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let active = ix == self.active;
        let view = tab.view.read(cx);
        let exited = matches!(view.exit(), Some(Exit::Code(_)) | Some(Exit::SpawnFailed(_)));
        let tooltip: SharedString = match view.title() {
            Some(t) => format!("{}\n{}", t, tab.cwd.display()).into(),
            None => tab.cwd.display().to_string().into(),
        };
        let id = tab.id;
        h_flex()
            .id(("term-tab", id))
            .h_full()
            .flex_none()
            .pl_2()
            .pr_1()
            .gap_1p5()
            .items_center()
            .border_r_1()
            .border_color(theme.border)
            .text_xs()
            .cursor_pointer()
            .when(active, |d| d.bg(theme.tab_active).text_color(theme.foreground))
            .when(!active, |d| d.bg(theme.tab).text_color(theme.muted_foreground).hover(|s| s.bg(theme.list_hover)))
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .on_click(cx.listener(move |this, _, window, cx| this.activate(id, window, cx)))
            .child(Icon::new(X::Terminal).xsmall())
            .child(div().child(tab.label.clone()))
            .child(div().text_color(theme.muted_foreground).child(dir_name(&tab.cwd)))
            .when(exited, |d| d.child(div().text_color(theme.muted_foreground).italic().child("exited")))
            .child(
                Button::new(("term-close", id))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close(id, window, cx);
                    })),
            )
    }
}

impl Focusable for TerminalPane {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.tabs.get(self.active) {
            Some(t) => t.view.focus_handle(cx),
            None => self.focus.clone(),
        }
    }
}

impl Render for TerminalPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs: Vec<_> = self.tabs.iter().enumerate().map(|(ix, t)| self.render_tab(ix, t, cx).into_any_element()).collect();
        let theme = cx.theme();
        let body = match self.tabs.get(self.active) {
            Some(t) => div().flex_1().min_h_0().child(t.view.clone()).into_any_element(),
            None => div().flex_1().track_focus(&self.focus).into_any_element(),
        };
        v_flex()
            .size_full()
            .bg(theme.background)
            .on_action(cx.listener(|this, _: &CloseTerminalTab, window, cx| this.close_active(window, cx)))
            .on_action(cx.listener(|this, _: &NextTerminalTab, window, cx| this.cycle(1, window, cx)))
            .on_action(cx.listener(|this, _: &PrevTerminalTab, window, cx| this.cycle(-1, window, cx)))
            .child(
                h_flex()
                    .flex_none()
                    .h(px(30.))
                    .w_full()
                    .bg(theme.tab_bar)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(h_flex().id("term-tabs").h_full().flex_1().min_w_0().overflow_x_scroll().children(tabs))
                    .child(
                        h_flex()
                            .flex_none()
                            .px_1()
                            .gap_0p5()
                            .child(
                                Button::new("term-new")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .tooltip(format!("New terminal tab ({})", crate::actions::keys_label(crate::actions::new_terminal_tab_keys(cx))))
                                    .on_click(cx.listener(|this, _, window, cx| this.new_tab_here(window, cx))),
                            )
                            .child(
                                Button::new("term-hide")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::ChevronDown)
                                    .tooltip(format!("Hide terminal ({})", crate::actions::keys_label(crate::actions::terminal_keys(cx))))
                                    .on_click(cx.listener(|_, _, _, cx| cx.emit(PaneEvent::Hide))),
                            ),
                    ),
            )
            .child(body)
    }
}
