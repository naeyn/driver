//! Quick chat: a light Claude Code conversation in the project's checkout, shown in a drawer that
//! docks at the bottom or on the right (Ctrl+J). No card, worktree, branch or review: it is for
//! small jobs on the checkout itself (git, builds, devops). One chat is active per project; "New
//! chat" archives it, and the history reopens an archived one.
//!
//! Permission prompts and questions show inline, as in a session. Keys: Enter sends, Shift+Enter
//! adds a line, Esc closes the drawer (interrupts while the agent works), Ctrl+C interrupts when
//! nothing is selected, Alt+A / Alt+S / Alt+D answer a permission prompt.

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Copy as CopyText, Escape, Input, InputEvent, InputState, Textarea, TextareaState},
    menu::{DropdownMenu as _, PopupMenuItem},
    message_scroller::{MessageScroller, MessageScrollerState},
    spinner::Spinner,
    text::TextView,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::attachments::{self, Tray};
use super::common::*;
use super::question::{QuestionEvent, QuestionForm, question_icon};
use super::run_options::RunOptions;
use super::session::clip;
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::model::toolmd;
use crate::model::transcript::{NodeKind, Part, RowUpdate, Transcript, clip_summary, tool_summary_line, usage_line};
use crate::panels::DockSide;
use crate::store::{self, Store, StoreEvent};

/// What the drawer asks of the workspace.
#[derive(Clone, Debug, PartialEq)]
pub enum QuickEvent {
    Close,
    /// The user moved the drawer (the workspace lays it out).
    Dock(DockSide),
}

pub struct QuickChatView {
    store: Entity<Store>,
    /// The chat whose transcript is shown (the project's active chat).
    shown: Option<SessionId>,
    transcript: Transcript,
    scroller: Entity<MessageScrollerState>,
    /// Transcript cursor, as in the session view.
    last_seq: i64,
    loading: bool,
    history: Vec<(i64, TranscriptEvent)>,
    buffer: Vec<(i64, Vec<TranscriptEvent>)>,
    catching_up: bool,
    prompt: Entity<TextareaState>,
    /// Images pasted or dropped into the prompt, sent with the next message.
    attachments: Tray,
    perm_message: Entity<InputState>,
    question: Option<(Entity<QuestionForm>, Subscription)>,
    options: Entity<RunOptions>,
    /// The first message of a new chat is on its way (no chat to show yet).
    sending: bool,
    pub side: DockSide,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for QuickChatView {}
impl EventEmitter<QuickEvent> for QuickChatView {}

impl Focusable for QuickChatView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.question {
            Some((form, _)) => form.focus_handle(cx),
            None => self.prompt.focus_handle(cx),
        }
    }
}

impl QuickChatView {
    pub fn new(store: Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Ask about the checkout: git, builds, deploys… Enter sends, Shift+Enter adds a line.")
                .soft_wrap(true)
                .auto_grow(1, 8)
                .submit_on_enter(true)
        });
        let perm_message = cx.new(|cx| InputState::new(window, cx).placeholder("Optional message to the agent"));
        let options = {
            let store = store.clone();
            cx.new(|cx| RunOptions::new(store, window, cx))
        };
        let subs = vec![
            cx.subscribe(&store, Self::on_store_event),
            cx.observe(&store, |this, _, cx| {
                this.follow_active(cx);
                cx.notify()
            }),
            cx.subscribe_in(&prompt, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = ev {
                    this.send(window, cx);
                }
            }),
        ];
        let mut this = Self {
            store,
            shown: None,
            transcript: Transcript::default(),
            scroller,
            last_seq: 0,
            loading: false,
            history: Vec::new(),
            buffer: Vec::new(),
            catching_up: false,
            prompt,
            attachments: Tray::default(),
            perm_message,
            question: None,
            options,
            sending: false,
            side: DockSide::Bottom,
            focus: cx.focus_handle(),
            _subs: subs,
        };
        this.follow_active(cx);
        this
    }

    fn active<'a>(&self, cx: &'a App) -> Option<&'a Session> {
        self.store.read(cx).quick.active.as_ref()
    }

    /// Shows the project's active chat: a new or reopened chat starts a fresh transcript.
    fn follow_active(&mut self, cx: &mut Context<Self>) {
        let id = self.active(cx).map(|s| s.id.clone());
        if id == self.shown {
            return;
        }
        if id.is_some() {
            self.sending = false;
        }
        self.shown = id.clone();
        self.transcript = Transcript::default();
        self.last_seq = 0;
        self.history.clear();
        self.buffer.clear();
        self.catching_up = false;
        self.loading = id.is_some();
        self.scroller.update(cx, |s, cx| s.reset(0, cx));
        if id.is_some() {
            self.fetch(None, cx);
        }
    }

    fn fetch(&mut self, after: Option<i64>, cx: &mut Context<Self>) {
        let Some(id) = self.shown.clone() else { return };
        let fut = self.store.read(cx).core().transcript(id.clone(), after);
        let (ok_id, err_id) = (id.clone(), id);
        store::call_or(
            &self.store,
            cx,
            "Loading the quick chat",
            fut,
            move |this: &mut Self, page, cx| {
                if this.shown.as_ref() == Some(&ok_id) {
                    this.got_page(page, cx);
                }
            },
            move |this: &mut Self, _, cx| {
                if this.shown.as_ref() != Some(&err_id) {
                    return;
                }
                if this.loading {
                    this.finish_initial(cx);
                }
                this.catching_up = false;
                this.flush_buffer(cx);
                cx.notify();
            },
        );
    }

    fn got_page(&mut self, page: TranscriptPage, cx: &mut Context<Self>) {
        if self.loading {
            self.history.extend(page.events);
            self.last_seq = self.last_seq.max(page.last_seq);
            if page.more {
                self.fetch(Some(self.last_seq), cx);
                return;
            }
            self.finish_initial(cx);
        } else {
            let events: Vec<_> = page.events.into_iter().filter(|(seq, _)| *seq > self.last_seq).collect();
            self.last_seq = self.last_seq.max(page.last_seq);
            if !events.is_empty() {
                let up = self.transcript.apply_seqs(events);
                self.apply_rows(up, cx);
            }
            if page.more {
                self.fetch(Some(self.last_seq), cx);
                return;
            }
            self.catching_up = false;
        }
        self.flush_buffer(cx);
        cx.notify();
    }

    fn finish_initial(&mut self, cx: &mut Context<Self>) {
        self.transcript = Transcript::with_seqs(std::mem::take(&mut self.history));
        self.loading = false;
        let n = self.transcript.rows().len();
        self.scroller.update(cx, |s, cx| {
            s.reset(n, cx);
            s.scroll_to_end(cx);
        });
    }

    fn flush_buffer(&mut self, cx: &mut Context<Self>) {
        for (seq, events) in std::mem::take(&mut self.buffer) {
            self.live(seq, events, cx);
        }
    }

    fn on_store_event(&mut self, _: Entity<Store>, ev: &StoreEvent, cx: &mut Context<Self>) {
        match ev {
            StoreEvent::Transcript { session_id, seq, events, .. } => {
                // The first events of a new chat may come before the store shows it as active.
                if self.shown.as_ref() != Some(session_id) {
                    self.follow_active(cx);
                }
                if self.shown.as_ref() != Some(session_id) {
                    return;
                }
                if self.loading || self.catching_up {
                    self.buffer.push((*seq, events.clone()));
                } else {
                    self.live(*seq, events.clone(), cx);
                }
            }
            StoreEvent::Resynced if self.shown.is_some() && !self.loading && !self.catching_up => {
                self.catching_up = true;
                self.fetch(Some(self.last_seq), cx);
            }
            StoreEvent::ProjectOpened => {
                self.shown = None;
                self.follow_active(cx);
            }
            _ => {}
        }
    }

    fn live(&mut self, seq: i64, events: Vec<TranscriptEvent>, cx: &mut Context<Self>) {
        if seq <= self.last_seq {
            return;
        }
        self.last_seq = seq;
        let up = self.transcript.apply_seq(seq, events);
        self.apply_rows(up, cx);
    }

    fn apply_rows(&mut self, up: RowUpdate, cx: &mut Context<Self>) {
        self.scroller.update(cx, |s, cx| {
            if let Some((range, count)) = up.splice {
                s.splice(range, count, cx);
            }
            for ix in up.remeasure {
                s.remeasure_items(ix..ix + 1, cx);
            }
        });
        cx.notify();
    }

    fn toggle(&mut self, node: usize, cx: &mut Context<Self>) {
        let up = self.transcript.toggle(node);
        self.apply_rows(up, cx);
    }

    // ---- commands ------------------------------------------------------------------------------

    /// Focuses the message field (or the question the agent waits on). Called when the drawer opens.
    pub fn focus_input(&self, window: &mut Window, cx: &mut App) {
        let h = self.focus_handle(cx);
        window.focus(&h, cx);
    }

    /// Whether the keyboard is somewhere in the drawer.
    pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus.contains_focused(window, cx) || self.prompt.focus_handle(cx).is_focused(window) || self.question.as_ref().is_some_and(|(f, _)| f.read(cx).contains_focus(window, cx))
    }

    /// Adds pasted or dropped images to the next message; says what was refused.
    fn attach(&mut self, images: Vec<Attachment>, refused: Vec<String>, cx: &mut Context<Self>) {
        let note = self.attachments.add(images);
        let errors: Vec<String> = refused.into_iter().chain(note).collect();
        if !errors.is_empty() {
            self.store.update(cx, |s, cx| s.error(errors.join("\n"), cx));
        }
        cx.notify();
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.prompt.read(cx).value().trim().to_string();
        if (text.is_empty() && self.attachments.is_empty()) || self.sending {
            return;
        }
        let active = self.active(cx).cloned();
        match active.as_ref().map(|s| s.state) {
            Some(SessionState::WaitingPermission) => {
                self.store.update(cx, |s, cx| s.error("Answer the permission request first.".into(), cx));
                return;
            }
            Some(SessionState::WaitingAnswer) => {
                self.store.update(cx, |s, cx| s.error("The agent waits for your answer: answer its question above, or skip it.".into(), cx));
                return;
            }
            _ => {}
        }
        // A bound chat already has the pickers' choice (they apply it at once); a new chat takes
        // it with its first message.
        let (model, effort, advisor) = match active {
            Some(_) => (None, None, None),
            None => {
                let o = self.options.read(cx);
                // Explicit: "" starts the chat without an advisor.
                (o.model_choice(cx), o.effort_choice(cx), Some(o.advisor_choice(cx).unwrap_or_default()))
            }
        };
        self.sending = active.is_none();
        let images = self.attachments.take();
        let fut = self.store.read(cx).core().quick_send_with(text.clone(), images.clone(), model, effort, advisor);
        self.prompt.update(cx, |p, cx| p.set_value("", window, cx));
        cx.spawn_in(window, async move |this, cx| {
            let res = fut.await;
            this.update_in(cx, |this, window, cx| {
                this.sending = false;
                if let Err(e) = res {
                    if this.prompt.read(cx).value().is_empty() {
                        this.prompt.update(cx, |p, cx| p.set_value(text, window, cx));
                    }
                    if this.attachments.is_empty() {
                        this.attachments.add(images);
                    }
                    this.store.update(cx, |s, cx| s.error(format!("Sending failed: {e:#}"), cx));
                }
                this.follow_active(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn interrupt(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = self.active(cx).filter(|s| s.state.is_active()) {
            let fut = self.store.read(cx).core().interrupt(s.id.clone());
            store::fire(&self.store, cx, "Interrupting", fut);
        }
    }

    /// Esc: interrupts a working agent, otherwise closes the drawer.
    fn escape(&mut self, cx: &mut Context<Self>) {
        if self.active(cx).is_some_and(|s| s.state.is_active()) {
            self.interrupt(cx);
        } else {
            cx.emit(QuickEvent::Close);
        }
    }

    fn new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active(cx).is_none() {
            self.prompt.focus_handle(cx).focus(window, cx);
            return;
        }
        let fut = self.store.read(cx).core().quick_new();
        store::fire(&self.store, cx, "Starting a new quick chat", fut);
        self.prompt.focus_handle(cx).focus(window, cx);
    }

    fn open_chat(&mut self, id: SessionId, cx: &mut Context<Self>) {
        let fut = self.store.read(cx).core().quick_open(id);
        store::fire(&self.store, cx, "Reopening the quick chat", fut);
    }

    fn answer(&mut self, decision: PermissionDecision, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.shown.clone() else { return };
        let Some(item) = self.store.read(cx).permission_for_session(&id).map(|(i, _)| i.id.clone()) else { return };
        let msg = self.perm_message.read(cx).value().trim().to_string();
        self.perm_message.update(cx, |m, cx| m.set_value("", window, cx));
        let fut = self.store.read(cx).core().answer_permission(item, decision, (!msg.is_empty()).then_some(msg));
        store::fire(&self.store, cx, "Answering the permission request", fut);
        self.prompt.focus_handle(cx).focus(window, cx);
    }

    fn set_side(&mut self, side: DockSide, cx: &mut Context<Self>) {
        self.side = side;
        cx.emit(QuickEvent::Dock(side));
        cx.notify();
    }

    /// Keeps the question form in step with the question the agent waits on; a new one takes the
    /// keyboard when the drawer has it and the message field is empty.
    fn sync_question(&mut self, q: Option<QuestionRequest>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(q) = q else {
            if let Some((form, _)) = self.question.take() {
                if form.read(cx).contains_focus(window, cx) {
                    self.prompt.focus_handle(cx).focus(window, cx);
                }
            }
            return;
        };
        if self.question.as_ref().is_some_and(|(f, _)| f.read(cx).id() == q.id.as_str()) {
            return;
        }
        let in_prompt = self.prompt.focus_handle(cx).is_focused(window);
        let here = in_prompt || self.focus.contains_focused(window, cx);
        let typing = in_prompt && !self.prompt.read(cx).value().trim().is_empty();
        let form = cx.new(|cx| QuestionForm::new(self.store.clone(), q, false, window, cx));
        let sub = cx.subscribe_in(&form, window, |this, _, ev: &QuestionEvent, window, cx| match ev {
            QuestionEvent::Done => {
                this.prompt.focus_handle(cx).focus(window, cx);
                cx.notify();
            }
        });
        if here && !typing {
            let h = form.focus_handle(cx);
            window.focus(&h, cx);
        }
        self.question = Some((form, sub));
    }

    // ---- rendering -----------------------------------------------------------------------------

    fn render_row(&mut self, ix: usize, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.transcript.rows().get(ix).copied() else { return div().into_any_element() };
        let node = self.transcript.node(row.node).clone();
        let open = self.transcript.is_open(row.node);
        let running = self.transcript.is_running(row.node);
        let root = self.store.read(cx).project.as_ref().map(|p| p.root.clone()).unwrap_or_default();
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let mono = theme.mono_font_family.clone();

        let content: AnyElement = match (&node.kind, row.part) {
            (NodeKind::User { text }, _) => h_flex()
                .items_start()
                .gap_2()
                .px_2()
                .py_1()
                .rounded(theme.radius)
                .bg(theme.secondary)
                .child(div().flex_none().pt(px(2.)).child(Icon::new(IconName::ChevronRight).xsmall().text_color(muted)))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .when(!text.is_empty(), |d| d.child(div().text_sm().child(TextView::markdown(("q-user", row.node), text.clone()).selectable(true))))
                        .when(!node.images.is_empty(), |d| d.child(attachments::thumbs(row.node, &node.images, cx))),
                )
                .into_any_element(),
            (NodeKind::Assistant { text }, _) => div()
                .text_sm()
                .when(row.depth > 0, |d| d.text_color(muted))
                .child(TextView::markdown(("q-md", row.node), text.clone()).selectable(true))
                .into_any_element(),
            (NodeKind::Thinking { text }, _) => {
                let first = text.lines().next().unwrap_or("").to_string();
                v_flex()
                    .child(
                        h_flex()
                            .id(("q-thinking", row.node))
                            .h(px(22.))
                            .gap_1p5()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(muted)
                            .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).xsmall())
                            .child(Icon::new(X::Brain).xsmall())
                            .when(!open, |d| d.child(div().flex_1().min_w_0().truncate().italic().child(first)))
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle(row.node, cx))),
                    )
                    .when(open, |d| d.child(div().pl(px(20.)).text_xs().italic().text_color(muted).child(text.clone())))
                    .into_any_element()
            }
            (NodeKind::Tool { name, input, result, is_error, .. }, Part::Main) => {
                let summary = clip_summary(&relative_to_workspace(&tool_summary_line(name, input), &root));
                let status: AnyElement = if running {
                    Spinner::new().xsmall().color(theme.blue).into_any_element()
                } else {
                    let label = exit_label(name, *is_error, result.as_deref());
                    let color = if *is_error { theme.danger } else { theme.green };
                    div().flex_none().text_color(color).child(label).into_any_element()
                };
                let line = h_flex()
                    .id(("q-tool", row.node))
                    .h(px(24.))
                    .px_1p5()
                    .gap_1p5()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.list_hover))
                    .text_xs()
                    .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).xsmall().text_color(muted))
                    .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).child(name.clone()))
                    .child(div().flex_1().min_w_0().truncate().font_family(mono).text_color(muted).child(summary))
                    .child(status)
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle(row.node, cx)));
                let details = (open && node.children.is_empty()).then(|| {
                    let md = match result {
                        Some(r) => toolmd::result_markdown(name, input, r),
                        None => toolmd::input_markdown(name, input, &|p: &str| p.to_string()),
                    };
                    div().pl(px(20.)).pt_1().child(tool_md(("q-tool-md", row.node), md, *is_error, cx))
                });
                v_flex()
                    .child(line)
                    .children(details)
                    .when(node.children.is_empty() && !node.images.is_empty(), |d| d.child(div().pl(px(20.)).pt_1().child(attachments::thumbs(row.node, &node.images, cx))))
                    .into_any_element()
            }
            (NodeKind::Tool { result, is_error, name, input, .. }, Part::ToolResult) => v_flex()
                .pl(px(20.))
                .gap_1()
                .child(tool_md(("q-tool-out", row.node), toolmd::result_markdown(name, input, result.as_deref().unwrap_or("")), *is_error, cx))
                .when(!node.images.is_empty(), |d| d.child(attachments::thumbs(row.node, &node.images, cx)))
                .into_any_element(),
            // Quick chats show everything: no folded groups.
            (NodeKind::Tool { .. }, Part::Group { .. }) => div().into_any_element(),
            (NodeKind::TurnEnd { usage }, _) => h_flex()
                .gap_1p5()
                .text_xs()
                .text_color(muted)
                .child(div().flex_1().h(px(1.)).bg(theme.border))
                .child(usage_line(usage))
                .into_any_element(),
            (NodeKind::System { text }, _) => h_flex()
                .gap_1p5()
                .text_xs()
                .text_color(muted)
                .items_start()
                .child(div().flex_none().pt(px(2.)).child(Icon::new(IconName::Info).xsmall()))
                .child(div().min_w_0().line_clamp(3).child(text.clone()))
                .into_any_element(),
        };
        let gap = match &node.kind {
            NodeKind::Tool { .. } | NodeKind::Thinking { .. } => px(2.),
            _ => px(8.),
        };
        let indent = px(row.depth as f32 * 14.);
        div()
            .w_full()
            .pl(indent)
            .pb(gap)
            .when(ix == 0, |d| d.pt_2())
            .child(content)
            .into_any_element()
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let store = self.store.read(cx);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let (name, root, branch) = match &store.project {
            Some(p) => (p.name.clone(), shorten_path(&p.root), p.base_branch.clone()),
            None => (String::new(), String::new(), String::new()),
        };
        let active = store.quick.active.clone();
        let archived: Vec<(SessionId, String, String)> =
            store.quick.archived.iter().map(|s| (s.id.clone(), s.title.clone(), s.created_at.chars().take(16).collect::<String>().replace('T', " "))).collect();
        let cost = active.as_ref().map(|s| s.usage.cost_usd).unwrap_or(0.);
        let side = self.side;
        let weak = cx.weak_entity();
        let history = Button::new("quick-history")
            .xsmall()
            .ghost()
            .icon(X::Clock)
            .label(format!("History ({})", archived.len()))
            .disabled(archived.is_empty())
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu.min_w(px(320.)).label("Archived quick chats");
                for (id, title, when) in &archived {
                    let w = weak.clone();
                    let id = id.clone();
                    menu = menu.item(PopupMenuItem::new(format!("{title}   {when}")).icon(IconName::Inbox).on_click(move |_, _, cx| {
                        w.update(cx, |this, cx| this.open_chat(id.clone(), cx)).ok();
                    }));
                }
                menu
            });
        h_flex()
            .flex_none()
            .h(px(36.))
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.5))
            .child(Icon::new(X::MessageSquare).small().text_color(muted))
            .child(div().flex_none().text_sm().font_weight(FontWeight::SEMIBOLD).child("Quick chat"))
            .child(div().flex_none().text_xs().text_color(muted).child(name))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .text_xs()
                    .text_color(muted)
                    .child(div().min_w_0().truncate().font_family(theme.mono_font_family.clone()).child(root))
                    .child(Icon::new(X::GitBranch).xsmall())
                    .child(div().flex_none().child(branch)),
            )
            .child(self.options.clone())
            .when(cost > 0., |d| d.child(h_flex().flex_none().gap_1().text_xs().text_color(muted).child(Icon::new(X::Coins).xsmall()).child(format!("${cost:.4}"))))
            .child(
                Button::new("quick-new")
                    .xsmall()
                    .ghost()
                    .icon(X::SquarePen)
                    .label("New chat")
                    .tooltip("Archive this chat and start an empty one")
                    .disabled(active.is_none())
                    .on_click(cx.listener(|this, _, window, cx| this.new_chat(window, cx))),
            )
            .child(history)
            .child(
                Button::new("quick-dock")
                    .xsmall()
                    .ghost()
                    .icon(if side == DockSide::Bottom { X::PanelRight } else { X::PanelBottom })
                    .tooltip(if side == DockSide::Bottom { "Dock on the right" } else { "Dock at the bottom" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_side(if side == DockSide::Bottom { DockSide::Right } else { DockSide::Bottom }, cx)
                    })),
            )
            .child(
                Button::new("quick-close")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Close (Esc, Ctrl+J)")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(QuickEvent::Close))),
            )
    }

    fn render_permission(&self, p: &PermissionRequest, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let root = self.store.read(cx).project.as_ref().map(|p| p.root.clone()).unwrap_or_default();
        let theme = cx.theme();
        let preview = match &p.diff_preview {
            Some(d) => diff_block(d, 200, cx).into_any_element(),
            None => code_block(clip(&p.input), cx).into_any_element(),
        };
        v_flex()
            .flex_none()
            .mx_3()
            .mt_2()
            .p_2()
            .gap_1p5()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.warning.opacity(0.6))
            .bg(theme.warning.opacity(0.07))
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(Icon::new(X::ShieldAlert).small().text_color(warn_text(cx)))
                    .child(div().flex_none().text_sm().font_weight(FontWeight::SEMIBOLD).child(format!("Allow {}?", p.tool)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.muted_foreground)
                            .child(clip_summary(&relative_to_workspace(&tool_summary_line(&p.tool, &p.input), &root))),
                    ),
            )
            .child(div().id("quick-perm-preview").max_h(px(160.)).overflow_y_scroll().child(preview))
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.perm_message).small()))
                    .child(
                        Button::new("quick-perm-deny")
                            .small()
                            .outline()
                            .label("Deny")
                            .tooltip("Alt+D")
                            .on_click(cx.listener(|this, _, window, cx| this.answer(PermissionDecision::Deny, window, cx))),
                    )
                    .child(
                        Button::new("quick-perm-session")
                            .small()
                            .outline()
                            .label("Allow for chat")
                            .tooltip(format!("Allow every {} call in this chat without asking (Alt+S)", p.tool))
                            .on_click(cx.listener(|this, _, window, cx| this.answer(PermissionDecision::AllowForSession, window, cx))),
                    )
                    .child(
                        Button::new("quick-perm-allow")
                            .small()
                            .primary()
                            .icon(IconName::Check)
                            .label("Allow")
                            .tooltip("Alt+A")
                            .on_click(cx.listener(|this, _, window, cx| this.answer(PermissionDecision::Allow, window, cx))),
                    ),
            )
    }

    fn render_question(&self, form: &Entity<QuestionForm>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let title = match form.read(cx).request.kind {
            QuestionKind::Plan => "The agent presents a plan for your approval",
            QuestionKind::Ask => "The agent asks you",
        };
        v_flex()
            .flex_none()
            .mx_3()
            .mt_2()
            .p_2()
            .gap_1p5()
            .max_h(px(320.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.warning.opacity(0.6))
            .bg(theme.warning.opacity(0.07))
            .child(
                h_flex()
                    .gap_2()
                    .child(question_icon().small().text_color(warn_text(cx)))
                    .child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).child(title)),
            )
            .child(form.clone())
    }

    fn render_composer(&self, active: Option<&Session>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let state = active.map(|s| s.state);
        let (icon, status): (AnyElement, String) = if self.sending {
            (Spinner::new().xsmall().color(theme.blue).into_any_element(), "Starting the chat".into())
        } else {
            match state {
                None => (dot(muted).into_any_element(), "Runs in the checkout. Tool calls ask first, as in a Pair session.".into()),
                Some(SessionState::Starting | SessionState::Running) => (Spinner::new().xsmall().color(theme.blue).into_any_element(), "Working. Esc or Ctrl+C interrupts.".into()),
                Some(SessionState::WaitingPermission) => (Icon::new(X::ShieldAlert).xsmall().text_color(warn_text(cx)).into_any_element(), "Waiting for your permission".into()),
                Some(SessionState::WaitingAnswer) => (question_icon().xsmall().text_color(warn_text(cx)).into_any_element(), "Waiting for your answer".into()),
                Some(SessionState::Interrupted) => (dot(theme.warning).into_any_element(), "Interrupted. Send a message to go on.".into()),
                Some(SessionState::Failed) => (
                    dot(theme.danger).into_any_element(),
                    match active.and_then(|s| s.error.clone()) {
                        Some(e) => format!("Failed ({e}). Send a message to retry."),
                        None => "Failed. Send a message to retry.".into(),
                    },
                ),
                Some(_) => (dot(muted).into_any_element(), "Your turn.".into()),
            }
        };
        let working = self.sending || state.is_some_and(|s| s.is_active());
        let weak = cx.weak_entity();
        let tray = self.attachments.render(
            move |i, _, cx| {
                weak.update(cx, |this, cx| {
                    this.attachments.remove(i);
                    cx.notify();
                })
                .ok();
            },
            cx,
        );
        v_flex()
            .flex_none()
            .mx_3()
            .mb_2()
            .mt_1()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            // Image files dropped anywhere on the composer are attached.
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                let (images, refused) = attachments::from_paths(paths.paths());
                this.attach(images, refused, cx);
            }))
            .when_some(tray, |d, t| d.child(t))
            .child(tab_leaves(div().px_1().pt_1()).child(Textarea::new(&self.prompt).appearance(false).on_paste({
                // An image (or an image file) on the clipboard is attached; text is pasted as
                // always.
                let weak = cx.weak_entity();
                move |item, _, cx| {
                    let (images, refused) = attachments::from_clipboard(item);
                    if images.is_empty() && refused.is_empty() {
                        return false;
                    }
                    weak.update(cx, |this, cx| this.attach(images, refused, cx)).ok();
                    true
                }
            })))
            .child(
                h_flex()
                    .px_2()
                    .pb_1p5()
                    .gap_2()
                    .text_xs()
                    .text_color(muted)
                    .child(icon)
                    .child(div().flex_1().min_w_0().truncate().child(status))
                    .when(working && !self.sending, |d| {
                        d.child(
                            Button::new("quick-interrupt")
                                .xsmall()
                                .ghost()
                                .icon(X::CircleStop)
                                .label("Interrupt")
                                .on_click(cx.listener(|this, _, _, cx| this.interrupt(cx))),
                        )
                    })
                    .child(
                        Button::new("quick-send")
                            .xsmall()
                            .primary()
                            .icon(X::Send)
                            .label("Send")
                            .disabled(self.sending || matches!(state, Some(SessionState::WaitingPermission | SessionState::WaitingAnswer)))
                            .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                    ),
            )
    }
}

impl Render for QuickChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let active = store.quick.active.clone();
        let perm = active.as_ref().and_then(|s| store.permission_for_session(&s.id)).map(|(_, p)| p.clone());
        let asked = active.as_ref().and_then(|s| store.question_for_session(&s.id)).map(|(_, q)| q.clone());
        self.sync_question(asked, window, cx);
        self.options.update(cx, |o, cx| o.bind(active.as_ref(), window, cx));
        let question = self.question.as_ref().map(|(f, _)| f.clone());
        let theme = cx.theme();

        let body: AnyElement = if self.loading {
            h_flex().size_full().justify_center().items_center().gap_2().text_sm().text_color(theme.muted_foreground).child(Spinner::new().small()).child("Loading the chat").into_any_element()
        } else if active.is_none() && !self.sending {
            v_flex()
                .size_full()
                .justify_center()
                .items_center()
                .gap_1()
                .px_4()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Icon::new(X::MessageSquare).text_color(theme.muted_foreground))
                .child("A quick conversation in the checkout: no card, worktree or review.")
                .child(div().text_xs().child("Try \"what changed since main?\" or \"run the tests and summarize failures\"."))
                .into_any_element()
        } else {
            MessageScroller::new("quick-transcript", self.scroller.clone(), cx.processor(|this, ix: usize, window, cx| this.render_row(ix, window, cx)))
                .with_row_style(StyleRefinement::default().px(px(12.)).pb(px(0.)))
                .with_bottom_fade(theme.background)
                .into_any_element()
        };

        v_flex()
            .id("quick-chat")
            .key_context("QuickChat")
            .track_focus(&self.focus)
            .size_full()
            .bg(theme.background)
            .border_color(theme.border)
            .when(self.side == DockSide::Bottom, |d| d.border_t_1())
            .when(self.side == DockSide::Right, |d| d.border_l_1())
            .on_action(cx.listener(|this, _: &CloseQuickChat, _, cx| this.escape(cx)))
            // Esc in the message field comes up as the field's own action once it has nothing to undo.
            .on_action(cx.listener(|this, _: &Escape, _, cx| this.escape(cx)))
            .on_action(cx.listener(|this, _: &Interrupt, _, cx| {
                if this.active(cx).is_some_and(|s| s.state.is_active()) {
                    this.interrupt(cx);
                } else {
                    // Ctrl+C outside the field with nothing running: leave it to copying.
                    cx.propagate();
                }
            }))
            // Ctrl+C with nothing selected in the field: interrupt a working agent.
            .on_action(cx.listener(|this, _: &CopyText, _, cx| {
                if this.active(cx).is_some_and(|s| s.state.is_active()) {
                    this.interrupt(cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &Allow, window, cx| this.answer(PermissionDecision::Allow, window, cx)))
            .on_action(cx.listener(|this, _: &AllowForSession, window, cx| this.answer(PermissionDecision::AllowForSession, window, cx)))
            .on_action(cx.listener(|this, _: &Deny, window, cx| this.answer(PermissionDecision::Deny, window, cx)))
            .on_action(cx.listener(|this, _: &NewQuickChat, window, cx| this.new_chat(window, cx)))
            .child(self.render_header(cx))
            .children(perm.map(|p| self.render_permission(&p, cx)))
            .children(question.map(|f| self.render_question(&f, cx)))
            .child(div().flex_1().min_h_0().child(body))
            .child(self.render_composer(active.as_ref(), cx))
    }
}

/// The status of a finished tool call on its one-line row: Bash shows the exit code ("exit 0",
/// "exit 2"), other tools "ok" or "error".
pub fn exit_label(tool: &str, is_error: bool, result: Option<&str>) -> String {
    if tool != "Bash" {
        return if is_error { "error".into() } else { "ok".into() };
    }
    if !is_error {
        return "exit 0".into();
    }
    // Claude Code reports a failed command as "Exit code N" at the start of the result.
    let code = result.and_then(|r| {
        let lower = r.to_ascii_lowercase();
        let at = lower.find("exit code")?;
        let digits: String = r[at + "exit code".len()..].trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
        (!digits.is_empty()).then_some(digits)
    });
    match code {
        Some(c) => format!("exit {c}"),
        None => "failed".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::exit_label;

    #[test]
    fn exit_label_reads_the_code() {
        assert_eq!(exit_label("Bash", false, Some("hi")), "exit 0");
        assert_eq!(exit_label("Bash", true, Some("Exit code 2\nboom")), "exit 2");
        assert_eq!(exit_label("Bash", true, Some("Error: exit code 127")), "exit 127");
        assert_eq!(exit_label("Bash", true, Some("permission denied")), "failed");
        assert_eq!(exit_label("Read", true, None), "error");
        assert_eq!(exit_label("Read", false, None), "ok");
    }
}
