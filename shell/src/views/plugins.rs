//! Plugins: the project's plugins (state, tools with their context cost, panels, what failed)
//! and the plugins in the user's library that the project does not have.
//!
//! The list pane carries the "Plugins" key context (a activate, d disable, r restart, p promote,
//! u update from library, l add to project, delete remove, o open panel, t terminal, e editor).
//! Activation here approves exactly the fingerprint shown, with the plugin's code in view; a
//! plugin that changed in between is refused by the core.

use std::path::PathBuf;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::code_viewer::CodeViewer;
use super::common::*;
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::model::catalog::{self, PluginRow};
use crate::store::{self, Store};

pub struct PluginsView {
    store: Entity<Store>,
    selected: usize,
    focus: FocusHandle,
    scroll: ScrollHandle,
    /// Code of the selected row: (row key, fingerprint, viewer).
    code: Option<(String, String, Entity<CodeViewer>)>,
    busy: bool,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for PluginsView {}

impl Focusable for PluginsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn state_color(s: PluginState, cx: &App) -> Hsla {
    let t = cx.theme();
    match s {
        PluginState::Active => t.green,
        PluginState::Starting => t.blue,
        PluginState::Pending => warn_text(cx),
        PluginState::Failed | PluginState::Invalid => t.danger,
        PluginState::Disabled => t.muted_foreground,
    }
}

impl PluginsView {
    pub fn new(store: Entity<Store>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&store, |_, _, cx| cx.notify())];
        Self { store, selected: 0, focus: cx.focus_handle(), scroll: ScrollHandle::new(), code: None, busy: false, _subs: subs }
    }

    /// Refetch plugins and library (the view is shown).
    pub fn refresh(&self, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.refresh_plugins(cx));
    }

    fn rows(&self, cx: &App) -> Vec<PluginRow> {
        let s = self.store.read(cx);
        catalog::plugin_rows(&s.plugins, &s.library)
    }

    fn current(&self, cx: &App) -> Option<PluginRow> {
        let rows = self.rows(cx);
        rows.get(self.selected.min(rows.len().saturating_sub(1))).cloned()
    }

    fn current_plugin(&self, cx: &App) -> Option<PluginInfo> {
        match self.current(cx)? {
            PluginRow::Project(n) => self.store.read(cx).plugin(&n).cloned(),
            PluginRow::Library(_) => None,
        }
    }

    fn current_library(&self, cx: &App) -> Option<LibraryPlugin> {
        match self.current(cx)? {
            PluginRow::Library(n) => self.store.read(cx).library.iter().find(|l| l.name == n).cloned(),
            PluginRow::Project(_) => None,
        }
    }

    fn select(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.rows(cx).len();
        self.selected = step_index(self.selected, delta, n);
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    /// Keeps the code viewer on the selected plugin's files (and its current fingerprint).
    fn sync_code(&mut self, cx: &mut Context<Self>) {
        let target = match self.current(cx) {
            Some(PluginRow::Project(n)) => self.store.read(cx).plugin(&n).map(|p| (format!("p-{}", p.name), p.fingerprint.clone(), PluginFiles::Project(p.name.clone()), p.files.clone())),
            Some(PluginRow::Library(n)) => self.store.read(cx).library.iter().find(|l| l.name == n).map(|l| (format!("l-{}", l.name), l.fingerprint.clone(), PluginFiles::Library(l.dir.clone()), l.files.clone())),
            None => None,
        };
        match target {
            Some((key, fp, from, files)) => {
                if self.code.as_ref().is_some_and(|(k, f, _)| *k == key && *f == fp) {
                    return;
                }
                let store = self.store.clone();
                let vkey = format!("plugins-{key}");
                let viewer = cx.new(|cx| CodeViewer::new(store, vkey, from, files, cx));
                self.code = Some((key, fp, viewer));
            }
            None => self.code = None,
        }
    }

    fn done(&mut self, cx: &mut Context<Self>) {
        self.busy = false;
        cx.notify();
    }

    // ---- actions -------------------------------------------------------------------------------

    fn activate(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.current_plugin(cx) else { return };
        if catalog::plugin_actions(&p).activate.is_none() || self.busy {
            return;
        }
        self.busy = true;
        // The fingerprint of the code on screen: a plugin that changed since is refused.
        let fut = self.store.read(cx).core().plugin_activate(p.name.clone(), Some(p.fingerprint.clone()));
        store::call_or(&self.store, cx, "Activating the plugin", fut, |this: &mut Self, _, cx| this.done(cx), |this: &mut Self, _, cx| this.done(cx));
        cx.notify();
    }

    fn disable(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.current_plugin(cx) else { return };
        if !catalog::plugin_actions(&p).disable {
            return;
        }
        let fut = self.store.read(cx).core().plugin_disable(p.name);
        store::fire(&self.store, cx, "Disabling the plugin", fut);
    }

    fn restart(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.current_plugin(cx) else { return };
        if !catalog::plugin_actions(&p).restart {
            return;
        }
        let fut = self.store.read(cx).core().plugin_restart(p.name);
        store::fire(&self.store, cx, "Restarting the plugin", fut);
    }

    fn promote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.current_plugin(cx) else { return };
        if !catalog::plugin_actions(&p).promote {
            return;
        }
        let replaces = p.library.as_ref().is_some_and(|l| l.in_library);
        let name = p.name.clone();
        if !replaces {
            return self.do_promote(name, cx);
        }
        let weak = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (weak, name) = (weak.clone(), name.clone());
            alert
                .title(format!("Replace the library copy of {name}?"))
                .description("Your library already has this plugin. Promoting copies the project's version over it; other projects see the update offer next time.")
                .ok_text("Replace library copy")
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| this.do_promote(name.clone(), cx)).ok();
                    true
                })
        });
    }

    fn do_promote(&mut self, name: String, cx: &mut Context<Self>) {
        let fut = self.store.read(cx).core().plugin_promote(name);
        store::call(&self.store, cx, "Promoting the plugin to your library", fut, |this: &mut Self, l, cx| {
            this.store.update(cx, |s, cx| {
                s.notice(NoticeLevel::Info, format!("{} is in your library now.", l.name), cx);
                s.refresh_plugins(cx);
            });
        });
    }

    fn add_from_library(&mut self, cx: &mut Context<Self>) {
        let Some(l) = self.current_library(cx) else { return };
        let fut = self.store.read(cx).core().plugin_library_add(l.name);
        store::call(&self.store, cx, "Adding the plugin to the project", fut, |this: &mut Self, p, cx| {
            // Select the new project copy: it waits for activation.
            let name = p.name.clone();
            this.store.update(cx, |s, cx| s.refresh_plugins(cx));
            this.select_name(&name, cx);
        });
    }

    fn select_name(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(i) = self.rows(cx).iter().position(|r| matches!(r, PluginRow::Project(n) if n == name)) {
            self.selected = i;
            cx.notify();
        }
    }

    fn update_from_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.current_plugin(cx) else { return };
        if !catalog::plugin_actions(&p).update {
            return;
        }
        let name = p.name.clone();
        let weak = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (weak, name) = (weak.clone(), name.clone());
            alert
                .title(format!("Update {name} from your library?"))
                .description(
                    "The project's copy is replaced by the newer library copy (files the library lacks are deleted; node_modules stays). A code change restarts the plugin; a changed command or capability makes it wait for activation again.",
                )
                .ok_text("Update project copy")
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        let fut = this.store.read(cx).core().plugin_library_update(name.clone());
                        store::fire(&this.store, cx, "Updating the plugin from your library", fut);
                    })
                    .ok();
                    true
                })
        });
    }

    fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.current_plugin(cx) else { return };
        let name = p.name.clone();
        let weak = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (weak, name) = (weak.clone(), name.clone());
            alert
                .title(format!("Remove plugin {name}?"))
                .description("The server stops, the approval is forgotten and the folder moves out of the project into the app's removed-plugins folder. It is not deleted.")
                .ok_text("Remove")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        let fut = this.store.read(cx).core().plugin_remove(name.clone());
                        store::fire(&this.store, cx, "Removing the plugin", fut);
                    })
                    .ok();
                    true
                })
        });
    }

    fn open_panel(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.current_plugin(cx) else { return };
        if p.state != PluginState::Active {
            return;
        }
        if let Some(d) = p.manifest.as_ref().and_then(|m| m.panels.first()) {
            cx.emit(Nav::OpenPanel { plugin: p.name.clone(), panel: d.id.clone() });
        }
    }

    fn dir(&self, cx: &App) -> Option<(String, String)> {
        match self.current(cx)? {
            PluginRow::Project(n) => self.store.read(cx).plugin(&n).map(|p| (p.name.clone(), p.dir.clone())),
            PluginRow::Library(n) => self.store.read(cx).library.iter().find(|l| l.name == n).map(|l| (l.name.clone(), l.dir.clone())),
        }
    }

    fn terminal(&mut self, cx: &mut Context<Self>) {
        if let Some((name, dir)) = self.dir(cx) {
            cx.emit(Nav::Terminal { cwd: PathBuf::from(dir), title: format!("plugin {name}") });
        }
    }

    fn editor(&mut self, cx: &mut Context<Self>) {
        if let Some((_, dir)) = self.dir(cx) {
            cx.emit(Nav::Editor { cwd: PathBuf::from(dir), files: vec![".".into()] });
        }
    }

    // ---- rendering -----------------------------------------------------------------------------

    fn render_list(&self, rows: &[PluginRow], window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let focused = self.focus.is_focused(window);
        let store = self.store.read(cx);
        let mut list = v_flex().id("plugins-rows").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.scroll).pb_2();
        let n_project = rows.iter().filter(|r| matches!(r, PluginRow::Project(_))).count();
        let n_library = rows.len() - n_project;
        let mut shown_library_header = false;
        if n_project > 0 {
            list = list.child(list_group("IN THIS PROJECT", n_project, cx));
        }
        for (i, row) in rows.iter().enumerate() {
            let selected = i == self.selected;
            let el = match row {
                PluginRow::Project(name) => {
                    let Some(p) = store.plugin(name) else { continue };
                    let cost = catalog::context_cost(&p.tools);
                    let trailing = if p.tools.is_empty() { String::new() } else { format!("{} tok", fmt_tokens(cost)) };
                    let sub = match p.state {
                        PluginState::Failed | PluginState::Invalid => p.error.clone().unwrap_or_default().lines().next().unwrap_or_default().to_string(),
                        _ => {
                            let mut parts = vec![catalog::state_label(p.state).to_string()];
                            if !p.tools.is_empty() {
                                parts.push(plural(p.tools.len(), "tool", "tools"));
                            }
                            let panels = p.manifest.as_ref().map(|m| m.panels.len()).unwrap_or(0);
                            if panels > 0 {
                                parts.push(plural(panels, "panel", "panels"));
                            }
                            if p.library.as_ref().is_some_and(|l| l.newer) {
                                parts.push("library copy is newer".into());
                            }
                            parts.join(" · ")
                        }
                    };
                    list_row(("plugin-row", i), Icon::new(X::Puzzle), state_color(p.state, cx), p.name.clone(), trailing, sub, selected, focused, cx)
                }
                PluginRow::Library(name) => {
                    if !shown_library_header {
                        shown_library_header = true;
                        list = list.child(list_group("IN YOUR LIBRARY", n_library, cx));
                    }
                    let Some(l) = store.library.iter().find(|l| l.name == *name) else { continue };
                    let sub = if l.description.is_empty() { "not in this project".to_string() } else { l.description.clone() };
                    list_row(("plugin-row", i), Icon::new(X::Blocks), theme.muted_foreground, l.name.clone(), "library", sub, selected, focused, cx)
                }
            };
            list = list.child(el.on_click(cx.listener(move |this, _, window, cx| {
                this.selected = i;
                window.focus(&this.focus, cx);
                cx.notify();
            })));
        }
        v_flex()
            .id("plugins-list")
            .key_context("List Plugins")
            .track_focus(&self.focus)
            .w(px(360.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.select(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.select(1, cx)))
            .on_action(cx.listener(|this, _: &OpenSelected, _, cx| this.open_panel(cx)))
            .on_action(cx.listener(|this, _: &ItemActivate, _, cx| this.activate(cx)))
            .on_action(cx.listener(|this, _: &ItemDisable, _, cx| this.disable(cx)))
            .on_action(cx.listener(|this, _: &ItemRestart, _, cx| this.restart(cx)))
            .on_action(cx.listener(|this, _: &ItemPromote, w, cx| this.promote(w, cx)))
            .on_action(cx.listener(|this, _: &ItemUpdate, w, cx| this.update_from_library(w, cx)))
            .on_action(cx.listener(|this, _: &ItemAdd, _, cx| this.add_from_library(cx)))
            .on_action(cx.listener(|this, _: &ItemRemove, w, cx| this.remove(w, cx)))
            .on_action(cx.listener(|this, _: &ItemOpenPanel, _, cx| this.open_panel(cx)))
            .on_action(cx.listener(|this, _: &ItemTerminal, _, cx| this.terminal(cx)))
            .on_action(cx.listener(|this, _: &ItemEditor, _, cx| this.editor(cx)))
            .child(list)
    }

    fn render_plugin(&self, p: &PluginInfo, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let color = state_color(p.state, cx);
        let acts = catalog::plugin_actions(p);
        let cost = catalog::context_cost(&p.tools);

        let mut pills = h_flex().gap_1p5().child(pill(catalog::state_label(p.state), color, cx));
        if p.approved {
            pills = pills.child(pill("approved", theme.muted_foreground, cx));
        }
        if let Some(l) = &p.library {
            if l.newer {
                pills = pills.child(pill("library copy is newer", warn_text(cx), cx));
            } else if l.in_library {
                pills = pills.child(pill("in your library", theme.blue, cx));
            }
        }
        let header = h_flex()
            .gap_3()
            .items_start()
            .child(div().pt_0p5().child(Icon::new(X::Puzzle).text_color(color)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(h_flex().gap_3().child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(p.name.clone())).child(pills))
                    .when(!p.description.is_empty(), |d| d.child(div().text_sm().text_color(muted).child(p.description.clone())))
                    .child(div().text_xs().text_color(muted).child(format!(
                        "updated {}{}{}",
                        catalog::short_stamp(&p.updated),
                        p.pid.map(|pid| format!(" · pid {pid}")).unwrap_or_default(),
                        if p.restarts > 0 { format!(" · {} after crashes", plural(p.restarts as usize, "restart", "restarts")) } else { String::new() }
                    ))),
            );

        // Actions: the ones this state allows, then the folder.
        let mut bar = h_flex().gap_2().flex_wrap();
        if let Some(label) = acts.activate {
            bar = bar.child(
                Button::new("plugin-activate")
                    .small()
                    .primary()
                    .icon(IconName::Check)
                    .label(label)
                    .loading(self.busy)
                    .tooltip("Approves the command, capabilities and code shown below, and starts the server")
                    .on_click(cx.listener(|this, _, _, cx| this.activate(cx))),
            );
        }
        if acts.restart {
            bar = bar.child(Button::new("plugin-restart").small().outline().icon(X::RotateCcw).label("Restart").on_click(cx.listener(|this, _, _, cx| this.restart(cx))));
        }
        if acts.disable {
            bar = bar.child(Button::new("plugin-disable").small().outline().icon(X::Unplug).label("Disable").on_click(cx.listener(|this, _, _, cx| this.disable(cx))));
        }
        if acts.update {
            bar = bar.child(
                Button::new("plugin-update")
                    .small()
                    .outline()
                    .icon(X::Import)
                    .label("Update from library")
                    .on_click(cx.listener(|this, _, w, cx| this.update_from_library(w, cx))),
            );
        }
        if acts.promote {
            bar = bar.child(
                Button::new("plugin-promote")
                    .small()
                    .outline()
                    .icon(X::Blocks)
                    .label("Promote to library")
                    .tooltip("Copy this plugin into your library so other projects can add it")
                    .on_click(cx.listener(|this, _, w, cx| this.promote(w, cx))),
            );
        }
        bar = bar
            .child(Button::new("plugin-terminal").small().ghost().icon(X::Terminal).label("Terminal").on_click(cx.listener(|this, _, _, cx| this.terminal(cx))))
            .child(Button::new("plugin-editor").small().ghost().icon(X::FilePen).label("Editor").on_click(cx.listener(|this, _, _, cx| this.editor(cx))))
            .child(Button::new("plugin-remove").small().ghost().icon(X::Trash).label("Remove").on_click(cx.listener(|this, _, w, cx| this.remove(w, cx))));

        let mut body = v_flex().gap_5().child(header).child(bar);

        // Why it is not running.
        if matches!(p.state, PluginState::Failed | PluginState::Invalid) {
            let mut b = tinted_box(theme.danger, cx).child(section_label(if p.state == PluginState::Invalid { "PLUGIN.TOML IS INVALID" } else { "THE SERVER FAILED" }, cx));
            if let Some(e) = &p.error {
                b = b.child(div().text_sm().font_family(theme.mono_font_family.clone()).whitespace_normal().child(e.clone()));
            }
            if let Some(tail) = p.stderr_tail.as_ref().filter(|t| !t.trim().is_empty()) {
                b = b.child(div().text_xs().text_color(muted).child("Last lines on stderr")).child(code_block(tail.clone(), cx));
            }
            if let Some(log) = &p.log {
                let path = PathBuf::from(log);
                let (dir, file) = (path.parent().map(|d| d.to_path_buf()).unwrap_or_default(), path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default());
                b = b.child(
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().min_w_0().text_xs().text_color(muted).truncate().child(format!("Log: {log}")))
                        .child(Button::new("plugin-log").xsmall().ghost().icon(X::ScrollText).label("Open log").on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(Nav::Editor { cwd: dir.clone(), files: vec![file.clone()] })
                        }))),
                );
            }
            if p.state == PluginState::Failed {
                b = b.child(div().text_xs().text_color(muted).child("The core retries with backoff. Restart resets it after you fixed the cause."));
            }
            body = body.child(b);
        }

        // Waiting for the user.
        if p.state == PluginState::Pending {
            let mut b = tinted_box(warn_text(cx), cx).child(div().text_sm().whitespace_normal().child(
                "Activating starts the plugin's server from its folder as you, outside any sandbox, and puts its tools behind the gateway. Read the code below first.",
            ));
            if !p.changes.is_empty() {
                b = b.child(section_label("CHANGED SINCE YOUR LAST APPROVAL", cx));
                for c in &p.changes {
                    b = b.child(div().text_sm().font_family(theme.mono_font_family.clone()).child(c.clone()));
                }
            }
            body = body.child(b);
        }

        // Tools and what they cost.
        let tools_note = if p.tools.is_empty() {
            Some(if p.state == PluginState::Active { "the server lists no tools".to_string() } else { "listed once the server ran".to_string() })
        } else {
            Some(format!("{} tokens in every session's context (est.)", fmt_tokens(cost)))
        };
        let mut tools = detail_section(format!("TOOLS ({})", p.tools.len()), tools_note, cx);
        if !p.tools.is_empty() {
            let mut table = detail_box(cx).gap_0();
            for (i, t) in p.tools.iter().enumerate() {
                let vis = match (t.model_visible, t.app_visible) {
                    (true, true) => "agent + panels",
                    (true, false) => "agent",
                    (false, true) => "panels only",
                    (false, false) => "hidden",
                };
                table = table.child(
                    h_flex()
                        .gap_3()
                        .py_1p5()
                        .items_start()
                        .when(i > 0, |d| d.border_t_1().border_color(theme.border.opacity(0.6)))
                        // Name above its description: side by side, a narrow detail pane (a panel
                        // docked next to it) squeezed the description to one letter per line.
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(div().text_sm().font_family(theme.mono_font_family.clone()).truncate().child(t.name.clone()))
                                .child(div().text_sm().whitespace_normal().text_color(muted).child(t.description.clone())),
                        )
                        .child(div().flex_none().w(px(90.)).text_xs().text_color(muted).child(vis))
                        .child(div().flex_none().w(px(70.)).text_xs().text_right().child(if t.model_visible { format!("{} tok", fmt_tokens(t.est_tokens as u64)) } else { "0".into() })),
                );
            }
            tools = tools.child(table);
        }
        body = body.child(tools);

        // Panels.
        if let Some(m) = &p.manifest {
            if !m.panels.is_empty() {
                let active = p.state == PluginState::Active;
                let mut b = detail_box(cx);
                for (i, d) in m.panels.iter().enumerate() {
                    let (plugin, panel) = (p.name.clone(), d.id.clone());
                    b = b.child(
                        h_flex()
                            .gap_3()
                            .child(Icon::new(X::AppWindow).small().text_color(muted))
                            .child(v_flex().flex_1().min_w_0().child(div().text_sm().child(d.title.clone())).child(div().text_xs().text_color(muted).font_family(theme.mono_font_family.clone()).child(d.uri.clone())))
                            .child(
                                Button::new(("plugin-panel", i))
                                    .small()
                                    .outline()
                                    .label("Open")
                                    .disabled(!active)
                                    .tooltip(if active { "Open in the panel dock" } else { "Panels open once the plugin is active" })
                                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::OpenPanel { plugin: plugin.clone(), panel: panel.clone() }))),
                            ),
                    );
                }
                body = body.child(detail_section(format!("PANELS ({})", m.panels.len()), None, cx).child(b));
            }
            body = body.child(detail_section("SERVER AND CAPABILITIES", None, cx).child(manifest_box(m, &p.dir, cx)));
        }

        // Library.
        let lib_line = match &p.library {
            Some(l) if l.newer => format!("Your library has a newer copy{}. Updating replaces the project copy; nothing changes until you do.", l.library_updated.as_ref().map(|t| format!(" (updated {t})")).unwrap_or_default()),
            Some(l) if l.in_library && l.library_fingerprint.as_deref() == Some(p.fingerprint.as_str()) => "Same as the copy in your library.".into(),
            Some(l) if l.in_library => "In your library; the project copy changed since.".into(),
            _ => "Not in your library. Promote it to add it to other projects.".into(),
        };
        body = body.child(detail_section("LIBRARY", None, cx).child(div().text_sm().child(lib_line)));

        if let Some((_, _, v)) = &self.code {
            body = body.child(detail_section(format!("CODE ({})", plural(p.files.len(), "file", "files")), Some(p.dir.clone()), cx).child(v.clone()));
        }
        body
    }

    fn render_library(&self, l: &LibraryPlugin, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let header = h_flex()
            .gap_3()
            .items_start()
            .child(div().pt_0p5().child(Icon::new(X::Blocks).text_color(muted)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(h_flex().gap_3().child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(l.name.clone())).child(pill("in your library", theme.blue, cx)))
                    .when(!l.description.is_empty(), |d| d.child(div().text_sm().text_color(muted).child(l.description.clone())))
                    .child(div().text_xs().text_color(muted).child(format!("updated {} · {}", catalog::short_stamp(&l.updated), plural(l.files.len(), "file", "files")))),
            );
        let bar = h_flex()
            .gap_2()
            .child(
                Button::new("library-add")
                    .small()
                    .primary()
                    .icon(IconName::Plus)
                    .label("Add to project")
                    .tooltip("Copies it into .driver/plugins/; it waits for activation like any new plugin")
                    .on_click(cx.listener(|this, _, _, cx| this.add_from_library(cx))),
            )
            .child(Button::new("library-terminal").small().ghost().icon(X::Terminal).label("Terminal").on_click(cx.listener(|this, _, _, cx| this.terminal(cx))));
        let mut body = v_flex().gap_5().child(header).child(bar).child(div().text_sm().text_color(muted).child(
            "Adding copies the plugin into this project. Nothing runs until you activate it there, after reading its code.",
        ));
        if let Some(m) = &l.manifest {
            body = body.child(detail_section("SERVER AND CAPABILITIES", None, cx).child(manifest_box(m, &l.dir, cx)));
        }
        if let Some((_, _, v)) = &self.code {
            body = body.child(detail_section(format!("CODE ({})", plural(l.files.len(), "file", "files")), Some(l.dir.clone()), cx).child(v.clone()));
        }
        body
    }
}

fn manifest_box(m: &PluginManifest, dir: &str, cx: &App) -> Div {
    let command = std::iter::once(m.server.command.clone()).chain(m.server.args.iter().cloned()).collect::<Vec<_>>().join(" ");
    let list = |v: &[String]| if v.is_empty() { "none".to_string() } else { v.join(", ") };
    detail_box(cx)
        .child(fact("Runs", command, cx))
        .child(fact("Working dir", m.server.cwd.clone().unwrap_or_else(|| "(plugin folder)".into()), cx))
        .child(fact("Network", list(&m.capabilities.network), cx))
        .child(fact("Paths", list(&m.capabilities.paths), cx))
        .child(fact("Environment", list(&m.capabilities.env), cx))
        .child(fact("Folder", dir.to_string(), cx))
}

impl Render for PluginsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.rows(cx);
        self.selected = self.selected.min(rows.len().saturating_sub(1));
        self.sync_code(cx);
        let (n_active, n_attention, cost) = {
            let s = self.store.read(cx);
            (
                s.plugins.iter().filter(|p| p.state == PluginState::Active).count(),
                s.plugins.iter().filter(|p| matches!(p.state, PluginState::Pending | PluginState::Failed | PluginState::Invalid)).count(),
                s.plugins.iter().filter(|p| p.state == PluginState::Active).map(|p| catalog::context_cost(&p.tools)).sum::<u64>(),
            )
        };
        let subtitle = if rows.is_empty() {
            "none".to_string()
        } else {
            let mut s = format!("{} active · {} tokens of tools in every session", n_active, fmt_tokens(cost));
            if n_attention > 0 {
                s.push_str(&format!(" · {} need you", n_attention));
            }
            s
        };
        let header = page_header("Plugins", Some(subtitle.into()), cx)
            .child(key_hint("a", "activate", cx))
            .child(key_hint("d", "disable", cx))
            .child(key_hint("r", "restart", cx))
            .child(key_hint("p", "promote", cx))
            .child(key_hint("delete", "remove", cx));

        let body = if rows.is_empty() {
            empty_state(
                X::Puzzle,
                "No plugins",
                "A plugin is a folder in .driver/plugins/ with a plugin.toml and an MCP server. Agents can write one; you activate it here after reading its code. Plugins you promote show up in every project's library.",
                cx,
            )
            .into_any_element()
        } else {
            let list = self.render_list(&rows, window, cx);
            let detail = match &rows[self.selected] {
                PluginRow::Project(n) => match self.store.read(cx).plugin(n).cloned() {
                    Some(p) => self.render_plugin(&p, cx),
                    None => div(),
                },
                PluginRow::Library(n) => match self.store.read(cx).library.iter().find(|l| l.name == *n).cloned() {
                    Some(l) => self.render_library(&l, cx),
                    None => div(),
                },
            };
            h_flex()
                .size_full()
                .child(list)
                .child(
                    div()
                        .id("plugins-detail")
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_y_scroll()
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                if window.focused(cx).is_none() {
                                    window.focus(&this.focus, cx);
                                }
                            }),
                        )
                        .child(div().max_w(px(900.)).px_6().py_5().child(detail)),
                )
                .into_any_element()
        };
        v_flex().id("plugins").size_full().child(header).child(div().flex_1().min_h_0().child(body))
    }
}
