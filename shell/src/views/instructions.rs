//! Read views of the project's standing instructions: guidelines (`.driver/guidelines/`), checks
//! (`.driver/checks/`) and the manual guide (`.driver/manual.md`). One entity per kind.
//!
//! Changes come from audit proposals (inbox) or from the user's own editor; these views show
//! what the agent gets, what it costs, and (checks) the last results with "run now". The list
//! pane carries the "Instructions" key context (r run checks, t terminal, e editor).

use std::path::{Path, PathBuf};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    text::TextView,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::model::catalog;
use crate::store::{self, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstrKind {
    Guidelines,
    Checks,
    Manual,
}

enum Data {
    None,
    Guidelines(GuidelineSet),
    Checks(CheckList),
    Manual(Option<ManualInfo>),
}

pub struct InstructionsView {
    store: Entity<Store>,
    kind: InstrKind,
    data: Data,
    loaded_rev: Option<u64>,
    loaded: bool,
    selected: usize,
    running: bool,
    focus: FocusHandle,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for InstructionsView {}

impl Focusable for InstructionsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Pending proposals in the inbox that target this kind (and, with a name, that item).
fn waiting_proposals(store: &Store, kind: InstrKind, name: Option<&str>) -> usize {
    store
        .inbox
        .iter()
        .filter(|i| match &i.kind {
            InboxKind::Proposal(p) => match (&p.target, kind) {
                (audit::ProposalTarget::Guideline { name: n }, InstrKind::Guidelines) => name.is_none_or(|x| x == n),
                (audit::ProposalTarget::Check { name: n }, InstrKind::Checks) => name.is_none_or(|x| x == n),
                (audit::ProposalTarget::ManualGuide, InstrKind::Manual) => true,
                _ => false,
            },
            _ => false,
        })
        .count()
}

fn split_path(path: &str) -> (PathBuf, String) {
    let p = Path::new(path);
    (p.parent().map(Path::to_path_buf).unwrap_or_default(), p.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default())
}

impl InstructionsView {
    pub fn new(store: Entity<Store>, kind: InstrKind, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&store, |this: &mut Self, store, cx| {
            let rev = store.read(cx).instructions_rev;
            if this.loaded_rev.is_some_and(|r| r != rev) {
                this.reload(cx);
            }
            cx.notify();
        })];
        Self {
            store,
            kind,
            data: Data::None,
            loaded_rev: None,
            loaded: false,
            selected: 0,
            running: false,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            _subs: subs,
        }
    }

    /// The view is shown: fetch (again).
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload(cx);
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        if self.store.read(cx).project.is_none() {
            return;
        }
        self.loaded_rev = Some(self.store.read(cx).instructions_rev);
        let core = self.store.read(cx).core();
        match self.kind {
            InstrKind::Guidelines => store::call(&self.store, cx, "Loading guidelines", core.guideline_list(), |this: &mut Self, g, cx| this.set(Data::Guidelines(g), cx)),
            InstrKind::Checks => store::call(&self.store, cx, "Loading checks", core.check_list(), |this: &mut Self, c, cx| this.set(Data::Checks(c), cx)),
            InstrKind::Manual => store::call(&self.store, cx, "Loading the manual guide", core.manual_get(), |this: &mut Self, m, cx| this.set(Data::Manual(m), cx)),
        }
    }

    fn set(&mut self, data: Data, cx: &mut Context<Self>) {
        self.data = data;
        self.loaded = true;
        self.selected = self.selected.min(self.len().saturating_sub(1));
        cx.notify();
    }

    fn len(&self) -> usize {
        match &self.data {
            // Row 0 is the whole block as the agent gets it.
            Data::Guidelines(g) => g.guidelines.len() + 1,
            Data::Checks(c) => c.checks.len(),
            Data::Manual(_) | Data::None => 0,
        }
    }

    fn select(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.selected = step_index(self.selected, delta, self.len());
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn run_checks(&mut self, cx: &mut Context<Self>) {
        if self.kind != InstrKind::Checks || self.running {
            return;
        }
        self.running = true;
        cx.notify();
        let fut = self.store.read(cx).core().check_run(None);
        store::call_or(
            &self.store,
            cx,
            "Running the checks",
            fut,
            |this: &mut Self, _, cx| {
                this.running = false;
                this.reload(cx);
            },
            |this: &mut Self, _, cx| {
                this.running = false;
                cx.notify();
            },
        );
    }

    fn ensure_manual(&mut self, cx: &mut Context<Self>) {
        let fut = self.store.read(cx).core().manual_ensure();
        store::call(&self.store, cx, "Creating the manual guide", fut, |this: &mut Self, m, cx| this.set(Data::Manual(Some(m)), cx));
    }

    fn folder(&self, cx: &App) -> PathBuf {
        let root = self.store.read(cx).project.as_ref().map(|p| p.root.clone()).unwrap_or_default();
        match self.kind {
            InstrKind::Guidelines => root.join(".driver").join("guidelines"),
            InstrKind::Checks => root.join(".driver").join("checks"),
            InstrKind::Manual => root.join(".driver"),
        }
    }

    /// The selected item's file (absolute path), if any.
    fn current_file(&self) -> Option<String> {
        match &self.data {
            Data::Guidelines(g) if self.selected > 0 => g.guidelines.get(self.selected - 1).map(|x| x.path.clone()),
            Data::Checks(c) => c.checks.get(self.selected).map(|x| x.info.file.clone()),
            Data::Manual(Some(m)) => Some(m.path.clone()),
            _ => None,
        }
    }

    fn terminal(&mut self, cx: &mut Context<Self>) {
        let title = match self.kind {
            InstrKind::Guidelines => "guidelines",
            InstrKind::Checks => "checks",
            InstrKind::Manual => "manual guide",
        };
        let cwd = self.folder(cx);
        cx.emit(Nav::Terminal { cwd, title: title.into() });
    }

    fn editor(&mut self, cx: &mut Context<Self>) {
        let folder = self.folder(cx);
        match self.current_file() {
            // Check files are listed by name; guideline and manual paths are absolute.
            Some(f) if Path::new(&f).is_absolute() => {
                let (dir, file) = split_path(&f);
                cx.emit(Nav::Editor { cwd: dir, files: vec![file] });
            }
            Some(f) => cx.emit(Nav::Editor { cwd: folder, files: vec![f] }),
            None => cx.emit(Nav::Editor { cwd: folder, files: vec![".".into()] }),
        }
    }

    fn actions_bar(&self, cx: &mut Context<Self>) -> Div {
        h_flex()
            .gap_2()
            .child(Button::new("instr-terminal").small().ghost().icon(X::Terminal).label("Terminal").on_click(cx.listener(|this, _, _, cx| this.terminal(cx))))
            .child(Button::new("instr-editor").small().ghost().icon(X::FilePen).label("Editor").on_click(cx.listener(|this, _, _, cx| this.editor(cx))))
            .child(Button::new("instr-audit").small().ghost().icon(X::Lightbulb).label("Audit…").tooltip("Run an audit, optionally over a reference repository").on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::StartAudit))))
    }

    fn proposals_note(&self, name: Option<&str>, cx: &mut Context<Self>) -> Option<Div> {
        let n = waiting_proposals(self.store.read(cx), self.kind, name);
        (n > 0).then(|| {
            tinted_box(warn_text(cx), cx).child(
                h_flex()
                    .gap_3()
                    .child(Icon::new(X::Lightbulb).small().text_color(warn_text(cx)))
                    .child(div().flex_1().min_w_0().text_sm().child(format!("{} for this in the inbox.", plural(n, "proposal waits", "proposals wait"))))
                    .child(Button::new("instr-inbox").xsmall().outline().label("Open inbox").on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Inbox))))),
            )
        })
    }

    // ---- list ----------------------------------------------------------------------------------

    fn render_list(&self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme().clone();
        let focused = self.focus.is_focused(window);
        let mut list = v_flex().id("instr-rows").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.scroll).py_2();
        match &self.data {
            Data::Guidelines(g) => {
                list = list.child(
                    list_row(
                        ("instr-row", 0usize),
                        Icon::new(X::ScrollText),
                        theme.primary,
                        "All guidelines",
                        format!("{} tok", fmt_tokens(g.standing_tokens)),
                        "the block every session gets, as written",
                        self.selected == 0,
                        focused,
                        cx,
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.selected = 0;
                        window.focus(&this.focus, cx);
                        cx.notify();
                    })),
                );
                for (i, x) in g.guidelines.iter().enumerate() {
                    let ix = i + 1;
                    let color = if x.problems.is_empty() { theme.muted_foreground } else { theme.danger };
                    let sub = x.problems.first().cloned().unwrap_or_else(|| catalog::summary_line(&x.text));
                    list = list.child(
                        list_row(("instr-row", ix), Icon::new(X::FileText), color, x.name.clone(), format!("{} tok", fmt_tokens(x.standing_tokens)), sub, self.selected == ix, focused, cx).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.selected = ix;
                                window.focus(&this.focus, cx);
                                cx.notify();
                            }),
                        ),
                    );
                }
            }
            Data::Checks(c) => {
                for (i, x) in c.checks.iter().enumerate() {
                    let (color, trailing) = match &x.last {
                        _ if self.running => (theme.blue, "running".to_string()),
                        Some(r) => (audit_check_color(r.status, cx), catalog::check_word(r.status).to_string()),
                        None => (theme.muted_foreground, "not run".to_string()),
                    };
                    let color = if x.info.problems.is_empty() { color } else { theme.danger };
                    let sub = x.info.problems.first().cloned().or_else(|| x.info.description.clone()).unwrap_or_else(|| x.info.file.clone());
                    list = list.child(
                        list_row(("instr-row", i), Icon::new(X::ShieldCheck), color, x.info.name.clone(), trailing, sub, self.selected == i, focused, cx).on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.selected = i;
                                window.focus(&this.focus, cx);
                                cx.notify();
                            },
                        )),
                    );
                }
            }
            _ => {}
        }
        v_flex()
            .id("instr-list")
            .key_context("List Instructions")
            .track_focus(&self.focus)
            .w(px(340.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.select(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.select(1, cx)))
            .on_action(cx.listener(|this, _: &OpenSelected, _, cx| this.editor(cx)))
            .on_action(cx.listener(|this, _: &ItemRun, _, cx| this.run_checks(cx)))
            .on_action(cx.listener(|this, _: &ItemTerminal, _, cx| this.terminal(cx)))
            .on_action(cx.listener(|this, _: &ItemEditor, _, cx| this.editor(cx)))
            .child(list)
    }

    // ---- details -------------------------------------------------------------------------------

    fn render_guideline(&self, g: &GuidelineSet, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        if self.selected == 0 {
            let mut body = v_flex()
                .gap_5()
                .child(detail_header(X::ScrollText, theme.primary, "All guidelines", format!("{} · {} tokens in every session", plural(g.guidelines.len(), "guideline", "guidelines"), fmt_tokens(g.standing_tokens)), cx))
                .child(self.actions_bar(cx))
                .child(div().text_sm().text_color(muted).whitespace_normal().child(
                    "Written into the session's instructions (CLAUDE.md for Claude Code) at every session start. Long guidelines cost every session; a check or a skill is often the cheaper home for a rule.",
                ));
            body = body.children(self.proposals_note(None, cx));
            return body.child(detail_section("AS THE AGENT SEES IT", None, cx).child(code_block(if g.rendered.trim().is_empty() { "(empty)".to_string() } else { g.rendered.clone() }, cx)));
        }
        let Some(x) = g.guidelines.get(self.selected - 1) else { return div() };
        let mut body = v_flex()
            .gap_5()
            .child(detail_header(X::FileText, muted, x.name.clone(), format!("{} tokens in every session · {}", fmt_tokens(x.standing_tokens), x.path), cx))
            .child(self.actions_bar(cx));
        if !x.problems.is_empty() {
            let mut b = tinted_box(theme.danger, cx).child(section_label("PROBLEMS", cx));
            for p in &x.problems {
                b = b.child(div().text_sm().child(p.clone()));
            }
            body = body.child(b);
        }
        body = body.children(self.proposals_note(Some(&x.name), cx));
        body.child(
            detail_section("PREVIEW", None, cx).child(
                div()
                    .px_4()
                    .py_3()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .text_sm()
                    .child(TextView::markdown(SharedString::from(format!("guideline-{}", x.name)), x.text.clone()).selectable(true)),
            ),
        )
        .child(detail_section("AS THE AGENT SEES IT", Some(format!("{} tokens", fmt_tokens(x.standing_tokens))), cx).child(code_block(x.rendered.clone(), cx)))
    }

    fn render_check(&self, c: &CheckList, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let Some(x) = c.checks.get(self.selected) else { return div() };
        let i = &x.info;
        let color = x.last.as_ref().map(|r| audit_check_color(r.status, cx)).unwrap_or(muted);
        let mut body = v_flex()
            .gap_5()
            .child(detail_header(X::ShieldCheck, color, i.name.clone(), i.description.clone().unwrap_or_else(|| i.file.clone()), cx))
            .child(self.actions_bar(cx).child(
                Button::new("check-run")
                    .small()
                    .outline()
                    .icon(X::CirclePlay)
                    .label("Run all checks now")
                    .loading(self.running)
                    .tooltip("Runs every check on your checkout")
                    .on_click(cx.listener(|this, _, _, cx| this.run_checks(cx))),
            ));
        if !i.problems.is_empty() {
            let mut b = tinted_box(theme.danger, cx).child(section_label("PROBLEMS", cx));
            for p in &i.problems {
                b = b.child(div().text_sm().child(p.clone()));
            }
            body = body.child(b);
        }
        body = body.children(self.proposals_note(Some(&i.file), cx));
        let facts = detail_box(cx)
            .child(fact("File", i.file.clone(), cx))
            .children(i.rule.clone().map(|r| fact("Rule", r, cx)))
            .child(fact("Interpreter", i.interpreter.clone().unwrap_or_else(|| "by extension".into()), cx))
            .child(fact("Timeout", format!("{} s", i.timeout_secs), cx))
            .child(fact("Applies to", if i.applies_to.is_empty() { "every change".to_string() } else { i.applies_to.join(", ") }, cx));
        body = body.child(facts);
        let last = match (&x.last, self.running) {
            (_, true) => div().text_sm().text_color(muted).child("Running…"),
            (Some(r), _) => detail_box(cx).child(check_result_row(r, true, cx)),
            (None, _) => div().text_sm().text_color(muted).child("Not run yet. Checks run on every changeset before review; run them here against your checkout."),
        };
        body = body.child(detail_section("LAST RESULT", x.last_run.as_deref().map(|t| format!("on your checkout, {}", catalog::short_stamp(t))), cx).child(last));
        body.child(detail_section("SCRIPT", None, cx).child(code_block(if x.script.is_empty() { "(empty)".to_string() } else { x.script.clone() }, cx)))
    }

    fn render_manual(&self, m: &Option<ManualInfo>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(m) = m else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_3()
                .child(
                    // empty_state fills its parent; here it only takes its own height so the
                    // button sits right below the text.
                    div().flex_none().child(empty_state(
                        X::BookOpen,
                        "No manual guide",
                        "The manual guide (.driver/manual.md) tells you how to build, run and test the project by hand when you take over from an agent. Audits can propose one; or start from the template.",
                        cx,
                    )),
                )
                .child(Button::new("manual-create").primary().icon(IconName::Plus).label("Create from template").on_click(cx.listener(|this, _, _, cx| this.ensure_manual(cx))))
                .into_any_element();
        };
        let mut body = v_flex()
            .gap_5()
            .child(detail_header(
                X::BookOpen,
                theme.primary,
                "Manual guide",
                format!("{} · {}", m.path, if m.standing_tokens == 0 { "not in the agent's context".to_string() } else { format!("{} tokens in every session", fmt_tokens(m.standing_tokens)) }),
                cx,
            ))
            .child(self.actions_bar(cx));
        if m.template {
            body = body.child(tinted_box(warn_text(cx), cx).child(div().text_sm().child("Still the unedited template. Fill it in from your editor, or let an audit propose the content.")));
        }
        body = body.children(self.proposals_note(None, cx));
        body.child(
            div()
                .px_4()
                .py_3()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.border)
                .text_sm()
                .child(TextView::markdown("manual-md", m.text.clone()).selectable(true)),
        )
        .into_any_element()
    }
}

/// Header of an instruction detail: icon, title, one muted line.
fn detail_header(icon: X, color: Hsla, title: impl Into<SharedString>, meta: impl Into<SharedString>, cx: &App) -> Div {
    h_flex()
        .gap_3()
        .items_start()
        .child(div().pt_0p5().child(Icon::new(icon).text_color(color)))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(title.into()))
                .child(div().text_xs().text_color(cx.theme().muted_foreground).child(meta.into())),
        )
}

impl Render for InstructionsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, subtitle) = match &self.data {
            Data::Guidelines(g) => ("Guidelines", format!("{} · {} tokens in every session", plural(g.guidelines.len(), "guideline", "guidelines"), fmt_tokens(g.standing_tokens))),
            Data::Checks(c) => {
                let failing = c.checks.iter().filter(|x| x.last.as_ref().is_some_and(|r| !matches!(r.status, audit::CheckStatus::Passed | audit::CheckStatus::Skipped))).count();
                let mut s = plural(c.checks.len(), "check", "checks");
                if failing > 0 {
                    s.push_str(&format!(" · {failing} failing on your checkout"));
                }
                ("Checks", s)
            }
            Data::Manual(m) => ("Manual guide", m.as_ref().map(|m| m.path.clone()).unwrap_or_else(|| "none yet".into())),
            Data::None => (
                match self.kind {
                    InstrKind::Guidelines => "Guidelines",
                    InstrKind::Checks => "Checks",
                    InstrKind::Manual => "Manual guide",
                },
                "loading…".to_string(),
            ),
        };
        let mut header = page_header(title, Some(subtitle.into()), cx);
        if self.kind == InstrKind::Checks {
            header = header.child(key_hint("r", "run", cx)).child(
                Button::new("checks-run-all")
                    .small()
                    .outline()
                    .icon(X::CirclePlay)
                    .label("Run now")
                    .loading(self.running)
                    .on_click(cx.listener(|this, _, _, cx| this.run_checks(cx))),
            );
        }
        if self.kind != InstrKind::Manual {
            header = header.child(key_hint("e", "edit", cx));
        }

        let empty = match (&self.data, self.kind) {
            (Data::None, _) => Some(("Loading…", "")),
            (Data::Guidelines(g), _) if g.guidelines.is_empty() => Some((
                "No guidelines",
                "Guidelines are markdown files in .driver/guidelines/ that every session gets as instructions. Audits propose them from what sessions got wrong; you can also write one in your editor (e).",
            )),
            (Data::Checks(c), _) if c.checks.is_empty() => Some((
                "No checks",
                "Checks are scripts in .driver/checks/ that run on every changeset before you review it, and on your checkout from here. Audits propose them for rules a script can verify.",
            )),
            _ => None,
        };
        let problems = match &self.data {
            Data::Checks(c) => c.problems.clone(),
            _ => Vec::new(),
        };
        let body = if let Some((t, b)) = empty {
            let icon = match self.kind {
                InstrKind::Guidelines => X::ScrollText,
                InstrKind::Checks => X::ShieldCheck,
                InstrKind::Manual => X::BookOpen,
            };
            v_flex()
                .size_full()
                .child(empty_state(icon, t, b, cx))
                .child(
                    div()
                        .id("instr-empty-keys")
                        .key_context("List Instructions")
                        .track_focus(&self.focus)
                        .on_action(cx.listener(|this, _: &ItemTerminal, _, cx| this.terminal(cx)))
                        .on_action(cx.listener(|this, _: &ItemEditor, _, cx| this.editor(cx))),
                )
                .into_any_element()
        } else if let Data::Manual(m) = &self.data {
            let m = m.clone();
            div()
                .id("manual-detail")
                .key_context("List Instructions")
                .track_focus(&self.focus)
                .size_full()
                .overflow_y_scroll()
                .on_action(cx.listener(|this, _: &ItemTerminal, _, cx| this.terminal(cx)))
                .on_action(cx.listener(|this, _: &ItemEditor, _, cx| this.editor(cx)))
                .on_action(cx.listener(|this, _: &OpenSelected, _, cx| this.editor(cx)))
                .child(if m.is_some() {
                    div().size_full().max_w(px(900.)).px_6().py_5().child(self.render_manual(&m, cx))
                } else {
                    // The empty state centres in the whole pane, not in the reading column.
                    div().size_full().child(self.render_manual(&m, cx))
                })
                .into_any_element()
        } else {
            let list = self.render_list(window, cx);
            let list = if problems.is_empty() {
                list
            } else {
                let mut b = tinted_box(cx.theme().danger, cx).mx_2().mt_2();
                for p in &problems {
                    b = b.child(div().text_xs().child(p.clone()));
                }
                list.child(b)
            };
            let detail = match &self.data {
                Data::Guidelines(g) => self.render_guideline(&g.clone(), cx),
                Data::Checks(c) => self.render_check(&c.clone(), cx),
                _ => div(),
            };
            h_flex()
                .size_full()
                .child(list)
                .child(
                    div()
                        .id("instr-detail")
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
        v_flex().id("instructions").size_full().child(header).child(div().flex_1().min_h_0().child(body))
    }
}
