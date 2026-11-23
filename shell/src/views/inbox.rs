//! Inbox: everything waiting on the user that is not a review. Permission requests, failed
//! sessions, notices (a queued branch needs an update), and workspaces left over from a crash.
//! Which buttons an item shows comes from the item's `actions` (decided by the core).
//!
//! The list pane carries the "Inbox" key context (a / shift-a / d answer the selected permission);
//! the message input lives in the detail pane, outside that context, so typing never triggers them.

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::code_viewer::CodeViewer;
use super::common::*;
use super::proposal::{ProposalEvent, ProposalView, evidence_list};
use super::question::{QuestionEvent, QuestionForm, question_icon};
use super::run_picker::RunPicker;
use super::session::clip;
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::model::proposal::{self as pm, CapKind, Mark};
use crate::model::transcript::tool_summary;
use crate::store::{self, Store};

pub struct InboxView {
    store: Entity<Store>,
    selected: usize,
    focus: FocusHandle,
    scroll: ScrollHandle,
    message: Entity<InputState>,
    /// Detail of the selected proposal (kept while the same proposal stays selected).
    proposal: Option<(Entity<ProposalView>, [Subscription; 2])>,
    /// Form of the selected question (kept while the same question stays selected).
    question: Option<(Entity<QuestionForm>, Subscription)>,
    /// Code of the selected activation request: (plugin, fingerprint, viewer).
    code: Option<(String, String, Entity<CodeViewer>)>,
    /// Backend and model for "Run audit" on a hint.
    run: Entity<RunPicker>,
    /// Focus of the activation and hint detail panes (their chords live there).
    detail_focus: FocusHandle,
    busy: bool,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for InboxView {}

impl Focusable for InboxView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn rank(item: &InboxItem) -> u8 {
    match item.kind {
        InboxKind::Permission(_) => 0,
        InboxKind::Question(_) => 1,
        InboxKind::TokenGate(_) => 2,
        InboxKind::PluginActivation(_) => 3,
        InboxKind::McpApproval(_) => 3,
        InboxKind::FailedSession(_) => 4,
        InboxKind::InitOutcome { .. } => 5,
        InboxKind::Proposal(_) => 6,
        InboxKind::Hint(_) => 7,
        InboxKind::Notice(_) => 8,
        InboxKind::Leftover(_) => 9,
    }
}

/// Permission requests and questions first (an agent is blocked on them), then failures,
/// notices, leftovers.
/// Stable within a group, so the core's order (oldest first) is kept.
pub fn ordered(items: &[InboxItem]) -> Vec<InboxItem> {
    let mut v = items.to_vec();
    v.sort_by_key(rank);
    v
}

fn group_label(item: &InboxItem) -> &'static str {
    match item.kind {
        InboxKind::Permission(_) => "PERMISSION REQUESTS",
        InboxKind::Question(_) => "QUESTIONS FROM AGENTS",
        InboxKind::FailedSession(_) => "FAILED SESSIONS",
        InboxKind::Notice(_) => "NOTICES",
        InboxKind::Leftover(_) => "LEFT OVER AFTER A CRASH",
        InboxKind::PluginActivation(_) => "PLUGINS WAITING FOR ACTIVATION",
        InboxKind::McpApproval(_) => "MCP SERVERS WAITING FOR APPROVAL",
        InboxKind::Hint(_) => "AUDIT HINTS",
        InboxKind::Proposal(_) => "PROPOSALS",
        InboxKind::TokenGate(_) => "PAUSED AT THE TOKEN LIMIT",
        InboxKind::InitOutcome { .. } => "IMPORT RESULTS",
    }
}

impl InboxView {
    pub fn new(store: Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let message = cx.new(|cx| InputState::new(window, cx).placeholder("Optional message to the agent (sent with the answer)"));
        let subs = vec![
            cx.observe(&store, |_, _, cx| cx.notify()),
            cx.subscribe_in(&message, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary, .. } = ev {
                    // Enter allows once; Ctrl+Enter denies (a message is most useful with a denial).
                    let d = if *secondary { PermissionDecision::Deny } else { PermissionDecision::Allow };
                    this.answer(d, window, cx);
                }
            }),
        ];
        let run = cx.new(|cx| RunPicker::new(&store, window, cx));
        Self {
            store,
            selected: 0,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            message,
            proposal: None,
            question: None,
            code: None,
            run,
            detail_focus: cx.focus_handle(),
            busy: false,
            _subs: subs,
        }
    }

    fn items(&self, cx: &App) -> Vec<InboxItem> {
        ordered(&self.store.read(cx).inbox)
    }

    fn current(&self, cx: &App) -> Option<InboxItem> {
        let items = self.items(cx);
        items.get(self.selected.min(items.len().saturating_sub(1))).cloned()
    }

    fn select(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.store.read(cx).inbox.len();
        if n == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).clamp(0, n as isize - 1) as usize;
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn answer(&mut self, decision: PermissionDecision, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.current(cx) else { return };
        if !matches!(item.kind, InboxKind::Permission(_)) {
            return;
        }
        let msg = self.message.read(cx).value().trim().to_string();
        self.message.update(cx, |m, cx| m.set_value("", window, cx));
        let fut = self.store.read(cx).core().answer_permission(item.id, decision, (!msg.is_empty()).then_some(msg));
        store::fire(&self.store, cx, "Answering the permission request", fut);
        window.focus(&self.focus, cx);
    }

    fn resolve(&mut self, action: InboxAction, cx: &mut Context<Self>) {
        let Some(item) = self.current(cx) else { return };
        let fut = self.store.read(cx).core().resolve_inbox(item.id.clone(), action);
        let verb = match action {
            InboxAction::OpenAsReview => "Opening the leftover as a review",
            InboxAction::Keep => "Keeping the leftover",
            InboxAction::Delete => "Deleting the leftover",
            InboxAction::Resume => "Resuming the session",
            InboxAction::Dismiss => "Dismissing",
            InboxAction::StartAudit => "Starting the audit",
            InboxAction::Accept => "Accepting",
            InboxAction::Reject => "Rejecting",
            InboxAction::Continue => "Continuing the session",
            InboxAction::Stop => "Stopping the session",
        };
        match (action, &item.kind) {
            // The new changeset shows up in the queue; take the user there.
            (InboxAction::OpenAsReview, _) => store::call(&self.store, cx, verb, fut, |_: &mut Self, _, cx| cx.emit(Nav::Go(Route::ReviewQueue))),
            (InboxAction::Resume, InboxKind::FailedSession(f)) => {
                let id = f.session_id.clone();
                store::call(&self.store, cx, verb, fut, move |_: &mut Self, _, cx| cx.emit(Nav::Go(Route::Session(id))))
            }
            _ => store::fire(&self.store, cx, verb, fut),
        }
    }

    fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(InboxItem { kind: InboxKind::Leftover(l), .. }) = self.current(cx) else { return };
        let weak = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let weak = weak.clone();
            alert
                .title("Delete this workspace?")
                .description(format!(
                    "{} is removed with its {} uncommitted file(s){}. This cannot be undone.",
                    shorten_path(&l.path),
                    l.uncommitted_files,
                    l.branch.as_ref().map(|b| format!(" and branch {b} ({} unmerged commit(s))", l.unmerged_commits)).unwrap_or_default()
                ))
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                // Centered: at the default top offset it covered the detail header it is about.
                .centered()
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| this.resolve(InboxAction::Delete, cx)).ok();
                    true
                })
        });
    }

    /// "Resolve in session": the notice's changeset no longer merges cleanly; its session merges
    /// the base branch and resolves the conflicts, and the user lands in the session.
    fn resolve_in_session(&mut self, changeset: ChangesetId, window: &mut Window, cx: &mut Context<Self>) {
        let ok = self.store.read(cx).changeset(&changeset).is_some_and(|c| self.store.read(cx).can_resolve(c));
        if ok {
            store::resolve_in_session(&self.store, changeset, window, cx, |_, session, _, cx| {
                cx.emit(Nav::GoFrom { from: Route::Inbox, to: Route::Session(session) })
            });
        }
    }

    /// Ctrl+Shift+R on the list: "Resolve in session" for a selected needs-update notice.
    fn resolve_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(InboxItem { kind: InboxKind::Notice(InboxNotice { needs_update: true, changeset_id: Some(cs), .. }), .. }) = self.current(cx) {
            self.resolve_in_session(cs, window, cx);
        }
    }

    /// Enter on the list: the natural next step for the selected item.
    fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.current(cx) else { return };
        match item.kind {
            InboxKind::Permission(_) => {
                let h = self.message.focus_handle(cx);
                h.focus(window, cx);
            }
            InboxKind::Question(_) => {
                if let Some((form, _)) = &self.question {
                    let h = form.focus_handle(cx);
                    window.focus(&h, cx);
                    cx.notify();
                }
            }
            InboxKind::FailedSession(f) => cx.emit(Nav::Go(Route::Session(f.session_id))),
            InboxKind::Leftover(_) if item.actions.contains(&InboxAction::OpenAsReview) => self.resolve(InboxAction::OpenAsReview, cx),
            InboxKind::Leftover(_) => {}
            InboxKind::PluginActivation(_) | InboxKind::McpApproval(_) | InboxKind::Hint(_) | InboxKind::Proposal(_) | InboxKind::TokenGate(_) => {
                self.focus_detail(window, cx)
            }
            InboxKind::InitOutcome { .. } => cx.emit(Nav::Go(Route::Import)),
            InboxKind::Notice(n) => {
                if let Some(cs) = n.changeset_id {
                    cx.emit(Nav::Go(Route::Review(cs)));
                } else if let Some(s) = n.session_id {
                    cx.emit(Nav::Go(Route::Session(s)));
                }
            }
        }
    }

    fn render_list(&self, items: &[InboxItem], window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let focused = self.focus.is_focused(window);
        let mut list = v_flex().id("inbox-rows").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.scroll).pb_2();
        let mut last_group = "";
        for (i, item) in items.iter().enumerate() {
            let group = group_label(item);
            if group != last_group {
                last_group = group;
                let n = items.iter().filter(|x| group_label(x) == group).count();
                list = list.child(h_flex().px_4().pt_3().pb_1().gap_2().child(section_label(group, cx)).child(div().text_xs().text_color(theme.muted_foreground).child(n.to_string())));
            }
            let selected = i == self.selected;
            let (icon, color, title, sub): (Icon, Hsla, String, String) = match &item.kind {
                InboxKind::Permission(p) => (Icon::new(X::ShieldAlert), warn_text(cx), format!("Allow {}?", p.tool), format!("{} · {}", p.session_title, tool_summary(&p.tool, &p.input))),
                InboxKind::Question(q) => {
                    let session = self.store.read(cx).session(&q.session_id.0).map(|s| s.title.clone()).unwrap_or_else(|| q.session_id.0.clone());
                    let what = match q.kind {
                        QuestionKind::Plan => "plan approval".to_string(),
                        QuestionKind::Ask => q.questions.iter().map(|x| x.header.as_str()).filter(|h| !h.is_empty()).collect::<Vec<_>>().join(" · "),
                    };
                    let sub = if what.is_empty() { session } else { format!("{session} · {what}") };
                    (question_icon(), warn_text(cx), q.summary(), sub)
                }
                InboxKind::FailedSession(f) => (Icon::new(X::OctagonX), theme.danger, f.session_title.clone(), f.error.lines().next().unwrap_or_default().to_string()),
                InboxKind::Notice(n) => (Icon::new(X::Info), if n.needs_update { warn_text(cx) } else { theme.blue }, n.title.clone(), n.detail.lines().next().unwrap_or_default().to_string()),
                InboxKind::Leftover(l) => (
                    Icon::new(X::FolderGit2),
                    theme.muted_foreground,
                    shorten_path(&l.path),
                    format!("{} uncommitted · {} unmerged commit(s)", l.uncommitted_files, l.unmerged_commits),
                ),
                InboxKind::PluginActivation(r) => (
                    Icon::new(X::Puzzle),
                    warn_text(cx),
                    format!("Activate plugin {}?", r.name),
                    if r.changes.is_empty() { format!("new · runs {}", r.manifest.server.command) } else { format!("changed since approval · {}", plural(r.changes.len(), "change", "changes")) },
                ),
                InboxKind::McpApproval(r) => (Icon::new(X::Plug), warn_text(cx), format!("Connect MCP server {}?", r.name), format!("asked by an agent · {}", r.transport.summary())),
                InboxKind::Hint(h) => (Icon::new(X::Lightbulb), theme.blue, h.title.clone(), h.summary.lines().next().unwrap_or_default().to_string()),
                InboxKind::Proposal(p) => (Icon::new(X::FilePen), theme.primary, p.title.clone(), proposal_subtitle(p)),
                InboxKind::TokenGate(g) => (Icon::new(X::Gauge), warn_text(cx), format!("{} paused", g.session_title), token_gate_line(g.status.as_ref())),
                InboxKind::InitOutcome { title, detail, .. } => (Icon::new(X::Import), theme.primary, title.clone(), detail.lines().next().unwrap_or_default().to_string()),
            };
            list = list.child(
                h_flex()
                    .id(("inbox-row", i))
                    .relative()
                    .mx_2()
                    .px_2()
                    .py_2()
                    .gap_2p5()
                    .items_start()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .when(selected, |d| d.bg(theme.list_active))
                    .when(selected && focused, |d| d.child(div().absolute().left_0().top_1().bottom_1().w(px(2.)).rounded_full().bg(theme.primary)))
                    .hover(|s| s.bg(theme.list_hover))
                    .child(div().pt_0p5().child(icon.small().text_color(color)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(h_flex().gap_2().child(div().flex_1().min_w_0().text_sm().font_weight(FontWeight::MEDIUM).truncate().child(title)).child(div().flex_none().text_xs().text_color(theme.muted_foreground).child(item.created.clone())))
                            .child(div().text_xs().text_color(theme.muted_foreground).truncate().child(sub)),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected = i;
                        window.focus(&this.focus, cx);
                        cx.notify();
                    })),
            );
        }
        v_flex()
            .id("inbox-list")
            .key_context("Inbox")
            .track_focus(&self.focus)
            .w(px(400.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.select(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.select(1, cx)))
            .on_action(cx.listener(|this, _: &Allow, window, cx| this.answer(PermissionDecision::Allow, window, cx)))
            .on_action(cx.listener(|this, _: &AllowForSession, window, cx| this.answer(PermissionDecision::AllowForSession, window, cx)))
            .on_action(cx.listener(|this, _: &Deny, window, cx| this.answer(PermissionDecision::Deny, window, cx)))
            .on_action(cx.listener(|this, _: &OpenSelected, window, cx| this.open_selected(window, cx)))
            .on_action(cx.listener(|this, _: &ResolveInSession, window, cx| this.resolve_selected(window, cx)))
            .child(list)
    }

    fn detail_header(&self, icon: Icon, color: Hsla, title: String, meta: AnyElement, cx: &App) -> Div {
        h_flex()
            .gap_3()
            .items_start()
            .child(div().pt_0p5().child(icon.text_color(color)))
            .child(v_flex().flex_1().min_w_0().gap_1().child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(title)).child(meta))
            .text_color(cx.theme().foreground)
    }

    fn session_link(&self, id: SessionId, title: String, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("inbox-session-link")
            .cursor_pointer()
            .text_color(cx.theme().link)
            .hover(|s| s.underline())
            .child(format!("{title} ({id})"))
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::Go(Route::Session(id.clone())))))
            .into_any_element()
    }

    fn render_permission(&self, item: &InboxItem, p: &PermissionRequest, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let link = self.session_link(p.session_id.clone(), p.session_title.clone(), cx);
        let meta = h_flex().gap_1p5().text_sm().text_color(muted).child("Requested by").child(link).child(format!("· {}", item.created)).into_any_element();
        v_flex()
            .gap_4()
            .child(self.detail_header(Icon::new(X::ShieldAlert), warn_text(cx), format!("Allow {}?", p.tool), meta, cx))
            .child(
                v_flex()
                    .gap_1p5()
                    .child(section_label("INPUT", cx))
                    .child(div().text_sm().font_family(cx.theme().mono_font_family.clone()).child(tool_summary(&p.tool, &p.input)))
                    .child(code_block(clip(&p.input), cx)),
            )
            .when_some(p.diff_preview.as_ref(), |d, diff| {
                d.child(
                    v_flex()
                        .gap_1p5()
                        .child(h_flex().gap_2().child(section_label("CHANGE PREVIEW", cx)).child(div().text_xs().text_color(muted).child("Nothing is written until you allow it.")))
                        .child(diff_block(diff, 2000, cx)),
                )
            })
            .child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .rounded(cx.theme().radius_lg)
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().secondary.opacity(0.4))
                    .child(Input::new(&self.message))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(key_hint("a", "allow", cx))
                            .child(key_hint("shift-a", "for session", cx))
                            .child(key_hint("d", "deny", cx))
                            .child(div().flex_1())
                            .child(Button::new("inbox-deny").small().outline().label("Deny").on_click(cx.listener(|this, _, window, cx| this.answer(PermissionDecision::Deny, window, cx))))
                            .child(
                                Button::new("inbox-allow-session")
                                    .small()
                                    .outline()
                                    .label("Allow for session")
                                    .tooltip(format!("Allow every {} call in this session without asking", p.tool))
                                    .on_click(cx.listener(|this, _, window, cx| this.answer(PermissionDecision::AllowForSession, window, cx))),
                            )
                            .child(
                                Button::new("inbox-allow")
                                    .small()
                                    .primary()
                                    .icon(IconName::Check)
                                    .label("Allow")
                                    .on_click(cx.listener(|this, _, window, cx| this.answer(PermissionDecision::Allow, window, cx))),
                            ),
                    ),
            )
    }

    fn render_question(&self, item: &InboxItem, q: &QuestionRequest, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let title = self.store.read(cx).session(&q.session_id.0).map(|s| s.title.clone()).unwrap_or_else(|| "Session".into());
        let link = self.session_link(q.session_id.0.clone(), title, cx);
        let by = if q.kind == QuestionKind::Plan { "Presented by" } else { "Asked by" };
        let meta = h_flex().gap_1p5().text_sm().text_color(muted).child(by).child(link).child(format!("· {}", item.created)).into_any_element();
        let heading = match q.kind {
            QuestionKind::Plan => "Approve the plan?".to_string(),
            QuestionKind::Ask if q.questions.len() > 1 => format!("{} questions from the agent", q.questions.len()),
            QuestionKind::Ask => "A question from the agent".to_string(),
        };
        v_flex()
            .gap_4()
            .child(self.detail_header(question_icon(), warn_text(cx), heading, meta, cx))
            .child(div().text_sm().text_color(muted).child("Nothing answers this for you: the agent waits until you answer or skip."))
            .child(match &self.question {
                Some((form, _)) => div().child(form.clone()),
                None => div(),
            })
    }

    fn render_leftover(&self, item: &InboxItem, l: &Leftover, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let meta = div().text_sm().text_color(muted).child(format!("Found when the core started · {}", item.created)).into_any_element();
        let fact = |label: &'static str, value: String, cx: &App| {
            h_flex()
                .gap_3()
                .items_start()
                .text_sm()
                .child(div().w(px(150.)).flex_none().text_color(cx.theme().muted_foreground).child(label))
                .child(div().flex_1().min_w_0().font_family(cx.theme().mono_font_family.clone()).child(value))
        };
        v_flex()
            .gap_4()
            .child(self.detail_header(Icon::new(X::FolderGit2), muted, "Workspace left over from a crash".into(), meta, cx))
            .child(div().text_sm().child(
                "A session workspace was still on disk when the core started, so the session that owned it ended without cleaning up. It may hold work you want.",
            ))
            .child(
                v_flex()
                    .gap_1p5()
                    .p_3()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .child(fact("Path", l.path.display().to_string(), cx))
                    .child(fact("Branch", l.branch.clone().unwrap_or_else(|| "none (detached)".into()), cx))
                    .child(fact("Uncommitted files", l.uncommitted_files.to_string(), cx))
                    .child(fact("Unmerged commits", l.unmerged_commits.to_string(), cx)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(item.actions.contains(&InboxAction::OpenAsReview), |d| {
                        d.child(
                            Button::new("leftover-review")
                                .small()
                                .primary()
                                .icon(X::GitPullRequest)
                                .label("Open as review")
                                .tooltip("Commit what is there and queue it for review")
                                .on_click(cx.listener(|this, _, _, cx| this.resolve(InboxAction::OpenAsReview, cx))),
                        )
                    })
                    .when(item.actions.contains(&InboxAction::Keep), |d| {
                        d.child(
                            Button::new("leftover-keep")
                                .small()
                                .outline()
                                .label("Keep on disk")
                                .tooltip("Leave the workspace where it is and stop reporting it")
                                .on_click(cx.listener(|this, _, _, cx| this.resolve(InboxAction::Keep, cx))),
                        )
                    })
                    .when(item.actions.contains(&InboxAction::Delete), |d| {
                        d.child(
                            Button::new("leftover-delete")
                                .small()
                                .danger()
                                .icon(X::Trash)
                                .label("Delete")
                                .on_click(cx.listener(|this, _, window, cx| this.confirm_delete(window, cx))),
                        )
                    })
                    .when(item.actions.contains(&InboxAction::Dismiss), |d| {
                        d.child(Button::new("leftover-dismiss").small().ghost().label("Dismiss").on_click(cx.listener(|this, _, _, cx| this.resolve(InboxAction::Dismiss, cx))))
                    }),
            )
    }

    fn render_failed(&self, item: &InboxItem, f: &FailedSession, cx: &mut Context<Self>) -> Div {
        let link = self.session_link(f.session_id.clone(), f.session_title.clone(), cx);
        let theme = cx.theme();
        let meta = h_flex().gap_1p5().text_sm().text_color(theme.muted_foreground).child(link).child(format!("· {}", item.created)).into_any_element();
        let session = f.session_id.clone();
        v_flex()
            .gap_4()
            .child(self.detail_header(Icon::new(X::OctagonX), theme.danger, "Session failed".into(), meta, cx))
            .child(
                div()
                    .p_3()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.danger.opacity(0.5))
                    .bg(theme.danger.opacity(0.08))
                    .text_sm()
                    .font_family(theme.mono_font_family.clone())
                    .whitespace_normal()
                    .child(f.error.clone()),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(item.actions.contains(&InboxAction::Resume), |d| {
                        d.child(
                            Button::new("failed-resume")
                                .small()
                                .primary()
                                .icon(X::RotateCcw)
                                .label("Resume")
                                .tooltip("Restart the agent on its saved conversation")
                                .on_click(cx.listener(|this, _, _, cx| this.resolve(InboxAction::Resume, cx))),
                        )
                    })
                    .child(
                        Button::new("failed-open")
                            .small()
                            .outline()
                            .icon(X::ScrollText)
                            .label("Open session")
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::Go(Route::Session(session.clone()))))),
                    )
                    .when(item.actions.contains(&InboxAction::Dismiss), |d| {
                        d.child(Button::new("failed-dismiss").small().ghost().label("Dismiss").on_click(cx.listener(|this, _, _, cx| this.resolve(InboxAction::Dismiss, cx))))
                    }),
            )
    }

    fn render_notice(&self, item: &InboxItem, n: &InboxNotice, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let color = if n.needs_update { warn_text(cx) } else { theme.blue };
        let mut meta = h_flex().gap_1p5().text_sm().text_color(muted);
        if let Some(sid) = &n.session_id {
            let title = self.store.read(cx).session(sid).map(|s| s.title.clone()).unwrap_or_else(|| "Session".into());
            meta = meta.child(self.session_link(sid.clone(), title, cx));
        }
        let meta = meta.child(format!("· {}", item.created)).into_any_element();
        let changeset = n.changeset_id.clone();
        let queued = changeset.as_ref().is_some_and(|c| self.store.read(cx).changeset(c).is_some());
        // (resolvable, resolving) of the notice's changeset.
        let (resolvable, resolving) = changeset
            .as_ref()
            .and_then(|c| self.store.read(cx).changeset(c))
            .map(|c| (store::needs_update(c) && c.session_id.is_some(), self.store.read(cx).is_resolving(c)))
            .unwrap_or_default();
        // A needs-update notice: "Resolve in session" is what `resume` does for it.
        let resolve_shown = n.needs_update && queued && resolvable;
        v_flex()
            .gap_4()
            .child(self.detail_header(Icon::new(X::Info), color, n.title.clone(), meta, cx))
            .when(!n.detail.is_empty(), |d| d.child(div().text_sm().whitespace_normal().child(n.detail.clone())))
            .child(
                h_flex()
                    .gap_2()
                    .when_some(changeset.clone().filter(|_| resolve_shown), |d, cs| {
                        d.child(
                            Button::new("notice-resolve")
                                .small()
                                .primary()
                                .icon(X::GitCompare)
                                .label(if resolving { "Resolving…" } else { "Resolve in session" })
                                .loading(resolving)
                                .tooltip_with_action("Send the conflicts to the session to resolve", &ResolveInSession, Some("Inbox"))
                                .on_click(cx.listener(move |this, _, window, cx| this.resolve_in_session(cs.clone(), window, cx))),
                        )
                    })
                    .when_some(changeset.filter(|_| queued), |d, cs| {
                        d.child(
                            Button::new("notice-review")
                                .small()
                                .outline()
                                .icon(X::GitPullRequest)
                                .label("Open review")
                                .on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::Go(Route::Review(cs.clone()))))),
                        )
                    })
                    .when(item.actions.contains(&InboxAction::Resume) && !resolve_shown, |d| {
                        d.child(Button::new("notice-resume").small().outline().icon(X::RotateCcw).label("Resume").on_click(cx.listener(|this, _, _, cx| this.resolve(InboxAction::Resume, cx))))
                    })
                    .when(item.actions.contains(&InboxAction::Dismiss), |d| {
                        d.child(Button::new("notice-dismiss").small().ghost().label("Dismiss").on_click(cx.listener(|this, _, _, cx| this.resolve(InboxAction::Dismiss, cx))))
                    }),
            )
    }

    // ---- plugin activation, hints, proposals ---------------------------------------------------

    /// Enter on a plugin, hint or proposal item: move focus into its detail (the chords act there).
    fn focus_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_proposal = matches!(self.current(cx).map(|i| i.kind), Some(InboxKind::Proposal(_)));
        match self.proposal.as_ref() {
            Some((view, _)) if is_proposal => {
                let h = view.focus_handle(cx);
                h.focus(window, cx);
            }
            _ => window.focus(&self.detail_focus, cx),
        }
        cx.notify();
    }

    fn back_to_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Keeps the detail entities in step with the selected item.
    fn sync_detail(&mut self, item: Option<&InboxItem>, window: &mut Window, cx: &mut Context<Self>) {
        match item.map(|i| &i.kind) {
            Some(InboxKind::Proposal(p)) => match &self.proposal {
                Some((view, _)) if view.read(cx).id() == p.id => {
                    if view.read(cx).proposal != **p {
                        let p = (**p).clone();
                        view.update(cx, |v, cx| v.set_proposal(p, cx));
                    }
                }
                _ => {
                    let view = cx.new(|cx| ProposalView::new(self.store.clone(), (**p).clone(), window, cx));
                    let subs = [
                        cx.subscribe(&view, |_, _, nav: &Nav, cx| cx.emit(nav.clone())),
                        cx.subscribe_in(&view, window, |this, _, ev: &ProposalEvent, window, cx| match ev {
                            ProposalEvent::Back | ProposalEvent::Decided => this.back_to_list(window, cx),
                        }),
                    ];
                    self.proposal = Some((view, subs));
                }
            },
            _ => self.proposal = None,
        }
        match item.map(|i| &i.kind) {
            Some(InboxKind::Question(q)) => {
                if !self.question.as_ref().is_some_and(|(f, _)| f.read(cx).id() == q.id.as_str()) {
                    let form = cx.new(|cx| QuestionForm::new(self.store.clone(), (**q).clone(), true, window, cx));
                    let sub = cx.subscribe_in(&form, window, |this, _, ev: &QuestionEvent, window, cx| match ev {
                        QuestionEvent::Done => this.back_to_list(window, cx),
                    });
                    self.question = Some((form, sub));
                }
            }
            _ => self.question = None,
        }
        match item.map(|i| &i.kind) {
            Some(InboxKind::PluginActivation(r)) => {
                let same = self.code.as_ref().is_some_and(|(n, f, _)| *n == r.name && *f == r.fingerprint);
                if !same {
                    let (from, files) = (PluginFiles::Project(r.name.clone()), r.files.clone());
                    let store = self.store.clone();
                    let key = format!("act-{}", r.name);
                    let viewer = cx.new(|cx| CodeViewer::new(store, key, from, files, cx));
                    self.code = Some((r.name.clone(), r.fingerprint.clone(), viewer));
                }
            }
            _ => self.code = None,
        }
    }

    fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(InboxItem { kind: InboxKind::PluginActivation(r), .. }) = self.current(cx) else { return };
        if self.busy {
            return;
        }
        self.busy = true;
        // Approves the fingerprint shown: a plugin that changed since is refused, not approved blind.
        let fut = self.store.read(cx).core().plugin_activate(r.name.clone(), Some(r.fingerprint.clone()));
        store::call_or(
            &self.store,
            cx,
            "Activating the plugin",
            fut,
            |this: &mut Self, _, cx| {
                this.busy = false;
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                this.busy = false;
                cx.notify();
            },
        );
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn reject_activation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.current(cx).map(|i| i.kind), Some(InboxKind::PluginActivation(_))) {
            self.resolve(InboxAction::Dismiss, cx);
            window.focus(&self.focus, cx);
        }
    }

    /// Accepts the MCP server request as shown: the core approves exactly the item's fingerprint
    /// (a definition that changed since fails with `McpChanged`; the store then refetches).
    fn approve_mcp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item @ InboxItem { kind: InboxKind::McpApproval(_), .. }) = self.current(cx) else { return };
        if self.busy {
            return;
        }
        self.busy = true;
        let fut = self.store.read(cx).core().resolve_inbox(item.id.clone(), InboxAction::Accept);
        let store = self.store.clone();
        store::call_or(
            &self.store,
            cx,
            "Approving the MCP server",
            fut,
            |this: &mut Self, _, cx| {
                this.busy = false;
                cx.notify();
            },
            move |this: &mut Self, _, cx| {
                this.busy = false;
                store.update(cx, |s, cx| s.refresh_mcp(cx));
                cx.notify();
            },
        );
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn reject_mcp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.current(cx).map(|i| i.kind), Some(InboxKind::McpApproval(_))) {
            self.resolve(InboxAction::Reject, cx);
            window.focus(&self.focus, cx);
        }
    }

    fn render_mcp_approval(&self, item: &InboxItem, r: &McpServerRequest, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let warn = warn_text(cx);
        let scope = match r.scope {
            McpScope::Global => "every project",
            McpScope::Project => "this project",
        };
        let meta = div().text_sm().text_color(muted).child(format!("asked by an agent for {scope} · {}", item.created)).into_any_element();
        let (what, facts) = match &r.transport {
            McpTransport::Stdio { command, args, env, cwd } => {
                let line = std::iter::once(command.clone()).chain(args.iter().cloned()).collect::<Vec<_>>().join(" ");
                let mut facts = vec![("Runs", line.clone()), ("Working dir", cwd.clone().unwrap_or_else(|| "(project root)".into()))];
                for (k, v) in env {
                    facts.push(("Env", format!("{k}={v}")));
                }
                (format!("Approving starts \"{line}\" as you, outside any sandbox, whenever an agent calls one of its tools, and offers its tools to every agent in {scope}."), facts)
            }
            McpTransport::Http { url, headers } => {
                let mut facts = vec![("URL", url.clone())];
                for (k, v) in headers {
                    facts.push(("Header", format!("{k}: {v}")));
                }
                (format!("Approving lets agents in {scope} call this server's tools over HTTP; every request carries the headers below."), facts)
            }
        };
        let mut fact_box = detail_box(cx).child(fact("Name", r.name.clone(), cx)).child(fact("Description", if r.description.is_empty() { "(none)".to_string() } else { r.description.clone() }, cx));
        for (label, value) in facts {
            fact_box = fact_box.child(fact(label, value, cx));
        }
        fact_box = fact_box.child(fact("Fingerprint", r.fingerprint.clone(), cx));
        let mut secrets = v_flex().gap_1();
        for s in &r.secrets {
            secrets = secrets.child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().text_sm().font_family(theme.mono_font_family.clone()).child(s.name.clone()))
                    .child(if s.set { pill("set", theme.success, cx) } else { pill("not set", warn, cx) }),
            );
        }
        let focused = self.detail_focus.is_focused(window);
        v_flex()
            .key_context("Activation")
            .track_focus(&self.detail_focus)
            .on_action(cx.listener(|this, _: &AcceptItem, w, cx| this.approve_mcp(w, cx)))
            .on_action(cx.listener(|this, _: &RejectItem, w, cx| this.reject_mcp(w, cx)))
            .on_action(cx.listener(|this, _: &Back, w, cx| this.back_to_list(w, cx)))
            .gap_4()
            .child(focus_bar(focused, cx))
            .child(self.detail_header(Icon::new(X::Plug), warn, format!("Connect MCP server {}?", r.name), meta, cx))
            .child(div().text_sm().whitespace_normal().child(what))
            .child(v_flex().gap_1p5().child(section_label("DEFINITION", cx)).child(fact_box))
            .when(!r.secrets.is_empty(), |d| {
                d.child(
                    detail_section("SECRETS", Some("values never reach the agent; set them in Connections".into()), cx).child(detail_box(cx).child(secrets)),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("mcp-approve")
                            .small()
                            .primary()
                            .icon(IconName::Check)
                            .label("Approve and connect")
                            .loading(self.busy)
                            .on_click(cx.listener(|this, _, w, cx| this.approve_mcp(w, cx))),
                    )
                    .child(
                        Button::new("mcp-reject")
                            .small()
                            .outline()
                            .label("Reject")
                            .tooltip("Remove the request. The agent can ask again.")
                            .on_click(cx.listener(|this, _, w, cx| this.reject_mcp(w, cx))),
                    )
                    .child(
                        Button::new("mcp-open")
                            .small()
                            .ghost()
                            .icon(Icon::new(X::Plug))
                            .label("Connections")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Connections)))),
                    )
                    .child(div().flex_1())
                    .child(key_hint("ctrl-enter", "approve", cx))
                    .child(key_hint("alt-r", "reject", cx)),
            )
    }

    fn run_audit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(InboxItem { kind: InboxKind::Hint(h), .. }) = self.current(cx) else { return };
        if self.busy {
            return;
        }
        self.busy = true;
        let spec = self.run.read(cx).spec(cx);
        let fut = self.store.read(cx).core().audit_start(AuditStart { hint_id: Some(h.id.clone()), ..AuditStart::general(spec) });
        store::call_or(
            &self.store,
            cx,
            "Starting the audit",
            fut,
            |this: &mut Self, id, cx| {
                this.busy = false;
                cx.emit(Nav::Go(Route::Session(id)));
            },
            |this: &mut Self, _, cx| {
                this.busy = false;
                cx.notify();
            },
        );
        window.focus(&self.focus, cx);
    }

    fn dismiss_hint(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(InboxItem { kind: InboxKind::Hint(_), .. }) = self.current(cx) else { return };
        // `inbox.resolve` with `dismiss` (the hint's own actions are start_audit / dismiss).
        self.resolve(InboxAction::Dismiss, cx);
        window.focus(&self.focus, cx);
    }

    fn render_activation(&self, item: &InboxItem, r: &PluginRequest, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let warn = warn_text(cx);
        let reapproval = !r.changes.is_empty();
        let meta = div()
            .text_sm()
            .text_color(muted)
            .child(format!("{} · {}", if reapproval { "changed since you approved it" } else { "new plugin in this project" }, item.created))
            .into_any_element();
        let mono = theme.mono_font_family.clone();
        let fact = |label: &'static str, value: String| {
            h_flex()
                .gap_3()
                .items_start()
                .text_sm()
                .child(div().w(px(120.)).flex_none().text_color(muted).child(label))
                .child(div().flex_1().min_w_0().font_family(mono.clone()).child(value))
        };
        let m = &r.manifest;
        let command = std::iter::once(m.server.command.clone()).chain(m.server.args.iter().cloned()).collect::<Vec<_>>().join(" ");
        let panels = if m.panels.is_empty() { "none".to_string() } else { m.panels.iter().map(|p| format!("{} ({})", p.title, p.uri)).collect::<Vec<_>>().join(", ") };
        let (caps, other) = pm::capability_diff(&m.capabilities, &r.changes);
        let mut cap_box = v_flex().gap_2();
        for kind in [CapKind::Network, CapKind::Paths, CapKind::Env] {
            let lines: Vec<_> = caps.iter().filter(|c| c.kind == kind).collect();
            let mut rows = v_flex().gap_0p5();
            if lines.is_empty() {
                rows = rows.child(div().text_sm().text_color(muted).child("none"));
            }
            for c in lines {
                let (tag, color, strike) = match c.mark {
                    Mark::New => (if reapproval { "new" } else { "requested" }, warn, false),
                    Mark::Kept => ("approved before", muted, false),
                    Mark::Dropped => ("no longer requested", muted, true),
                };
                rows = rows.child(
                    h_flex()
                        .gap_2()
                        .px_2()
                        .py_0p5()
                        .rounded(theme.radius)
                        .when(c.mark == Mark::New, |d| d.bg(warn.opacity(0.10)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_sm()
                                .font_family(theme.mono_font_family.clone())
                                .when(strike, |d| d.line_through().text_color(muted))
                                .child(c.value.clone()),
                        )
                        .child(pill(tag, color, cx)),
                );
            }
            cap_box = cap_box.child(v_flex().gap_1().child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(muted).child(kind.label())).child(rows));
        }
        let focused = self.detail_focus.is_focused(window);
        let code = self.code.as_ref().map(|(_, _, v)| v.clone());
        let files = r.files.len();
        v_flex()
            .key_context("Activation")
            .track_focus(&self.detail_focus)
            .on_action(cx.listener(|this, _: &AcceptItem, w, cx| this.activate(w, cx)))
            .on_action(cx.listener(|this, _: &RejectItem, w, cx| this.reject_activation(w, cx)))
            .on_action(cx.listener(|this, _: &Back, w, cx| this.back_to_list(w, cx)))
            .gap_4()
            .child(focus_bar(focused, cx))
            .child(self.detail_header(Icon::new(X::Puzzle), warn, format!("Activate plugin {}?", r.name), meta, cx))
            .child(div().text_sm().whitespace_normal().child(format!(
                "Activating starts \"{command}\" from the plugin folder as you, outside any sandbox, and puts its tools behind the gateway. Read the code below first. Its panels can only reach the network domains listed."
            )))
            .when(reapproval, |d| {
                let mut lines = v_flex().gap_0p5();
                for l in &r.changes {
                    lines = lines.child(div().text_sm().font_family(theme.mono_font_family.clone()).child(l.clone()));
                }
                d.child(
                    v_flex()
                        .gap_1p5()
                        .p_3()
                        .rounded(theme.radius_lg)
                        .border_1()
                        .border_color(warn.opacity(0.5))
                        .bg(warn.opacity(0.06))
                        .child(section_label("CHANGED SINCE YOUR LAST APPROVAL", cx))
                        .child(lines),
                )
            })
            .child(
                v_flex().gap_1p5().child(section_label("MANIFEST", cx)).child(
                    v_flex()
                        .gap_1p5()
                        .p_3()
                        .rounded(theme.radius_lg)
                        .border_1()
                        .border_color(theme.border)
                        .child(fact("Name", m.name.clone()))
                        .child(fact("Description", if m.description.is_empty() { "(none)".into() } else { m.description.clone() }))
                        .child(fact("Runs", command.clone()))
                        .child(fact("Working dir", m.server.cwd.clone().unwrap_or_else(|| "(plugin folder)".into())))
                        .child(fact("Panels", panels))
                        .child(fact("Folder", r.dir.clone())),
                ),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(h_flex().gap_2().child(section_label("CAPABILITIES", cx)).child(div().text_xs().text_color(muted).child(if reapproval {
                        "highlighted: not in the set you approved"
                    } else {
                        "everything it asks for beyond the project folder"
                    })))
                    .child(div().p_3().rounded(theme.radius_lg).border_1().border_color(theme.border).child(cap_box))
                    .when(!other.is_empty(), |d| d.child(div().text_xs().text_color(muted).child(format!("Other changes: {}", other.join("; "))))),
            )
            .when_some(code, |d, v| d.child(v_flex().gap_1p5().child(section_label(format!("CODE ({})", plural(files, "file", "files")), cx)).child(v)))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("act-activate")
                            .small()
                            .primary()
                            .icon(IconName::Check)
                            .label(if reapproval { "Approve changes and activate" } else { "Activate" })
                            .loading(self.busy)
                            .on_click(cx.listener(|this, _, w, cx| this.activate(w, cx))),
                    )
                    .child(
                        Button::new("act-reject")
                            .small()
                            .outline()
                            .label("Reject")
                            .tooltip("Keep it inactive. It asks again when the plugin changes.")
                            .on_click(cx.listener(|this, _, w, cx| this.reject_activation(w, cx))),
                    )
                    .child(div().flex_1())
                    .child(key_hint("enter", "focus here", cx))
                    .child(key_hint("ctrl-enter", "activate", cx))
                    .child(key_hint("alt-r", "reject", cx)),
            )
    }

    fn render_hint(&self, _item: &InboxItem, h: &audit::Hint, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let trigger = match &h.trigger {
            audit::HintTrigger::Correction { covered_by } if covered_by.is_empty() => "You corrected an agent on something no instruction covers.".to_string(),
            audit::HintTrigger::Correction { covered_by } => format!(
                "You corrected an agent's work on files that {} {} about, so {} may need updating. The summary below says which line matched.",
                covered_by.iter().map(|r| format!("{} {}", pm::instruction_kind(r.kind), r.name)).collect::<Vec<_>>().join(", "),
                if covered_by.len() == 1 { "is" } else { "are" },
                if covered_by.len() == 1 { "it" } else { "they" },
            ),
            audit::HintTrigger::DeadReference => "An instruction names a path, command or script that no longer exists.".to_string(),
            audit::HintTrigger::SessionCount { sessions } => format!("{sessions} sessions since the last audit."),
        };
        let new = if h.new_evidence > 0 { format!(" · {} new", plural(h.new_evidence as usize, "piece of evidence", "pieces of evidence")) } else { String::new() };
        let meta = div().text_sm().text_color(muted).child(format!("Raised {}{new}", crate::model::catalog::short_stamp(&h.raised_at))).into_any_element();
        let root = self.store.read(cx).project.as_ref().map(|p| p.root.clone());
        let evidence = evidence_list("hint", &h.evidence, root, cx);
        // the sessions (cards) the evidence comes from, by title
        let mut seen = std::collections::HashSet::new();
        let ids: Vec<SessionId> = h
            .evidence
            .iter()
            .filter_map(|e| match &e.source {
                audit::EvidenceSource::Event { session_id: Some(s), .. } | audit::EvidenceSource::Session { session_id: s } => Some(s.to_string()),
                _ => None,
            })
            .filter(|s| seen.insert(s.clone()))
            .collect();
        let sessions: Vec<(SessionId, String)> = {
            let store = self.store.read(cx);
            ids.into_iter().filter_map(|id| store.sessions.iter().find(|s| s.id == id).map(|s| (id, s.title.clone()))).collect()
        };
        let mut on = v_flex().gap_1();
        for (i, (id, title)) in sessions.into_iter().enumerate() {
            on = on.child(
                div()
                    .id(SharedString::from(format!("hint-session-{i}")))
                    .text_sm()
                    .truncate()
                    .cursor_pointer()
                    .text_color(theme.link)
                    .hover(|s| s.underline())
                    .child(title)
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::Go(Route::Session(id.clone()))))),
            );
        }
        let has_sessions = !seen.is_empty();
        let focused = self.detail_focus.is_focused(window);
        v_flex()

            .key_context("Hint")
            .track_focus(&self.detail_focus)
            .on_action(cx.listener(|this, _: &RunItem, w, cx| this.run_audit(w, cx)))
            .on_action(cx.listener(|this, _: &DismissItem, w, cx| this.dismiss_hint(w, cx)))
            .on_action(cx.listener(|this, _: &Back, w, cx| this.back_to_list(w, cx)))
            .gap_4()
            .child(focus_bar(focused, cx))
            .child(self.detail_header(Icon::new(X::Lightbulb), theme.blue, h.title.clone(), meta, cx))
            .child(v_flex().gap_1p5().child(section_label("TRIGGER", cx)).child(div().text_sm().child(trigger)))
            .when(!h.summary.is_empty(), |d| d.child(div().text_sm().whitespace_normal().child(h.summary.clone())))
            .when(has_sessions, |d| d.child(v_flex().gap_1p5().child(section_label("SESSIONS", cx)).child(on)))
            .child(v_flex().gap_1p5().child(section_label(format!("EVIDENCE ({})", h.evidence.len()), cx)).child(evidence))
            .child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.4))
                    .child(div().text_sm().whitespace_normal().child(
                        "An audit session reads the evidence and proposes changes to skills, guidelines, checks or the manual guide. Nothing changes until you accept a proposal.",
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(self.run.clone())
                            .child(Button::new("hint-run").small().primary().icon(X::CirclePlay).label("Run audit").loading(self.busy).on_click(cx.listener(|this, _, w, cx| this.run_audit(w, cx))))
                            .child(Button::new("hint-dismiss").small().ghost().label("Dismiss").on_click(cx.listener(|this, _, w, cx| this.dismiss_hint(w, cx))))
                            .child(div().flex_1())
                            .child(key_hint("ctrl-enter", "run", cx))
                            .child(key_hint("alt-d", "dismiss", cx)),
                    ),
            )
    }

    /// Continue past the token limit, or stop the session (the session view offers the same).
    fn gate(&mut self, action: InboxAction, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.current(cx).map(|i| i.kind), Some(InboxKind::TokenGate(_))) {
            self.resolve(action, cx);
            window.focus(&self.focus, cx);
        }
    }

    fn render_token_gate(&self, item: &InboxItem, g: &TokenGateItem, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let link = self.session_link(g.session_id.clone(), g.session_title.clone(), cx);
        let meta = h_flex().gap_1p5().text_sm().text_color(theme.muted_foreground).child(link).child(format!("· {}", item.created)).into_any_element();
        let focused = self.detail_focus.is_focused(window);
        let (used, limit) = g.status.as_ref().map(|s| (s.used_tokens, s.limit_tokens)).unwrap_or((0, 0));
        v_flex()
            .key_context("TokenGate")
            .track_focus(&self.detail_focus)
            .on_action(cx.listener(|this, _: &AcceptItem, w, cx| this.gate(InboxAction::Continue, w, cx)))
            .on_action(cx.listener(|this, _: &RejectItem, w, cx| this.gate(InboxAction::Stop, w, cx)))
            .on_action(cx.listener(|this, _: &Back, w, cx| this.back_to_list(w, cx)))
            .gap_4()
            .child(focus_bar(focused, cx))
            .child(self.detail_header(Icon::new(X::Gauge), warn_text(cx), format!("{} paused at its token limit", g.session_title), meta, cx))
            .child(token_meter(used, limit, cx))
            .child(div().text_sm().whitespace_normal().child(
                "The session has used the tokens its settings allow and waits. Continue lets it go on (it pauses again at the next multiple of the limit); Stop ends it, and whatever it proposed so far stays in the inbox.",
            ))
            .child(
                h_flex()
                    .gap_2()
                    .when(item.actions.contains(&InboxAction::Continue), |d| {
                        d.child(Button::new("gate-continue").small().primary().icon(X::CirclePlay).label("Continue").on_click(cx.listener(|this, _, w, cx| this.gate(InboxAction::Continue, w, cx))))
                    })
                    .when(item.actions.contains(&InboxAction::Stop), |d| {
                        d.child(Button::new("gate-stop").small().outline().label("Stop").on_click(cx.listener(|this, _, w, cx| this.gate(InboxAction::Stop, w, cx))))
                    })
                    .child(div().flex_1())
                    .child(key_hint("ctrl-enter", "continue", cx))
                    .child(key_hint("alt-r", "stop", cx)),
            )
    }

    fn render_init_outcome(&self, item: &InboxItem, title: &str, detail: &str, session_id: Option<SessionId>, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let mut meta = h_flex().gap_1p5().text_sm().text_color(muted);
        if let Some(sid) = session_id {
            let t = self.store.read(cx).session(&sid).map(|s| s.title.clone()).unwrap_or_else(|| "Import session".into());
            meta = meta.child(self.session_link(sid, t, cx));
        }
        let meta = meta.child(format!("· {}", item.created)).into_any_element();
        v_flex()
            .gap_4()
            .child(self.detail_header(Icon::new(X::Import), cx.theme().primary, title.to_string(), meta, cx))
            .when(!detail.is_empty(), |d| d.child(div().text_sm().whitespace_normal().child(detail.to_string())))
            .child(div().text_sm().text_color(muted).child("Nothing is created until you confirm on the results screen."))
            .child(
                h_flex()
                    .gap_2()
                    .child(Button::new("init-open").small().primary().icon(X::Import).label("Review import results").on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Import)))))
                    .when(item.actions.contains(&InboxAction::Dismiss), |d| {
                        d.child(Button::new("init-dismiss").small().ghost().label("Dismiss").on_click(cx.listener(|this, _, _, cx| this.resolve(InboxAction::Dismiss, cx))))
                    })
                    .child(div().flex_1())
                    .child(key_hint("enter", "open", cx)),
            )
    }

    fn render_proposal(&self, _item: &InboxItem, p: &audit::Proposal, _window: &Window, cx: &mut Context<Self>) -> Div {
        match &self.proposal {
            Some((view, _)) => div().child(view.clone()),
            None => div().text_sm().text_color(cx.theme().muted_foreground).child(format!("Loading {}...", p.title)),
        }
    }
}

impl Render for InboxView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let items = self.items(cx);
        self.selected = self.selected.min(items.len().saturating_sub(1));
        self.sync_detail(items.get(self.selected), window, cx);
        let perms = items.iter().filter(|i| matches!(i.kind, InboxKind::Permission(_) | InboxKind::Question(_))).count();
        let subtitle = match (items.len(), perms) {
            (0, _) => "nothing waiting".to_string(),
            (n, 0) => plural(n, "item", "items"),
            (n, p) => format!("{} · {} blocked on you", plural(n, "item", "items"), plural(p, "agent", "agents")),
        };
        let header = page_header("Inbox", Some(subtitle.into()), cx).child(key_hint("up down", "select", cx)).child(key_hint("enter", "act", cx));

        let body = if items.is_empty() {
            empty_state(IconName::Inbox, "Inbox zero", "Permission requests, questions from agents, plugins waiting for activation, audit hints, proposals, failed sessions, notices and crash leftovers show up here.", cx).into_any_element()
        } else {
            let list = self.render_list(&items, window, cx);
            let item = items[self.selected].clone();
            let detail = match &item.kind {
                InboxKind::Permission(p) => self.render_permission(&item, p, cx),
                InboxKind::Question(q) => self.render_question(&item, q, cx),
                InboxKind::Leftover(l) => self.render_leftover(&item, l, cx),
                InboxKind::FailedSession(f) => self.render_failed(&item, f, cx),
                InboxKind::Notice(n) => self.render_notice(&item, n, cx),
                InboxKind::PluginActivation(r) => self.render_activation(&item, r, window, cx),
                InboxKind::McpApproval(r) => self.render_mcp_approval(&item, r, window, cx),
                InboxKind::Hint(h) => self.render_hint(&item, h, window, cx),
                InboxKind::Proposal(p) => self.render_proposal(&item, p, window, cx),
                InboxKind::TokenGate(g) => self.render_token_gate(&item, g, window, cx),
                InboxKind::InitOutcome { title, detail, session_id } => self.render_init_outcome(&item, title, detail, session_id.clone(), cx),
            };
            h_flex()
                .size_full()
                .child(list)
                .child(
                    div()
                        .id("inbox-detail")
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_y_scroll()
                        // A click on empty detail space blurs everything; give focus back to the
                        // list so the keys keep working. Clicks that focused something (the
                        // message input, a dialog) are left alone.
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
        v_flex().id("inbox").size_full().child(header).child(div().flex_1().min_h_0().child(body))
    }
}

fn token_gate_line(s: Option<&audit::TokenGateStatus>) -> String {
    match s {
        Some(s) => format!("{} · Continue or Stop", token_label(s.used_tokens, s.limit_tokens)),
        None => "waiting at its token limit · Continue or Stop".into(),
    }
}

fn proposal_subtitle(p: &audit::Proposal) -> String {
    pm::subtitle(p.action, &p.target, &p.cost)
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` brings GPUI's own `test` attribute into scope; use the standard one.
    use std::prelude::v1::test;

    fn item(id: &str, kind: InboxKind) -> InboxItem {
        InboxItem { id: id.into(), created: String::new(), kind, actions: vec![] }
    }

    #[test]
    fn permissions_come_first_and_order_is_stable() {
        let leftover = InboxKind::Leftover(Leftover { path: "x".into(), branch: None, uncommitted_files: 0, unmerged_commits: 0 });
        let failed = InboxKind::FailedSession(FailedSession { session_id: "s".into(), session_title: String::new(), error: String::new() });
        let perm = |t: &str| InboxKind::Permission(PermissionRequest { session_id: "s".into(), session_title: String::new(), tool: t.into(), input: String::new(), diff_preview: None });
        let notice = InboxKind::Notice(InboxNotice { title: String::new(), detail: String::new(), session_id: None, changeset_id: None, needs_update: true });
        let question = InboxKind::Question(Box::new(QuestionRequest {
            id: driver_proto::ids::QuestionRequestId::new("q-1"),
            project_id: driver_proto::ids::ProjectId::new("p"),
            session_id: driver_proto::ids::SessionId::new("s"),
            card_id: None,
            kind: QuestionKind::Ask,
            tool_name: "AskUserQuestion".into(),
            tool_use_id: None,
            input: serde_json::Value::Null,
            questions: vec![],
            plan: None,
            plan_file: None,
            state: QuestionState::Pending,
            answers: vec![],
            message: None,
            created: String::new(),
            resolved: None,
        }));
        let v = ordered(&[item("1", leftover), item("2", perm("Bash")), item("5", notice), item("6", question), item("3", failed), item("4", perm("Edit"))]);
        let ids: Vec<_> = v.iter().map(|i| i.id.as_str()).collect();
        // Questions block an agent like permissions do: right after them, before failures.
        assert_eq!(ids, ["2", "4", "6", "3", "5", "1"]);
        assert_eq!(group_label(&v[2]), "QUESTIONS FROM AGENTS");
    }
}
