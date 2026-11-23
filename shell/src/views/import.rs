//! "Import from Claude Code history" (init mode). The view follows the core's init status through
//! three phases:
//!
//! - preview: what would be read, computed without a model (`init.preview`): count, date range,
//!   the sessions with exclude checkboxes, and the read-only / redaction note;
//! - running: the import session's token meter and, at its limit, the Continue / Stop prompt;
//! - results: the suggested cards (editable), "already done" candidates (separate, unticked),
//!   skill proposals (the inbox proposal UI, inline), plugin ideas ("Create card to build this")
//!   and what failed validation. Nothing is created until Confirm (`init.apply`).
//!
//! Re-runnable: "New import" goes back to the preview. The list pane carries the "Import" key
//! context (space ticks the row); the whole view carries "ImportForm" (ctrl-enter start / confirm,
//! alt-c continue, alt-s stop), which never eats typed text. Continue / stop use their own
//! actions so an embedded proposal never takes alt-s as "reject".

use std::collections::HashSet;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    h_flex,
    input::{Input, InputState, Textarea, TextareaState},
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use super::proposal::{ProposalEvent, ProposalView, evidence_list};
use super::run_picker::RunPicker;
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::model::catalog::{self, ImportChoices, ImportRow};
use crate::store::{self, Store};

/// The validated outcome being reviewed, with the user's choices and the card editors.
struct Results {
    session_id: SessionId,
    outcome: audit::InitOutcome,
    rows: Vec<ImportRow>,
    choices: ImportChoices,
    titles: Vec<Entity<InputState>>,
    descriptions: Vec<Entity<TextareaState>>,
    acceptances: Vec<Entity<TextareaState>>,
}

enum Phase {
    Preview,
    Running(SessionId),
    Results,
}

pub struct ImportView {
    store: Entity<Store>,
    run: Entity<RunPicker>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    preview: Option<CliHistoryPreview>,
    loading: bool,
    excluded: HashSet<String>,
    selected: usize,
    starting: bool,
    /// The user asked for a new import while results wait: show the preview.
    start_over: bool,
    results: Option<Results>,
    result_ix: usize,
    applying: bool,
    answering: bool,
    /// The inbox proposal UI of the selected skill proposal (while it is pending).
    proposal: Option<(String, Entity<ProposalView>, [Subscription; 2])>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for ImportView {}

impl Focusable for ImportView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Checkbox in front of a list row.
fn checkbox(id: impl Into<ElementId>, checked: bool, cx: &App) -> Stateful<Div> {
    let t = cx.theme();
    div()
        .id(id)
        .flex_none()
        .pl_3()
        .pt_2p5()
        .cursor_pointer()
        .child(Icon::new(if checked { X::SquareCheck } else { X::Square }).small().text_color(if checked { t.primary } else { t.muted_foreground }))
}

fn first_line(s: &str) -> String {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("(no prompt)").to_string()
}

fn fmt_bytes(n: u64) -> String {
    match n {
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{} KB", n >> 10),
        n => format!("{n} B"),
    }
}

impl ImportView {
    pub fn new(store: Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let run = cx.new(|cx| RunPicker::new(&store, window, cx));
        let subs = vec![cx.observe(&store, |_, _, cx| cx.notify())];
        Self {
            store,
            run,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            preview: None,
            loading: false,
            excluded: HashSet::new(),
            selected: 0,
            starting: false,
            start_over: false,
            results: None,
            result_ix: 0,
            applying: false,
            answering: false,
            proposal: None,
            _subs: subs,
        }
    }

    /// The view is shown: fetch the init status (and outcome) and the preview again.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.store.read(cx).project.is_none() {
            return;
        }
        self.store.update(cx, |s, cx| s.refresh_init(cx));
        self.load_preview(cx);
    }

    fn phase(&self, cx: &App) -> Phase {
        let st = &self.store.read(cx).init_status;
        match (&st.state, &st.session_id) {
            (InitState::Running, Some(s)) => Phase::Running(s.0.clone()),
            (InitState::OutcomeReady, _) if !self.start_over => Phase::Results,
            _ => Phase::Preview,
        }
    }

    fn load_preview(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        let fut = self.store.read(cx).core().init_preview(Vec::new());
        store::call_or(
            &self.store,
            cx,
            "Reading the Claude Code history",
            fut,
            |this: &mut Self, p, cx| {
                this.loading = false;
                // Keep the user's ticks; transcripts an import read since start unticked (else a
                // finished run leaves them ticked for the next one).
                let before = this.preview.as_ref().map(|o| o.sessions.as_slice()).unwrap_or_default();
                this.excluded = catalog::refresh_excluded(before, &p.sessions, &this.excluded);
                this.selected = this.selected.min(p.sessions.len().saturating_sub(1));
                this.preview = Some(p);
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                this.loading = false;
                cx.notify();
            },
        );
    }

    fn included(&self) -> usize {
        self.preview.as_ref().map(|p| p.sessions.iter().filter(|s| !self.excluded.contains(&s.id)).count()).unwrap_or(0)
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let Some(p) = &self.preview else { return };
        if self.starting {
            return;
        }
        if self.included() == 0 {
            self.store.update(cx, |s, cx| s.notice(NoticeLevel::Warning, "Tick at least one session to import.", cx));
            return;
        }
        let exclude: Vec<String> = p.sessions.iter().filter(|s| self.excluded.contains(&s.id)).map(|s| s.id.clone()).collect();
        let spec = self.run.read(cx).spec(cx);
        self.starting = true;
        cx.notify();
        let fut = self.store.read(cx).core().init_start(exclude, Vec::new(), spec);
        store::call_or(
            &self.store,
            cx,
            "Starting the import",
            fut,
            |this: &mut Self, _, cx| {
                this.starting = false;
                this.start_over = false;
                this.results = None;
                this.store.update(cx, |s, cx| s.refresh_init(cx));
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                this.starting = false;
                cx.notify();
            },
        );
    }

    /// Continue past the token limit (`proceed`) or stop the import session.
    fn answer(&mut self, proceed: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Phase::Running(sid) = self.phase(cx) else { return };
        if self.answering {
            return;
        }
        let paused = self.store.read(cx).session(&sid).and_then(|s| s.token_gate).is_some_and(|g| g.pause);
        if proceed && !paused {
            return;
        }
        if !proceed && !paused {
            // Not at the limit: stopping cuts the run short, so ask first.
            let weak = cx.entity().downgrade();
            window.open_alert_dialog(cx, move |alert, _, _| {
                let (weak, sid) = (weak.clone(), sid.clone());
                alert
                    .title("Stop the import?")
                    .description("The session ends now. Whatever it already submitted stays; sessions it did not get to are not read.")
                    .ok_text("Stop import")
                    .ok_variant(ButtonVariant::Danger)
                    .show_cancel(true)
                    .centered()
                    .on_ok(move |_, _, cx| {
                        weak.update(cx, |this, cx| this.send_answer(sid.clone(), false, cx)).ok();
                        true
                    })
            });
            return;
        }
        self.send_answer(sid, proceed, cx);
    }

    fn send_answer(&mut self, sid: SessionId, proceed: bool, cx: &mut Context<Self>) {
        let core = self.store.read(cx).core();
        let (what, fut) = if proceed { ("Continuing the import", core.audit_continue(sid)) } else { ("Stopping the import", core.stop_session(sid, None)) };
        self.answering = true;
        cx.notify();
        store::call_or(
            &self.store,
            cx,
            what,
            fut,
            |this: &mut Self, _, cx| {
                this.answering = false;
                this.store.update(cx, |s, cx| s.refresh_init(cx));
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                this.answering = false;
                cx.notify();
            },
        );
    }

    // ---- results -------------------------------------------------------------------------------

    /// Builds the results state when a new outcome is there (needs the window for the editors).
    fn sync_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let found = {
            let s = self.store.read(cx);
            match (&s.init_status.state, &s.init_status.session_id) {
                (InitState::OutcomeReady, Some(sid)) => s.init_outcomes.get(&sid.0).map(|o| (sid.0.clone(), o.clone())),
                _ => None,
            }
        };
        let Some((session_id, outcome)) = found else {
            self.results = None;
            self.proposal = None;
            return;
        };
        if let Some(r) = self.results.as_mut().filter(|r| r.session_id == session_id) {
            if r.outcome != outcome {
                // A later `init.submit` of the same session: the core only appends, so the
                // earlier rows, the user's ticks and edits stay; new items get fresh editors.
                let current = r.rows.get(self.result_ix).copied();
                let fresh = ImportChoices::new(&outcome);
                for c in fresh.cards.into_iter().skip(r.choices.cards.len()) {
                    Self::push_editors(r, &c, window, cx);
                    r.choices.cards.push(c);
                }
                r.choices.plugins.resize(outcome.plugin_suggestions.len(), false);
                r.rows = catalog::import_rows(&outcome);
                r.outcome = outcome;
                self.result_ix = current.and_then(|c| r.rows.iter().position(|x| *x == c)).unwrap_or(0);
            }
            return;
        }
        let choices = ImportChoices::new(&outcome);
        let mut r = Results {
            session_id,
            rows: catalog::import_rows(&outcome),
            outcome,
            choices: ImportChoices::default(),
            titles: Vec::new(),
            descriptions: Vec::new(),
            acceptances: Vec::new(),
        };
        for c in &choices.cards {
            Self::push_editors(&mut r, c, window, cx);
        }
        r.choices = choices;
        self.results = Some(r);
        self.result_ix = 0;
        self.proposal = None;
    }

    fn push_editors(r: &mut Results, c: &catalog::CardEdit, window: &mut Window, cx: &mut Context<Self>) {
        let (t, d, a) = (c.title.clone(), c.description.clone(), c.acceptance.clone());
        r.titles.push(cx.new(|cx| InputState::new(window, cx).placeholder("Card title").default_value(t)));
        r.descriptions.push(cx.new(|cx| TextareaState::new(window, cx).placeholder("Context, constraints, links. Markdown.").default_value(d).soft_wrap(true).rows(5)));
        r.acceptances.push(cx.new(|cx| TextareaState::new(window, cx).placeholder("- [ ] How we know it is done").default_value(a).soft_wrap(true).rows(3)));
    }

    fn current_row(&self) -> Option<ImportRow> {
        self.results.as_ref().and_then(|r| r.rows.get(self.result_ix).copied())
    }

    /// Embeds the proposal UI for the selected skill proposal while it waits in the inbox.
    fn sync_proposal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wanted: Option<audit::Proposal> = match (self.current_row(), &self.results) {
            (Some(ImportRow::Skill(i)), Some(r)) => r.outcome.skill_proposals.get(i).and_then(|p| {
                self.store.read(cx).inbox.iter().find_map(|x| match &x.kind {
                    InboxKind::Proposal(q) if q.id == p.id => Some((**q).clone()),
                    _ => None,
                })
            }),
            _ => None,
        };
        match wanted {
            None => self.proposal = None,
            Some(p) if self.proposal.as_ref().is_some_and(|(id, _, _)| *id == p.id) => {}
            Some(p) => {
                let id = p.id.clone();
                let view = cx.new(|cx| ProposalView::new(self.store.clone(), p, window, cx));
                let subs = [
                    cx.subscribe(&view, |_, _, nav: &Nav, cx| cx.emit(nav.clone())),
                    cx.subscribe_in(&view, window, |this, _, _: &ProposalEvent, window, cx| window.focus(&this.focus, cx)),
                ];
                self.proposal = Some((id, view, subs));
            }
        }
    }

    /// Copies the editors into the choices.
    fn collect_edits(&mut self, cx: &App) {
        let Some(r) = &mut self.results else { return };
        for (i, c) in r.choices.cards.iter_mut().enumerate() {
            c.title = r.titles[i].read(cx).value().to_string();
            c.description = r.descriptions[i].read(cx).value().to_string();
            c.acceptance = r.acceptances[i].read(cx).value().to_string();
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.applying {
            return;
        }
        self.collect_edits(cx);
        let Some(r) = &self.results else { return };
        let apply = r.choices.apply(&r.outcome);
        if apply.is_empty() {
            self.discard(window, cx);
            return;
        }
        self.apply(apply, cx);
    }

    /// Closes the results without creating anything (after asking).
    fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let weak = weak.clone();
            alert
                .title("Close the results without creating cards?")
                .description("Nothing is created. Skill proposals stay in the inbox. You can run the import again later.")
                .ok_text("Create nothing")
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| this.apply(InitApply::default(), cx)).ok();
                    true
                })
        });
    }

    fn apply(&mut self, apply: InitApply, cx: &mut Context<Self>) {
        self.applying = true;
        cx.notify();
        let fut = self.store.read(cx).core().init_apply(apply);
        store::call_or(
            &self.store,
            cx,
            "Creating the cards",
            fut,
            |this: &mut Self, ids, cx| {
                this.applying = false;
                this.results = None;
                this.proposal = None;
                let text = if ids.is_empty() { "Import closed. Nothing was created.".to_string() } else { format!("Created {} from the import.", plural(ids.len(), "card", "cards")) };
                this.store.update(cx, |s, cx| {
                    s.notice(NoticeLevel::Success, text, cx);
                    s.refresh_init(cx);
                });
                // The run marked its transcripts as read: the next preview offers only new ones.
                this.load_preview(cx);
                if !ids.is_empty() {
                    cx.emit(Nav::Go(Route::Board));
                }
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                this.applying = false;
                cx.notify();
            },
        );
    }

    // ---- keys ----------------------------------------------------------------------------------

    fn select(&mut self, delta: isize, cx: &mut Context<Self>) {
        match self.phase(cx) {
            Phase::Preview => {
                let len = self.preview.as_ref().map(|p| p.sessions.len()).unwrap_or(0);
                self.selected = step_index(self.selected, delta, len);
                self.scroll.scroll_to_item(self.selected);
            }
            Phase::Results => {
                let len = self.results.as_ref().map(|r| r.rows.len()).unwrap_or(0);
                self.result_ix = step_index(self.result_ix, delta, len);
            }
            Phase::Running(_) => {}
        }
        cx.notify();
    }

    fn toggle(&mut self, cx: &mut Context<Self>) {
        match self.phase(cx) {
            Phase::Preview => self.toggle_session(self.selected),
            Phase::Results => {
                if let (Some(row), Some(r)) = (self.current_row(), &mut self.results) {
                    r.choices.toggle(row);
                }
            }
            Phase::Running(_) => {}
        }
        cx.notify();
    }

    fn toggle_session(&mut self, ix: usize) {
        let Some(id) = self.preview.as_ref().and_then(|p| p.sessions.get(ix)).map(|s| s.id.clone()) else { return };
        if !self.excluded.remove(&id) {
            self.excluded.insert(id);
        }
    }

    fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.phase(cx) {
            Phase::Preview => self.start(cx),
            Phase::Results => self.confirm(window, cx),
            Phase::Running(_) => self.answer(true, window, cx),
        }
    }

    fn focus_list(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
    }

    // ---- preview -------------------------------------------------------------------------------

    fn render_preview(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let Some(p) = self.preview.clone() else {
            return v_flex()
                .size_full()
                .child(empty_state(X::Import, if self.loading { "Reading the history…" } else { "No preview yet" }, "", cx))
                .child(div().id("import-empty-keys").key_context("List Import").track_focus(&self.focus))
                .into_any_element();
        };
        if p.sessions.is_empty() {
            let mut body = v_flex().size_full().child(empty_state(
                X::Import,
                "No Claude Code history for this project",
                format!("Looked in {}. Sessions you ran with the claude CLI in this folder show up here.", if p.source_dir.is_empty() { "the Claude Code projects folder".to_string() } else { p.source_dir.clone() }),
                cx,
            ));
            if !p.skipped.is_empty() {
                let mut b = detail_box(cx).mx_6().child(section_label("SKIPPED", cx));
                for s in &p.skipped {
                    b = b.child(div().text_xs().text_color(muted).child(s.clone()));
                }
                body = body.child(b);
            }
            return body.child(div().id("import-empty-keys").key_context("List Import").track_focus(&self.focus)).into_any_element();
        }

        let focused = self.focus.is_focused(window);
        let mut list = v_flex().id("import-sessions").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.scroll).py_2();
        for (i, s) in p.sessions.iter().enumerate() {
            let ticked = !self.excluded.contains(&s.id);
            let mut sub = format!("{} · {}", plural(s.messages as usize, "message", "messages"), plural(s.files_touched.len(), "file", "files"));
            if s.imported {
                sub.push_str(" · imported before");
            }
            let date = s.started.get(..10).unwrap_or(&s.started).to_string();
            list = list.child(
                h_flex()
                    .items_start()
                    .child(checkbox(("import-tick", i), ticked, cx).on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_session(i);
                        this.selected = i;
                        cx.notify();
                    })))
                    .child(
                        list_row(("import-s", i), Icon::new(X::MessageSquare), if ticked { theme.primary } else { muted }, first_line(&s.first_prompt), date, sub, self.selected == i, focused, cx)
                            .flex_1()
                            .min_w_0()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.selected = i;
                                window.focus(&this.focus, cx);
                                cx.notify();
                            })),
                    ),
            );
        }
        let list_pane = v_flex()
            .id("import-list")
            .key_context("List Import")
            .track_focus(&self.focus)
            .w(px(420.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.select(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.select(1, cx)))
            .on_action(cx.listener(|this, _: &ItemToggle, _, cx| this.toggle(cx)))
            .child(
                h_flex()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(muted)
                    .child(div().flex_1().child(format!("{} of {} ticked", self.included(), p.sessions.len())))
                    .child(Button::new("import-all").xsmall().ghost().label("All").on_click(cx.listener(|this, _, _, cx| {
                        this.excluded.clear();
                        cx.notify();
                    })))
                    .child(Button::new("import-none").xsmall().ghost().label("None").on_click(cx.listener(|this, _, _, cx| {
                        if let Some(p) = &this.preview {
                            this.excluded = p.sessions.iter().map(|s| s.id.clone()).collect();
                        }
                        cx.notify();
                    }))),
            )
            .child(list);

        let included = self.included();
        let status = &p.status;
        let range = match (&p.first, &p.last) {
            (Some(a), Some(b)) if a == b => a.clone(),
            (Some(a), Some(b)) => format!("{a} to {b}"),
            _ => "unknown".into(),
        };
        let mut facts = detail_box(cx)
            .child(fact("Source", if p.source_dir.is_empty() { "-".to_string() } else { p.source_dir.clone() }, cx))
            .child(fact("Sessions", format!("{included} of {} ticked", p.sessions.len()), cx))
            .child(fact("Dates", range, cx));
        if status.runs > 0 {
            facts = facts.child(fact(
                "Earlier imports",
                format!("{} · {} read{}", plural(status.runs as usize, "run", "runs"), plural(status.imported_files as usize, "transcript", "transcripts"), status.completed_at.as_ref().map(|t| format!(" · last {}", catalog::short_stamp(t))).unwrap_or_default()),
                cx,
            ));
        }
        let note = tinted_box(theme.blue, cx).child(
            h_flex()
                .gap_3()
                .items_start()
                .child(div().pt_0p5().child(Icon::new(X::ShieldCheck).small().text_color(theme.blue)))
                .child(
                    div().flex_1().min_w_0().text_sm().whitespace_normal().child(
                        "Read-only: the transcripts are read, never changed or moved. Prompts, commands and excerpts pass a redaction filter for obvious secrets (keys, tokens, passwords) before the model sees them. That filter is a safety net, not a guarantee: untick sessions you would not paste into a chat.",
                    ),
                ),
        );
        let can_start = included > 0 && !self.starting;
        let run_row = h_flex()
            .gap_2()
            .child(self.run.clone())
            .child(
                Button::new("import-start")
                    .small()
                    .primary()
                    .icon(X::CirclePlay)
                    .label(format!("Import {}", plural(included, "session", "sessions")))
                    .loading(self.starting)
                    .disabled(!can_start)
                    .on_click(cx.listener(|this, _, _, cx| this.start(cx))),
            )
            .child(div().flex_1())
            .child(key_hint("ctrl-enter", "start", cx));

        let mut detail = v_flex()
            .gap_5()
            .child(div().text_sm().whitespace_normal().child(
                "An import session reads the ticked Claude Code sessions and suggests cards with evidence, work that already looks finished, skills and plugin ideas. Nothing is created until you confirm the results.",
            ))
            .child(facts)
            .child(note)
            .child(run_row);
        if !p.skipped.is_empty() {
            let mut b = detail_box(cx);
            for s in &p.skipped {
                b = b.child(div().text_xs().text_color(muted).child(s.clone()));
            }
            detail = detail.child(detail_section("NOT ATTRIBUTED TO THIS PROJECT", Some(plural(p.skipped.len(), "transcript", "transcripts")), cx).child(b));
        }
        if let Some(s) = p.sessions.get(self.selected) {
            let mut files = detail_box(cx);
            for f in s.files_touched.iter().take(15) {
                files = files.child(div().text_xs().font_family(theme.mono_font_family.clone()).child(f.clone()));
            }
            if s.files_touched.len() > 15 {
                files = files.child(div().text_xs().text_color(muted).child(format!("and {} more", s.files_touched.len() - 15)));
            }
            let mut sec = detail_section("SELECTED SESSION", Some(if self.excluded.contains(&s.id) { "not ticked".into() } else { "ticked".into() }), cx)
                .child(div().px_4().py_3().rounded(theme.radius_lg).border_1().border_color(theme.border).text_sm().whitespace_normal().child(if s.first_prompt.trim().is_empty() {
                    "(no prompt)".to_string()
                } else {
                    s.first_prompt.clone()
                }))
                .child(
                    detail_box(cx)
                        .child(fact("Started", catalog::short_stamp(&s.started), cx))
                        .child(fact("Ended", if s.ended.is_empty() { "-".to_string() } else { s.ended.clone() }, cx))
                        .child(fact("Messages", s.messages.to_string(), cx))
                        .child(fact("Size", fmt_bytes(s.bytes), cx))
                        .child(fact("Id", s.id.clone(), cx)),
                );
            if s.imported {
                sec = sec.child(div().text_xs().text_color(muted).child("An earlier import already read this transcript at its current size; it starts unticked."));
            }
            if !s.files_touched.is_empty() {
                sec = sec.child(section_label(format!("FILES TOUCHED ({})", s.files_touched.len()), cx)).child(files);
            }
            detail = detail.child(sec);
        }
        h_flex()
            .size_full()
            .child(list_pane)
            .child(
                div()
                    .id("import-detail")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scroll()
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            if window.focused(cx).is_none() {
                                this.focus_list(window, cx);
                            }
                        }),
                    )
                    .child(div().max_w(px(900.)).px_6().py_5().child(detail)),
            )
            .into_any_element()
    }

    // ---- running -------------------------------------------------------------------------------

    fn render_running(&self, sid: &SessionId, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let (title, state, gate) = match self.store.read(cx).session(sid) {
            Some(s) => (s.title.clone(), Some(s.state), s.token_gate),
            None => ("Import session".to_string(), None, None),
        };
        let open = {
            let sid = sid.clone();
            Button::new("import-open-session").small().outline().icon(X::ScrollText).label("Open session").on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::Go(Route::Session(sid.clone())))))
        };
        let mut body = v_flex()
            .gap_5()
            .child(
                h_flex()
                    .gap_3()
                    .child(Icon::new(X::Import).text_color(theme.primary))
                    .child(v_flex().flex_1().min_w_0().gap_1().child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(title)).child(h_flex().gap_2().children(state.map(|s| state_pill(s, cx))).child(div().text_xs().text_color(muted).child(sid.clone()))))
                    .child(open),
            );
        body = body.child(match gate {
            Some(g) => detail_section("TOKENS", Some("the limit is the audit token pause in Settings".into()), cx).child(token_meter(g.used_tokens, g.limit_tokens, cx)),
            None => detail_section("TOKENS", None, cx).child(div().text_sm().text_color(muted).child("Waiting for the session's first usage report.")),
        });
        if gate.is_some_and(|g| g.pause) {
            body = body.child(
                tinted_box(warn_text(cx), cx)
                    .child(h_flex().gap_2().child(Icon::new(X::Gauge).small().text_color(warn_text(cx))).child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("Paused at its token limit")))
                    .child(div().text_sm().whitespace_normal().child(
                        "The import has used the tokens its settings allow and waits for you. Continue lets it read on (it pauses again at the next multiple of the limit); Stop ends it and keeps what it found so far.",
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .pt_1()
                            .child(Button::new("import-continue").small().primary().icon(X::CirclePlay).label("Continue").loading(self.answering).on_click(cx.listener(|this, _, w, cx| this.answer(true, w, cx))))
                            .child(Button::new("import-stop").small().outline().label("Stop").disabled(self.answering).on_click(cx.listener(|this, _, w, cx| this.answer(false, w, cx))))
                            .child(div().flex_1())
                            .child(key_hint("alt-c", "continue", cx))
                            .child(key_hint("alt-s", "stop", cx)),
                    ),
            );
        } else {
            body = body
                .child(div().text_sm().whitespace_normal().child(
                    "The session reads the ticked transcripts and submits its suggestions. You can leave this view: the results show up here and in the inbox when it finishes. Nothing is created before you confirm them.",
                ))
                .child(h_flex().gap_2().child(Button::new("import-stop-run").small().ghost().label("Stop import").disabled(self.answering).on_click(cx.listener(|this, _, w, cx| this.answer(false, w, cx)))).child(key_hint("alt-s", "stop", cx)));
        }
        div()
            .id("import-running")
            .key_context("List Import")
            .track_focus(&self.focus)
            .size_full()
            .overflow_y_scroll()
            .child(div().max_w(px(760.)).px_6().py_5().child(body))
            .into_any_element()
    }

    // ---- results -------------------------------------------------------------------------------

    fn render_results(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let Some(r) = &self.results else {
            return v_flex()
                .size_full()
                .child(empty_state(X::Import, "Loading the results…", "", cx))
                .child(div().id("import-empty-keys").key_context("List Import").track_focus(&self.focus))
                .into_any_element();
        };
        let focused = self.focus.is_focused(window);
        let o = &r.outcome;
        let inbox_ids: HashSet<String> = self
            .store
            .read(cx)
            .inbox
            .iter()
            .filter_map(|x| match &x.kind {
                InboxKind::Proposal(p) => Some(p.id.clone()),
                _ => None,
            })
            .collect();
        let mut list = v_flex().id("import-results").flex_1().min_h_0().overflow_y_scroll().py_2();
        let mut last_group = "";
        for (ix, row) in r.rows.iter().copied().enumerate() {
            let (group, count) = match row {
                ImportRow::Card(_) => ("CARDS", o.cards.len()),
                ImportRow::Done(_) => ("ALREADY DONE?", o.done_candidates.len()),
                ImportRow::Skill(_) => ("SKILL PROPOSALS", o.skill_proposals.len()),
                ImportRow::Plugin(_) => ("PLUGIN IDEAS", o.plugin_suggestions.len()),
                ImportRow::Rejected(_) => ("NOT USED", o.rejected.len()),
            };
            if group != last_group {
                list = list.child(list_group(group, count, cx));
                last_group = group;
            }
            let (icon, color, title, trailing, sub) = match row {
                ImportRow::Card(i) => {
                    let c = &r.choices.cards[i];
                    let title = r.titles[i].read(cx).value().to_string();
                    (X::SquarePlus, theme.primary, if title.trim().is_empty() { "(no title)".to_string() } else { title }, c.column.label().to_string(), plural(o.cards[i].evidence.len(), "piece of evidence", "pieces of evidence"))
                }
                ImportRow::Done(i) => {
                    let d = &o.done_candidates[i];
                    (X::CircleCheck, theme.green, d.title.clone(), String::new(), if d.note.is_empty() { "looks finished in the history".to_string() } else { first_line(&d.note) })
                }
                ImportRow::Skill(i) => {
                    let p = &o.skill_proposals[i];
                    let name = match &p.target {
                        audit::ProposalTarget::Skill { name } => name.clone(),
                        _ => p.title.clone(),
                    };
                    let waiting = inbox_ids.contains(&p.id);
                    (X::Sparkles, if waiting { warn_text(cx) } else { muted }, name, if waiting { "waits for you".to_string() } else { "decided".to_string() }, p.title.clone())
                }
                ImportRow::Plugin(i) => {
                    let p = &o.plugin_suggestions[i];
                    (X::Puzzle, theme.primary, p.name.clone(), if r.choices.plugins[i] { "card".to_string() } else { String::new() }, first_line(&p.summary))
                }
                ImportRow::Rejected(i) => {
                    let x = &o.rejected[i];
                    (X::Ban, theme.danger, x.item.clone(), String::new(), x.reason.clone())
                }
            };
            let tick = r.choices.ticked(row);
            let lead = match tick {
                Some(t) => checkbox(("import-rtick", ix), t, cx)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.result_ix = ix;
                        if let Some(r) = &mut this.results {
                            r.choices.toggle(row);
                        }
                        cx.notify();
                    }))
                    .into_any_element(),
                None => div().w(px(28.)).flex_none().into_any_element(),
            };
            list = list.child(
                h_flex().items_start().child(lead).child(
                    list_row(("import-r", ix), Icon::new(icon), if tick == Some(false) { muted } else { color }, title, trailing, sub, self.result_ix == ix, focused, cx)
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.result_ix = ix;
                            window.focus(&this.focus, cx);
                            cx.notify();
                        })),
                ),
            );
        }
        let list_pane = v_flex()
            .id("import-rlist")
            .key_context("List Import")
            .track_focus(&self.focus)
            .w(px(400.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.select(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.select(1, cx)))
            .on_action(cx.listener(|this, _: &ItemToggle, _, cx| this.toggle(cx)))
            .on_action(cx.listener(|this, _: &OpenSelected, window, cx| {
                // Enter on a card goes to its title.
                if let (Some(ImportRow::Card(i)), Some(r)) = (this.current_row(), &this.results) {
                    r.titles[i].focus_handle(cx).focus(window, cx);
                }
            }))
            .child(list);
        let detail = self.render_result_detail(cx);
        h_flex()
            .size_full()
            .child(list_pane)
            .child(
                div()
                    .id("import-rdetail")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scroll()
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            if window.focused(cx).is_none() {
                                this.focus_list(window, cx);
                            }
                        }),
                    )
                    .child(div().max_w(px(900.)).px_6().py_5().child(detail)),
            )
            .into_any_element()
    }

    fn render_result_detail(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let (Some(row), Some(r)) = (self.current_row(), &self.results) else { return div() };
        let root = self.store.read(cx).project.as_ref().map(|p| p.root.clone());
        let o = &r.outcome;
        let toggle_button = |id: &'static str, on: bool, on_label: &'static str, off_label: &'static str, cx: &mut Context<Self>| {
            Button::new(id)
                .small()
                .when(on, |b| b.outline())
                .when(!on, |b| b.primary())
                .icon(if on { X::Square } else { X::SquareCheck })
                .label(if on { on_label } else { off_label })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let (Some(row), Some(r)) = (this.current_row(), &mut this.results) {
                        r.choices.toggle(row);
                    }
                    cx.notify();
                }))
        };
        match row {
            ImportRow::Card(i) => {
                let c = &r.choices.cards[i];
                let s = &o.cards[i];
                let col = c.column;
                let col_button = |id: (&'static str, usize), target: Column, cx: &mut Context<Self>| {
                    Button::new(id).xsmall().outline().label(target.label()).selected(col == target).on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(r) = &mut this.results {
                            r.choices.cards[i].column = target;
                        }
                        cx.notify();
                    }))
                };
                let mut body = v_flex()
                    .gap_4()
                    .child(
                        h_flex()
                            .gap_3()
                            .child(Icon::new(X::SquarePlus).text_color(if c.keep { theme.primary } else { muted }))
                            .child(div().flex_1().min_w_0().text_lg().font_weight(FontWeight::SEMIBOLD).child(if c.keep { "Suggested card" } else { "Suggested card (not created)" }))
                            .child(toggle_button("import-keep", c.keep, "Don't create", "Create this card", cx)),
                    )
                    .child(
                        v_flex().gap_1().child(section_label("TITLE", cx)).child(Input::new(&r.titles[i])),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(section_label("COLUMN", cx))
                            .child(col_button(("import-col-b", i), Column::Backlog, cx))
                            .child(col_button(("import-col-r", i), Column::Ready, cx))
                            .child(div().text_xs().text_color(muted).child(format!(
                                "suggested: {}",
                                match s.suggested_state {
                                    audit::SuggestedCardState::Backlog => "Backlog",
                                    audit::SuggestedCardState::Ready => "Ready",
                                }
                            ))),
                    )
                    .child(v_flex().gap_1().child(section_label("DESCRIPTION", cx)).child(Textarea::new(&r.descriptions[i]).h(px(120.))))
                    .child(v_flex().gap_1().child(section_label("ACCEPTANCE", cx)).child(Textarea::new(&r.acceptances[i]).h(px(80.))));
                body = body.child(detail_section("EVIDENCE", None, cx).child(evidence_list(&format!("imp-card-{i}"), &s.evidence, root, cx)));
                body
            }
            ImportRow::Done(i) => {
                let d = &o.done_candidates[i];
                v_flex()
                    .gap_4()
                    .child(
                        h_flex()
                            .gap_3()
                            .child(Icon::new(X::CircleCheck).text_color(theme.green))
                            .child(div().flex_1().min_w_0().text_lg().font_weight(FontWeight::SEMIBOLD).child(d.title.clone())),
                    )
                    .child(tinted_box(theme.green, cx).child(div().text_sm().whitespace_normal().child(
                        "This looks finished in the history. It is listed for you to check, and the import creates no card for it: nothing starts in Done. If a card for it is on the board, move it to Done yourself.",
                    )))
                    .when(!d.note.is_empty(), |b| b.child(div().text_sm().whitespace_normal().child(d.note.clone())))
                    .child(detail_section("EVIDENCE", None, cx).child(evidence_list(&format!("imp-done-{i}"), &d.evidence, root, cx)))
            }
            ImportRow::Skill(i) => {
                let p = &o.skill_proposals[i];
                match &self.proposal {
                    Some((id, view, _)) if *id == p.id => v_flex().gap_3().child(div().text_xs().text_color(muted).child("Skill proposals are decided here or in the inbox; they are not part of Confirm.")).child(view.clone()),
                    _ => v_flex()
                        .gap_4()
                        .child(h_flex().gap_3().child(Icon::new(X::Sparkles).text_color(muted)).child(div().flex_1().min_w_0().text_lg().font_weight(FontWeight::SEMIBOLD).child(p.title.clone())))
                        .child(div().text_sm().text_color(muted).child("Decided: this proposal is no longer in the inbox. Accepted skills are in the Skills view."))
                        .child(h_flex().gap_2().child(Button::new("import-skills").small().outline().icon(X::Sparkles).label("Open Skills").on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Skills)))))),
                }
            }
            ImportRow::Plugin(i) => {
                let p = &o.plugin_suggestions[i];
                let keep = r.choices.plugins[i];
                let facts = detail_box(cx)
                    .child(fact("Folder", format!(".driver/plugins/{}", p.name), cx))
                    .child(fact("Tools", if p.tools.is_empty() { "(none named)".to_string() } else { p.tools.join(", ") }, cx))
                    .child(fact("Panel", p.panel.clone().unwrap_or_else(|| "none".into()), cx))
                    .when(!p.benefit.is_empty(), |b| b.child(fact("Benefit", p.benefit.clone(), cx)));
                v_flex()
                    .gap_4()
                    .child(
                        h_flex()
                            .gap_3()
                            .child(Icon::new(X::Puzzle).text_color(theme.primary))
                            .child(div().flex_1().min_w_0().text_lg().font_weight(FontWeight::SEMIBOLD).child(p.name.clone()))
                            .child(toggle_button("import-plugin", keep, "Don't create a card", "Create card to build this", cx)),
                    )
                    .child(div().text_sm().whitespace_normal().child(p.summary.clone()))
                    .child(facts)
                    .child(div().text_xs().text_color(muted).whitespace_normal().child(
                        "A suggestion, not a proposal: nothing is written. Ticked, Confirm adds a card \"Build plugin …\" with this summary to the Backlog.",
                    ))
                    .child(detail_section("EVIDENCE", None, cx).child(evidence_list(&format!("imp-plugin-{i}"), &p.evidence, root, cx)))
            }
            ImportRow::Rejected(i) => {
                let x = &o.rejected[i];
                v_flex()
                    .gap_4()
                    .child(h_flex().gap_3().child(Icon::new(X::Ban).text_color(theme.danger)).child(div().flex_1().min_w_0().text_lg().font_weight(FontWeight::SEMIBOLD).child(x.item.clone())))
                    .child(tinted_box(theme.danger, cx).child(div().text_sm().child(format!("Not used: {}", x.reason))))
                    .child(div().text_xs().text_color(muted).whitespace_normal().child("The session submitted this but it failed validation (for example, no evidence). It is shown so nothing is dropped silently."))
            }
        }
    }
}

impl Render for ImportView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_results(window, cx);
        self.sync_proposal(window, cx);
        let phase = self.phase(cx);
        let outcome_waits = self.store.read(cx).init_status.state == InitState::OutcomeReady;
        let title = "Import from Claude Code history";
        let (header, body) = match &phase {
            Phase::Preview => {
                let subtitle = match &self.preview {
                    None => "reading the history…".to_string(),
                    Some(p) if p.sessions.is_empty() => "no sessions found".to_string(),
                    Some(p) => {
                        let range = match (&p.first, &p.last) {
                            (Some(a), Some(b)) => format!(" · {a} to {b}"),
                            _ => String::new(),
                        };
                        format!("{}{range} · {} ticked", plural(p.sessions.len(), "session", "sessions"), self.included())
                    }
                };
                let mut h = page_header(title, Some(subtitle.into()), cx).child(key_hint("space", "tick", cx)).child(key_hint("ctrl-enter", "start", cx));
                h = h.child(Button::new("import-reload").small().ghost().icon(X::RotateCcw).tooltip("Read the history again").loading(self.loading).on_click(cx.listener(|this, _, _, cx| this.load_preview(cx))));
                if outcome_waits {
                    h = h.child(Button::new("import-back-results").small().outline().label("Back to results").on_click(cx.listener(|this, _, window, cx| {
                        this.start_over = false;
                        this.focus_list(window, cx);
                        cx.notify();
                    })));
                }
                (h, self.render_preview(window, cx))
            }
            Phase::Running(sid) => (page_header(title, Some("import running".into()), cx), self.render_running(sid, cx)),
            Phase::Results => {
                let (subtitle, count) = match &self.results {
                    Some(r) => {
                        let o = &r.outcome;
                        (
                            format!(
                                "results · {} · {} · {} · {}",
                                plural(o.cards.len(), "card", "cards"),
                                plural(o.done_candidates.len(), "finished item", "finished items"),
                                plural(o.skill_proposals.len(), "skill", "skills"),
                                plural(o.plugin_suggestions.len(), "plugin idea", "plugin ideas")
                            ),
                            r.choices.card_count(),
                        )
                    }
                    None => ("results".to_string(), 0),
                };
                let h = page_header(title, Some(subtitle.into()), cx)
                    .child(key_hint("space", "tick", cx))
                    .child(key_hint("ctrl-enter", "confirm", cx))
                    .child(Button::new("import-new").small().ghost().icon(X::RotateCcw).label("New import").on_click(cx.listener(|this, _, window, cx| {
                        this.start_over = true;
                        this.load_preview(cx);
                        this.focus_list(window, cx);
                        cx.notify();
                    })))
                    .child(Button::new("import-discard").small().ghost().label("Create nothing").disabled(self.applying || self.results.is_none()).on_click(cx.listener(|this, _, w, cx| this.discard(w, cx))))
                    .child(
                        Button::new("import-confirm")
                            .small()
                            .primary()
                            .icon(IconName::Check)
                            .label(format!("Create {}", plural(count, "card", "cards")))
                            .loading(self.applying)
                            .disabled(self.results.is_none() || count == 0)
                            .on_click(cx.listener(|this, _, w, cx| this.confirm(w, cx))),
                    );
                (h, self.render_results(window, cx))
            }
        };
        v_flex()
            .id("import")
            .key_context("ImportForm")
            .size_full()
            .on_action(cx.listener(|this, _: &AcceptItem, w, cx| this.accept(w, cx)))
            .on_action(cx.listener(|this, _: &ItemActivate, w, cx| this.answer(true, w, cx)))
            .on_action(cx.listener(|this, _: &ItemDisable, w, cx| this.answer(false, w, cx)))
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
    }
}
