//! One proposal, as the inbox, the Skills view and the import results show it: what it targets,
//! the change as a diff (checks with their full script), evidence links, the context cost (an
//! estimate), and Accept / Edit then accept / Reject. Working-agreement proposals show the user's
//! sentence next to the resulting rules and apply only on Confirm.
//!
//! Keys (key context "Proposal", on the view's own focus; the editor and note inputs sit outside
//! it so typing never triggers them): ctrl-enter accept, alt-e edit, alt-r reject, escape back.

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    text::TextView,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::model::proposal as pm;
use crate::store::{self, Store};
use driver_proto::agreement::{PermissionRule, RuleAction};
use driver_proto::audit::{EvidenceSource, Proposal, ProposalAction, ProposalContent, ProposalOrigin, ProposalState, ProposalTarget};

pub enum ProposalEvent {
    /// The proposal was decided (the parent may move on to the next item).
    Decided,
    /// Escape: give focus back to the list.
    Back,
}

#[derive(Clone, Debug, PartialEq)]
enum Base {
    /// Not needed (additions, agreement proposals).
    None,
    Loading,
    Known(String),
    /// The current text could not be read; the diff shows the edits alone.
    Unknown,
}

pub struct ProposalView {
    store: Entity<Store>,
    pub proposal: Proposal,
    base: Base,
    editor: Option<Entity<TextareaState>>,
    note: Entity<InputState>,
    rejecting: bool,
    busy: bool,
    focus: FocusHandle,
    /// Prefix for element ids, so two proposal views in one window never collide.
    key: SharedString,
    _editor_sub: Option<Subscription>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for ProposalView {}
impl EventEmitter<ProposalEvent> for ProposalView {}

impl Focusable for ProposalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ProposalView {
    pub fn new(store: Entity<Store>, proposal: Proposal, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let note = cx.new(|cx| InputState::new(window, cx).placeholder("Why not? (optional, kept with the decision)"));
        let key: SharedString = format!("prop-{}", proposal.id).into();
        // Enter in the note rejects; Escape is handled by the input itself (blur), so the note
        // closes with the explicit "Reject now" / Escape on the view.
        let subs = vec![cx.subscribe_in(&note, window, |this: &mut Self, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.reject(window, cx);
            }
        })];
        let mut this = Self { store, proposal, base: Base::None, editor: None, note, rejecting: false, busy: false, focus: cx.focus_handle(), key, _editor_sub: None, _subs: subs };
        this.load_base(cx);
        this
    }

    pub fn id(&self) -> &str {
        &self.proposal.id
    }

    /// Replaces the proposal (same id, newer state) without losing an open editor.
    pub fn set_proposal(&mut self, p: Proposal, cx: &mut Context<Self>) {
        if p != self.proposal {
            self.proposal = p;
            cx.notify();
        }
    }

    /// Reads the target's current text so edits show as a real diff.
    fn load_base(&mut self, cx: &mut Context<Self>) {
        let p = &self.proposal;
        if p.action == ProposalAction::Add || matches!(p.target, ProposalTarget::WorkingAgreement) {
            self.base = Base::None;
            return;
        }
        self.base = Base::Loading;
        let core = self.store.read(cx).core();
        let target = p.target.clone();
        cx.spawn(async move |this, cx| {
            let text: Option<String> = match target {
                ProposalTarget::Skill { name } => core
                    .skill_get(name, Some(audit::SkillScope::Project))
                    .await
                    .ok()
                    .and_then(|files| files.into_iter().find(|f| f.path.eq_ignore_ascii_case("SKILL.md")).map(|f| f.text)),
                ProposalTarget::Guideline { name } => core.guideline_list().await.ok().and_then(|g| g.guidelines.into_iter().find(|g| g.name == name).map(|g| g.text)),
                ProposalTarget::Check { name } => core.check_list().await.ok().and_then(|c| c.checks.into_iter().find(|c| c.info.name == name || c.info.file == name).map(|c| c.script)),
                ProposalTarget::ManualGuide => core.manual_get().await.ok().flatten().map(|m| m.text),
                ProposalTarget::WorkingAgreement => None,
            };
            this.update(cx, |this, cx| {
                this.base = text.map(Base::Known).unwrap_or(Base::Unknown);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn base_text(&self) -> Option<&str> {
        match &self.base {
            Base::Known(t) => Some(t),
            _ => None,
        }
    }

    fn pending(&self) -> bool {
        self.proposal.state == ProposalState::Pending
    }

    fn is_agreement(&self) -> bool {
        matches!(self.proposal.content, ProposalContent::Agreement { .. })
    }

    /// The text the inline editor starts from, when the change is text at all.
    fn editable_text(&self) -> Option<String> {
        if self.proposal.action == ProposalAction::Remove {
            return None;
        }
        pm::resulting_text(&self.proposal.content, self.base_text())
    }

    pub fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.pending() || self.busy {
            return;
        }
        if let Some(editor) = &self.editor {
            let text = editor.read(cx).value().to_string();
            let files = match &self.proposal.content {
                ProposalContent::Full { files, .. } => files.clone(),
                _ => Vec::new(),
            };
            self.decide(ProposalDecision::AcceptEdited(ProposalContent::Full { text, files }), window, cx);
        } else {
            self.decide(ProposalDecision::Accept, window, cx);
        }
    }

    pub fn edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.pending() || self.is_agreement() {
            return;
        }
        let Some(text) = self.editable_text() else { return };
        let editor = cx.new(|cx| TextareaState::new(window, cx).default_value(text).soft_wrap(true).rows(14));
        let h = editor.focus_handle(cx);
        // Ctrl+Enter in the editor accepts the edited version (Enter is a newline).
        self._editor_sub = Some(cx.subscribe_in(&editor, window, |this: &mut Self, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { secondary: true, .. } = ev {
                this.accept(window, cx);
            }
        }));
        self.editor = Some(editor);
        self.rejecting = false;
        h.focus(window, cx);
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub fn reject(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.pending() || self.busy {
            return;
        }
        if !self.rejecting {
            // First press opens the note; the second (or Enter in the note) rejects.
            self.rejecting = true;
            self.editor = None;
            let h = self.note.focus_handle(cx);
            h.focus(window, cx);
            cx.notify();
            return;
        }
        let note = self.note.read(cx).value().trim().to_string();
        self.decide(ProposalDecision::Reject { note: (!note.is_empty()).then_some(note) }, window, cx);
    }

    fn decide(&mut self, decision: ProposalDecision, window: &mut Window, cx: &mut Context<Self>) {
        self.busy = true;
        cx.notify();
        let fut = self.store.read(cx).core().decide_proposal(self.proposal.id.clone(), decision.clone());
        let state = match decision {
            ProposalDecision::Accept => ProposalState::Accepted,
            ProposalDecision::AcceptEdited(_) => ProposalState::EditedAccepted,
            ProposalDecision::Reject { .. } => ProposalState::Rejected,
        };
        store::call_or(
            &self.store,
            cx,
            "Deciding the proposal",
            fut,
            move |this: &mut Self, _, cx| {
                this.busy = false;
                this.editor = None;
                this.rejecting = false;
                this.proposal.state = state;
                cx.emit(ProposalEvent::Decided);
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                this.busy = false;
                cx.notify();
            },
        );
        window.focus(&self.focus, cx);
    }

    fn back(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.editor.is_some() || self.rejecting {
            self.editor = None;
            self.rejecting = false;
            cx.notify();
        } else {
            cx.emit(ProposalEvent::Back);
        }
    }

    // ---- rendering -----------------------------------------------------------------------------

    fn render_meta(&self, cx: &App) -> Div {
        let theme = cx.theme();
        let p = &self.proposal;
        let action_color = match p.action {
            ProposalAction::Add => theme.green,
            ProposalAction::Edit => theme.blue,
            ProposalAction::Remove => theme.danger,
        };
        let origin = match &p.origin {
            ProposalOrigin::Audit { .. } => "from an audit".to_string(),
            ProposalOrigin::Init { .. } => "from the Claude Code history import".to_string(),
            ProposalOrigin::ReferenceRepos { repos, .. } => format!("from reference repositories ({})", repos.join(", ")),
            ProposalOrigin::Automatic { reason } => format!("automatic: {reason}"),
            ProposalOrigin::WorkSession { session_id } => match self.store.read(cx).session(session_id.as_str()) {
                Some(s) => format!("from session \"{}\"", s.title),
                None => "from a work session".to_string(),
            },
        };
        let state = match p.state {
            ProposalState::Pending => None,
            ProposalState::Accepted => Some(("Accepted", theme.green)),
            ProposalState::EditedAccepted => Some(("Accepted with your edits", theme.green)),
            ProposalState::Rejected => Some(("Rejected", theme.muted_foreground)),
        };
        h_flex()
            .gap_1p5()
            .flex_wrap()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(pill(pm::action_label(p.action), action_color, cx))
            .child(pill(pm::target_label(&p.target), theme.primary, cx))
            .when_some(state, |d, (label, c)| d.child(pill(label, c, cx)))
            .child(div().child(format!("{origin} · {}", crate::model::catalog::short_stamp(&p.created))))
    }

    fn render_cost(&self, cx: &App) -> Div {
        let theme = cx.theme();
        let c = &self.proposal.cost;
        let color = if c.delta_tokens > 0 { warn_text(cx) } else if c.delta_tokens < 0 { theme.green } else { theme.muted_foreground };
        h_flex()
            .gap_2()
            .items_start()
            .text_sm()
            .child(Icon::new(X::Gauge).small().text_color(color))
            .child(
                v_flex()
                    .gap_0p5()
                    .child(h_flex().gap_2().child(div().font_weight(FontWeight::MEDIUM).text_color(color).child(pm::delta_label(c.delta_tokens))).child(pill("estimate", theme.muted_foreground, cx)))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(pm::cost_line(c))),
            )
    }

    fn render_evidence(&self, cx: &mut Context<Self>) -> Div {
        let root = self.store.read(cx).project.as_ref().map(|p| p.root.clone());
        let key = self.key.clone();
        evidence_list(&key, &self.proposal.evidence, root, cx)
    }

    fn render_change(&self, cx: &App) -> Div {
        let theme = cx.theme();
        let p = &self.proposal;
        let mut out = v_flex().gap_3();
        match &p.content {
            ProposalContent::Agreement { preset, rules, instruction } => {
                let sentence = instruction.clone().unwrap_or_else(|| "(no sentence: proposed by an audit)".into());
                let mut rule_list = v_flex().gap_1();
                if let Some(pr) = preset {
                    rule_list = rule_list.child(h_flex().gap_2().text_sm().child(pill("preset", theme.blue, cx)).child(pr.as_str()));
                }
                for r in rules {
                    rule_list = rule_list.child(rule_row(r, cx));
                }
                if rules.is_empty() {
                    rule_list = rule_list.child(div().text_sm().text_color(theme.muted_foreground).child("No rules."));
                }
                out = out.child(
                    h_flex()
                        .gap_4()
                        .items_start()
                        .child(
                            v_flex()
                                .w(px(280.))
                                .flex_none()
                                .gap_1p5()
                                .child(section_label("YOU SAID", cx))
                                .child(div().p_3().rounded(theme.radius_lg).border_l_2().border_color(theme.primary).bg(theme.secondary.opacity(0.5)).text_sm().child(format!("\u{201c}{sentence}\u{201d}"))),
                        )
                        .child(v_flex().flex_1().min_w_0().gap_1p5().child(section_label("RESULTING RULES", cx)).child(rule_list)),
                );
                out = out.child(div().text_xs().text_color(theme.muted_foreground).child("Nothing changes until you confirm. Rejecting keeps the agreement as it is."));
            }
            _ => {
                let diff = pm::proposal_diff(p.action, &p.content, self.base_text());
                let note = match (&self.base, p.action) {
                    (Base::Loading, _) => "reading the current text...",
                    (Base::Unknown, ProposalAction::Edit) => "current text unavailable: showing the edits alone",
                    (_, ProposalAction::Add) => "new",
                    _ => "",
                };
                out = out.child(
                    v_flex()
                        .gap_1p5()
                        .child(h_flex().gap_2().child(section_label("CHANGE", cx)).child(div().text_xs().text_color(theme.muted_foreground).child(note)))
                        .child(if diff.is_empty() {
                            div().text_sm().text_color(theme.muted_foreground).child(if p.action == ProposalAction::Remove { "Removes the target entirely." } else { "No textual change." })
                        } else {
                            diff_block(&diff, 400, cx)
                        }),
                );
                // Checks are code that runs: always the full script, not only the diff.
                if let (ProposalTarget::Check { .. }, ProposalContent::Full { text, .. }) = (&p.target, &p.content) {
                    out = out.child(v_flex().gap_1p5().child(section_label("FULL SCRIPT", cx)).child(code_block(text.clone(), cx)));
                }
                if let ProposalContent::Full { files, .. } = &p.content {
                    for f in files {
                        out = out.child(v_flex().gap_1p5().child(section_label(format!("FILE {}", f.path), cx)).child(code_block(f.text.clone(), cx)));
                    }
                }
            }
        }
        out
    }

    fn render_actions(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        if !self.pending() {
            let when = self.proposal.decided.as_deref().map(crate::model::catalog::short_stamp).unwrap_or_default();
            let note = self.proposal.decision_note.clone();
            return v_flex()
                .gap_1()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(format!("Decided {when}"))
                .when_some(note, |d, n| d.child(format!("Note: {n}")));
        }
        let agreement = self.is_agreement();
        let can_edit = !agreement && self.editable_text().is_some();
        let k = self.key.clone();
        let mut bar = h_flex().gap_2().flex_wrap();
        if let Some(editor) = &self.editor {
            bar = bar
                .child(Button::new(SharedString::from(format!("{k}-accept-edited"))).small().primary().icon(IconName::Check).label("Accept edited").loading(self.busy).on_click(cx.listener(|this, _, w, cx| this.accept(w, cx))))
                .child(Button::new(SharedString::from(format!("{k}-cancel-edit"))).small().ghost().label("Cancel edit").on_click(cx.listener(|this, _, w, cx| this.cancel_edit(w, cx))));
            return v_flex()
                .gap_2()
                .child(section_label("YOUR VERSION", cx))
                .child(div().w_full().min_w_0().child(Textarea::new(editor).w_full().h(px(300.)).font_family(theme.mono_font_family.clone())))
                .child(h_flex().gap_2().child(bar).child(div().flex_1()).child(key_hint("ctrl-enter", "accept", cx)).child(key_hint("escape", "cancel", cx)));
        }
        bar = bar
            .child(
                Button::new(SharedString::from(format!("{k}-accept")))
                    .small()
                    .primary()
                    .icon(IconName::Check)
                    .label(if agreement { "Confirm" } else { "Accept" })
                    .loading(self.busy)
                    .on_click(cx.listener(|this, _, w, cx| this.accept(w, cx))),
            )
            .when(can_edit, |d| {
                d.child(Button::new(SharedString::from(format!("{k}-edit"))).small().outline().icon(X::SquarePen).label("Edit, then accept").on_click(cx.listener(|this, _, w, cx| this.edit(w, cx))))
            })
            .child(Button::new(SharedString::from(format!("{k}-reject"))).small().ghost().label(if self.rejecting { "Reject now" } else { "Reject" }).on_click(cx.listener(|this, _, w, cx| this.reject(w, cx))));
        v_flex()
            .gap_2()
            .when(self.rejecting, |d| d.child(Input::new(&self.note).small()))
            .child(
                h_flex()
                    .gap_2()
                    .child(bar)
                    .child(div().flex_1())
                    .child(key_hint("ctrl-enter", if agreement { "confirm" } else { "accept" }, cx))
                    .when(can_edit, |d| d.child(key_hint("alt-e", "edit", cx)))
                    .child(key_hint("alt-r", "reject", cx)),
            )
    }
}

/// Evidence rows; the ones that point somewhere openable are links (a session at the cited event,
/// a file in the editor, the checks view).
pub fn evidence_list<V: EventEmitter<Nav> + 'static>(key: &str, evidence: &[audit::Evidence], root: Option<std::path::PathBuf>, cx: &mut Context<V>) -> Div {
    let theme = cx.theme().clone();
    let mut list = v_flex().gap_1();
    for (i, e) in evidence.iter().enumerate() {
        let label = pm::evidence_label(e);
        let nav: Option<Nav> = match &e.source {
            EvidenceSource::Event { session_id: Some(s), seq } => Some(Nav::SessionEvent { session_id: s.to_string(), seq: *seq }),
            EvidenceSource::Session { session_id } => Some(Nav::Go(Route::Session(session_id.to_string()))),
            EvidenceSource::File { path, .. } => root.clone().map(|cwd| Nav::Editor { cwd, files: vec![path.clone()] }),
            EvidenceSource::Check { .. } => Some(Nav::Go(Route::Checks)),
            _ => None,
        };
        let icon = match &e.source {
            EvidenceSource::Event { .. } | EvidenceSource::Session { .. } => X::ScrollText,
            EvidenceSource::CliSession { .. } => X::RotateCcwClock,
            EvidenceSource::File { .. } | EvidenceSource::ReferenceFile { .. } => X::FileCode,
            EvidenceSource::Check { .. } => X::ListChecks,
        };
        let row = h_flex()
            .id(SharedString::from(format!("{key}-ev-{i}")))
            .gap_2()
            .text_sm()
            .child(Icon::new(icon).xsmall().text_color(theme.muted_foreground))
            .child(div().flex_1().min_w_0().truncate().child(label));
        list = list.child(match nav {
            Some(nav) => row
                .cursor_pointer()
                .text_color(theme.link)
                .hover(|s| s.underline())
                .on_click(cx.listener(move |_, _, _, cx: &mut Context<V>| cx.emit(nav.clone())))
                .into_any_element(),
            None => row.text_color(theme.foreground).into_any_element(),
        });
    }
    if evidence.is_empty() {
        list = list.child(div().text_sm().text_color(theme.muted_foreground).child("No evidence attached."));
    }
    list
}

fn rule_row(r: &PermissionRule, cx: &App) -> Div {
    let theme = cx.theme();
    let (label, color) = match r.action {
        RuleAction::Allow => ("allow", theme.green),
        RuleAction::Ask => ("ask", warn_text(cx)),
        RuleAction::Deny => ("deny", theme.danger),
    };
    h_flex()
        .gap_2()
        .text_sm()
        .child(div().w(px(48.)).flex_none().child(pill(label, color, cx)))
        .child(div().flex_none().font_family(theme.mono_font_family.clone()).font_weight(FontWeight::SEMIBOLD).child(r.tool.clone()))
        .child(div().flex_none().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(r.pattern.clone().unwrap_or_else(|| "(any)".into())))
        .child(div().flex_1().min_w_0().truncate().text_xs().text_color(theme.muted_foreground).child(r.reason.clone().unwrap_or_default()))
}

impl Render for ProposalView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = &self.proposal;
        let rationale = p.rationale.clone();
        let title = p.title.clone();
        let meta = self.render_meta(cx);
        let cost = self.render_cost(cx);
        let change = self.render_change(cx);
        let evidence = self.render_evidence(cx);
        let n_evidence = self.proposal.evidence.len();
        let actions = self.render_actions(cx);
        let theme = cx.theme();
        v_flex()
            .gap_4()
            .child(
                // Keyed part: the chords live here; the editor and the note input are siblings.
                v_flex()
                    .id(SharedString::from(format!("{}-body", self.key)))
                    .key_context("Proposal")
                    .track_focus(&self.focus)
                    .gap_4()
                    .on_action(cx.listener(|this, _: &AcceptItem, w, cx| this.accept(w, cx)))
                    .on_action(cx.listener(|this, _: &EditItem, w, cx| this.edit(w, cx)))
                    .on_action(cx.listener(|this, _: &RejectItem, w, cx| this.reject(w, cx)))
                    .on_action(cx.listener(|this, _: &Back, w, cx| this.back(w, cx)))
                    .child(focus_bar(self.focus.is_focused(_window), cx))
                    .child(h_flex().gap_3().items_start().child(div().pt_0p5().child(Icon::new(X::FilePen).text_color(theme.primary))).child(v_flex().flex_1().min_w_0().gap_1().child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(title)).child(meta)))
                    .when(!rationale.is_empty(), |d| d.child(div().text_sm().child(TextView::markdown(SharedString::from(format!("{}-why", self.key)), rationale).selectable(true))))
                    .child(cost)
                    .child(change)
                    .when(n_evidence > 0, |d| d.child(v_flex().gap_1p5().child(section_label(format!("EVIDENCE ({n_evidence})"), cx)).child(evidence))),
            )
            .child(actions)
    }
}
