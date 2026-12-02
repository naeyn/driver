//! Session view: streaming transcript (virtualized), prompt, state, permission banner, take over /
//! hand back with the handoff brief.

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    message_scroller::{MessageScroller, MessageScrollerState},
    menu::{DropdownMenu as _, PopupMenuItem},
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
use super::skill_picker::{self, SkillChoice, SkillPicker};
use super::trails::{TrailsEvent, TrailsView};
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::model::toolmd;
use crate::model::trail::TrailLog;
use crate::model::transcript::{NodeKind, Part, RowUpdate, Transcript, Visibility, clip_summary, tool_summary, tool_summary_line, usage_line};
use crate::ui_state::UiPrefs;
use crate::store::{self, Store, StoreEvent};
use crate::Opts;

/// Longest tool input / result shown inline; the rest is elided.
const MAX_BLOCK_LINES: usize = 40;
const MAX_BLOCK_CHARS: usize = 6_000;

pub struct SessionView {
    store: Entity<Store>,
    pub session_id: SessionId,
    transcript: Transcript,
    scroller: Entity<MessageScrollerState>,
    prompt: Entity<TextareaState>,
    /// Images pasted or dropped into the prompt, sent with the next message.
    attachments: Tray,
    /// The `/` skill picker over the message field.
    skills: SkillPicker,
    handback_note: Entity<InputState>,
    perm_message: Entity<InputState>,
    /// The form for the question the agent waits on (kept while the same question is open).
    question: Option<(Entity<QuestionForm>, Subscription)>,
    /// Model and effort for the next turn (header).
    options: Entity<RunOptions>,
    /// Transcript cursor: everything up to this project seq is applied, so live events at or
    /// below it are duplicates of fetched history.
    last_seq: i64,
    /// The history is being fetched page by page.
    loading: bool,
    /// Pages fetched so far during the initial load, with their project seqs.
    history: Vec<(i64, TranscriptEvent)>,
    /// An evidence link asked for this seq before the history was loaded: revealed once it is.
    reveal_pending: Option<i64>,
    /// The row an evidence link revealed, highlighted until the next reveal.
    highlight: Option<usize>,
    /// Fetching what was missed while disconnected (after a resync).
    catching_up: bool,
    /// Live events that arrived while history was being fetched.
    buffer: Vec<(i64, EventMeta, Vec<TranscriptEvent>)>,
    /// The same events folded for the Trails view, fed whichever view is shown.
    trail: Entity<TrailLog>,
    /// Trails instead of the transcript; created the first time it is shown.
    trails: Option<Entity<TrailsView>>,
    show_trails: bool,
    /// Message to send with "Resume" on a failed or interrupted session.
    resume_note: Entity<InputState>,
    /// A stop or resume the core has not answered yet. Until then (and while the core reports
    /// `stopping`) the buttons wait and the status line says so.
    pending: Option<&'static str>,
    brief: Option<HandoffBrief>,
    /// Take over was accepted but the agent is still stopping: the terminal opens (and the
    /// user may edit) once the core clears `stopping`, so the hand-back diff sees every edit.
    terminal_after_stop: Option<(std::path::PathBuf, String)>,
    focus: FocusHandle,
    /// `--scroll-test` with `--view session:<this id>`: load and scroll timings.
    probe: Option<TranscriptProbe>,
    _subs: Vec<Subscription>,
}

/// Timings for a long transcript: how long the history took to fetch and build, then frame
/// intervals while scrolling it top to bottom, first row by row (wheel-like) and then in jumps
/// (scrollbar drag).
struct TranscriptProbe {
    created: std::time::Instant,
    load_ms: Option<f32>,
    build_ms: f32,
    loaded: Option<std::time::Instant>,
    started: bool,
    ix: usize,
    last: Option<std::time::Instant>,
    fine: Vec<f32>,
    jumps: Vec<f32>,
}

const PROBE_FINE_FRAMES: usize = 300;

impl EventEmitter<Nav> for SessionView {}

impl Focusable for SessionView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        let taken = self.store.read(cx).session(&self.session_id).map(|s| s.state == SessionState::TakenOver).unwrap_or(false);
        if taken {
            self.focus.clone()
        } else if let Some((form, _)) = &self.question {
            // The agent waits on an answer: the keys pick options there.
            form.focus_handle(cx)
        } else {
            self.prompt.focus_handle(cx)
        }
    }
}

impl SessionView {
    pub fn new(store: Entity<Store>, session_id: SessionId, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Message the agent. Enter sends, Shift+Enter adds a line.")
                .soft_wrap(true)
                .auto_grow(1, 10)
                .submit_on_enter(true)
        });
        let handback_note = cx.new(|cx| InputState::new(window, cx).placeholder("What did you change? Sent to the agent with the hand back."));
        let perm_message = cx.new(|cx| InputState::new(window, cx).placeholder("Optional message to the agent"));
        let resume_note = cx.new(|cx| InputState::new(window, cx).placeholder("Optional message for the resumed agent"));
        let options = {
            let store = store.clone();
            cx.new(|cx| RunOptions::new(store, window, cx))
        };
        let subs = vec![
            cx.subscribe(&store, Self::on_store_event),
            cx.observe(&store, |this, _, cx| {
                this.open_pending_terminal(cx);
                cx.notify()
            }),
            cx.subscribe_in(&prompt, window, |this, _, ev: &InputEvent, window, cx| match ev {
                // Enter picks a skill while the picker is open (the key binding does the same;
                // this covers an Enter that reaches the field anyway).
                InputEvent::PressEnter { shift: false, .. } if this.picker_open(cx) => this.picker_accept(window, cx),
                InputEvent::PressEnter { shift: false, .. } => this.send(window, cx),
                InputEvent::Change => {
                    this.skills.selected = 0;
                    this.refresh_known_skills(cx);
                    cx.notify();
                }
                _ => {}
            }),
            cx.subscribe_in(&handback_note, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.hand_back(window, cx);
                }
            }),
        ];
        let mut this = Self {
            store: store.clone(),
            session_id,
            transcript: Transcript::default(),
            scroller,
            prompt,
            attachments: Tray::default(),
            skills: SkillPicker::default(),
            handback_note,
            perm_message,
            question: None,
            options,
            last_seq: 0,
            loading: true,
            history: Vec::new(),
            reveal_pending: None,
            highlight: None,
            catching_up: false,
            buffer: Vec::new(),
            trail: cx.new(|_| TrailLog::default()),
            trails: None,
            show_trails: false,
            resume_note,
            pending: None,
            brief: None,
            terminal_after_stop: None,
            focus: cx.focus_handle(),
            probe: None,
            _subs: subs,
        };
        let opts = cx.global::<Opts>();
        if opts.scroll_test && opts.view.as_deref().and_then(|v| v.strip_prefix("session:")) == Some(this.session_id.as_str()) {
            this.probe = Some(TranscriptProbe {
                created: std::time::Instant::now(),
                load_ms: None,
                build_ms: 0.,
                loaded: None,
                started: false,
                ix: 0,
                last: None,
                fine: Vec::new(),
                jumps: Vec::new(),
            });
        }
        this.fetch(None, cx);
        this
    }

    /// Fetches one page of history after `after`; `got_page` asks for the next one.
    fn fetch(&mut self, after: Option<i64>, cx: &mut Context<Self>) {
        let fut = self.store.read(cx).core().transcript(self.session_id.clone(), after);
        store::call_or(
            &self.store,
            cx,
            "Loading the transcript",
            fut,
            |this: &mut Self, page, cx| this.got_page(page, cx),
            |this: &mut Self, _, cx| {
                // Show what we have; live events still apply.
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
        for (_, e) in &page.events {
            if let TranscriptEvent::Skills { names } = e {
                self.skills.set_session(names);
            }
        }
        self.trail.update(cx, |t, cx| {
            if t.apply_page(&page.events, &page.meta) {
                cx.notify();
            }
        });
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
        let t0 = std::time::Instant::now();
        self.transcript = Transcript::with_seqs(std::mem::take(&mut self.history));
        let visibility = cx.try_global::<UiPrefs>().map(|p| p.state.transcript_visibility).unwrap_or_default();
        self.transcript.set_visibility(visibility);
        if let Some(p) = self.probe.as_mut() {
            p.build_ms = t0.elapsed().as_secs_f32() * 1000.;
        }
        self.loading = false;
        let n = self.transcript.rows().len();
        self.scroller.update(cx, |s, cx| {
            s.reset(n, cx);
            s.scroll_to_end(cx);
        });
        if let Some(seq) = self.reveal_pending.take() {
            self.reveal_seq(seq, cx);
        }
    }

    /// Opens the transcript at the event with project seq `seq` (an evidence link): expands
    /// the calls around it, scrolls to it and highlights it. Waits for the history if needed.
    pub fn reveal_seq(&mut self, seq: i64, cx: &mut Context<Self>) {
        if self.loading {
            self.reveal_pending = Some(seq);
            return;
        }
        let Some(node) = self.transcript.node_at_seq(seq) else {
            self.store.update(cx, |s, cx| s.notice(NoticeLevel::Info, format!("Event {seq} is not in this session's transcript."), cx));
            return;
        };
        let (up, row) = self.transcript.reveal(node);
        self.apply_rows(up, cx);
        if let Some(row) = row {
            self.highlight = Some(row);
            self.scroller.update(cx, |s, cx| {
                s.scroll_to_item(row, cx);
            });
        }
        cx.notify();
    }

    fn picker_matches(&self, cx: &App) -> Vec<SkillChoice> {
        self.skills.matches(&self.prompt.read(cx).value())
    }

    fn picker_open(&self, cx: &App) -> bool {
        !self.picker_matches(cx).is_empty()
    }

    /// Fetches the project's skills (names and descriptions) once the field starts with `/`,
    /// again after instructions changed.
    fn refresh_known_skills(&mut self, cx: &mut Context<Self>) {
        if SkillPicker::query(&self.prompt.read(cx).value()).is_none() {
            return;
        }
        let rev = self.store.read(cx).instructions_rev;
        if self.skills.known_rev == Some(rev) {
            return;
        }
        self.skills.known_rev = Some(rev); // one fetch per revision, even if it fails
        let fut = self.store.read(cx).core().skill_list();
        cx.spawn(async move |this, cx| {
            let Ok(list) = fut.await else { return };
            let known = list
                .into_iter()
                .filter(|s| s.scope == audit::SkillScope::Project)
                .map(|s| SkillChoice { name: s.name, description: s.description })
                .collect();
            this.update(cx, |this, cx| {
                this.skills.set_known(known, rev);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn picker_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.picker_matches(cx).len();
        self.skills.step(delta, len);
        cx.notify();
    }

    fn picker_accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let matches = self.picker_matches(cx);
        if let Some(c) = self.skills.current(&matches) {
            self.insert_skill(&c.name, window, cx);
        }
    }

    fn insert_skill(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = format!("/{name} ");
        let end = text.len();
        self.prompt.update(cx, |p, cx| {
            p.set_value(text, window, cx);
            p.set_selected_range(end..end, cx);
        });
        self.prompt.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn picker_close(&mut self, cx: &mut Context<Self>) {
        let text = self.prompt.read(cx).value().to_string();
        self.skills.dismiss(&text);
        cx.notify();
    }

    /// `ui/message` from a plugin panel: the text becomes a draft in the message field. It is
    /// never sent from here; the user edits and sends it.
    pub fn insert_draft(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.prompt.read(cx).value().to_string();
        let next = if current.trim().is_empty() { text.to_string() } else { format!("{}

{text}", current.trim_end()) };
        self.prompt.update(cx, |p, cx| p.set_value(next, window, cx));
        self.prompt.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn flush_buffer(&mut self, cx: &mut Context<Self>) {
        for (seq, meta, events) in std::mem::take(&mut self.buffer) {
            self.live(seq, meta, events, cx);
        }
    }

    fn on_store_event(&mut self, _: Entity<Store>, ev: &StoreEvent, cx: &mut Context<Self>) {
        match ev {
            StoreEvent::Transcript { session_id, seq, meta, events } => {
                if *session_id != self.session_id {
                    return;
                }
                if self.loading || self.catching_up {
                    self.buffer.push((*seq, *meta, events.clone()));
                } else {
                    self.live(*seq, *meta, events.clone(), cx);
                }
            }
            // Reconnected: fetch what was streamed while we were away.
            StoreEvent::Resynced if !self.loading && !self.catching_up => {
                self.catching_up = true;
                self.fetch(Some(self.last_seq), cx);
            }
            _ => {}
        }
    }

    fn live(&mut self, seq: i64, meta: EventMeta, events: Vec<TranscriptEvent>, cx: &mut Context<Self>) {
        if seq <= self.last_seq {
            return; // already part of the fetched history
        }
        self.trail.update(cx, |t, cx| {
            if t.apply(seq, meta, &events) {
                cx.notify();
            }
        });
        self.last_seq = seq;
        for e in &events {
            if let TranscriptEvent::Skills { names } = e {
                self.skills.set_session(names);
            }
        }
        let up = self.transcript.apply_seq(seq, events);
        self.apply_rows(up, cx);
    }

    pub fn set_trails(&mut self, on: bool, cx: &mut Context<Self>) {
        self.show_trails = on;
        if on && self.trails.is_none() {
            let (store, id, log) = (self.store.clone(), self.session_id.clone(), self.trail.clone());
            let view = cx.new(|cx| TrailsView::new(store, id, log, cx));
            self._subs.push(cx.subscribe(&view, |this, _, ev: &TrailsEvent, cx| match ev {
                TrailsEvent::Reveal(seq) => {
                    this.set_trails(false, cx);
                    this.reveal_seq(*seq, cx);
                }
            }));
            self.trails = Some(view);
        }
        cx.notify();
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

    fn session<'a>(&self, cx: &'a App) -> Option<&'a Session> {
        self.store.read(cx).session(&self.session_id)
    }

    /// The core is still ending the agent process (after Stop or Take over), or a stop/resume
    /// request is in flight.
    fn busy(&self, cx: &App) -> bool {
        self.pending.is_some() || self.session(cx).is_some_and(|s| s.stopping)
    }

    /// Opens the terminal a take over asked for once the agent has stopped.
    fn open_pending_terminal(&mut self, cx: &mut Context<Self>) {
        if self.terminal_after_stop.is_none() {
            return;
        }
        match self.session(cx).map(|s| (s.state, s.stopping)) {
            Some((SessionState::TakenOver, false)) => {
                if let Some((cwd, title)) = self.terminal_after_stop.take() {
                    cx.emit(Nav::Terminal { cwd, title });
                }
            }
            Some((SessionState::TakenOver, true)) => {}
            // Handed back or ended meanwhile.
            _ => self.terminal_after_stop = None,
        }
    }

    // ---- commands ------------------------------------------------------------------------------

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
        if text.is_empty() && self.attachments.is_empty() {
            return;
        }
        // `/btw <question>` never reaches the agent: a read-only fork answers it beside the
        // session, whatever the session is doing.
        if let Some(question) = btw_question(&text) {
            if question.is_empty() {
                self.store.update(cx, |s, cx| s.error("Type the question after /btw.".into(), cx));
                return;
            }
            let (sid, question) = (self.session_id.clone(), question.to_string());
            self.store.update(cx, |s, cx| s.ask_btw(sid, question, cx));
            self.prompt.update(cx, |p, cx| p.set_value("", window, cx));
            return;
        }
        match self.session(cx).map(|s| s.state) {
            Some(SessionState::TakenOver) => {
                self.store.update(cx, |s, cx| s.error("You have taken over this session. Hand it back to message the agent.".into(), cx));
                return;
            }
            Some(SessionState::WaitingPermission) => {
                self.store.update(cx, |s, cx| s.error("Answer the permission request first.".into(), cx));
                return;
            }
            Some(SessionState::WaitingAnswer) => {
                self.store.update(cx, |s, cx| s.error("The agent waits for your answer: answer its question above, or skip it.".into(), cx));
                return;
            }
            Some(SessionState::Finished) => {
                self.store.update(cx, |s, cx| s.error("This session has finished. Start a new session from its card.".into(), cx));
                return;
            }
            _ => {}
        }
        if self.busy(cx) {
            self.store.update(cx, |s, cx| s.error("The agent is still stopping. Send again in a moment.".into(), cx));
            return;
        }
        let images = self.attachments.take();
        let fut = self.store.read(cx).core().send_message_with(self.session_id.clone(), text.clone(), images.clone());
        self.prompt.update(cx, |p, cx| p.set_value("", window, cx));
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            if let Err(e) = fut.await {
                this.update_in(cx, |this, window, cx| {
                    // Give the text and images back so nothing is lost.
                    if this.prompt.read(cx).value().is_empty() {
                        this.prompt.update(cx, |p, cx| p.set_value(text, window, cx));
                    }
                    if this.attachments.is_empty() {
                        this.attachments.add(images);
                    }
                    this.store.update(cx, |s, cx| s.error(format!("Sending failed: {e:#}"), cx));
                })
                .ok();
            }
        })
        .detach();
    }

    /// Opens a page the agent wrote in the default browser: a plain file, with no access to
    /// Driver (unlike a panel).
    fn open_preview(&mut self, page: &std::path::Path, cx: &mut Context<Self>) {
        if page.is_file() {
            cx.open_with_system(page);
        } else {
            let msg = format!("{} does not exist (any more).", page.display());
            self.store.update(cx, |s, cx| s.error(msg, cx));
        }
    }

    fn interrupt(&mut self, cx: &mut Context<Self>) {
        if self.session(cx).is_some_and(|s| s.state.is_active()) {
            let fut = self.store.read(cx).core().interrupt(self.session_id.clone());
            store::fire(&self.store, cx, "Interrupting", fut);
        }
    }

    /// Ends the session for good: the backend process is killed. An implementer with work stays
    /// idle with its changeset queued; without work it finishes and its worktree is removed.
    fn confirm_stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.session(cx).cloned() else { return };
        let weak = cx.entity().downgrade();
        // Implementer sessions work in their own worktree (they have a branch); the other presets
        // work in the user's checkout, which a stop never touches.
        let what = if s.is_orchestrator() {
            "The orchestrator stops, and so do the step sessions it started. Work a step already finished stays queued for review."
        } else if s.is_manager() {
            "The project manager stops. The sessions it started keep running. Nothing in your checkout is changed."
        } else if s.changeset_id.is_some() {
            "The agent process is stopped. Its changeset stays in the review queue."
        } else if s.branch.is_some() {
            "The agent process is stopped. Without a changeset the session finishes and its worktree is removed."
        } else {
            "The agent process is stopped and the session finishes. Nothing in your checkout is changed."
        };
        // A card still in progress: the user says where it goes if the session finishes without
        // work for review (back to Ready, Done when settled without changes, Backlog when parked).
        let card = match (&s.changeset_id, &s.card_id) {
            (None, Some(id)) => self.store.read(cx).card(id).filter(|c| c.column == Column::InProgress).map(|c| c.title.clone()),
            _ => None,
        };
        let choice = std::rc::Rc::new(std::cell::Cell::new(Column::Ready));
        window.open_alert_dialog(cx, move |alert, _, cx| {
            let weak = weak.clone();
            let picked = choice.clone();
            let ask = card.is_some();
            let alert = alert
                .title(format!("Stop \"{}\"?", s.title))
                .description(what)
                .ok_text("Stop session")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    let to = ask.then(|| picked.get());
                    weak.update(cx, |this, cx| this.stop(to, cx)).ok();
                    true
                });
            match &card {
                Some(title) => alert.child(card_destination_picker(
                    "stop-card-to",
                    format!("If nothing is left for review, \"{title}\" goes to"),
                    choice.clone(),
                    cx,
                )),
                None => alert,
            }
        });
    }

    fn stop(&mut self, card_to: Option<Column>, cx: &mut Context<Self>) {
        if self.busy(cx) {
            return;
        }
        let fut = self.store.read(cx).core().stop_session(self.session_id.clone(), card_to);
        self.track("Stopping the agent…", "Stopping the session", fut, cx);
    }

    /// Answers the token pause of an audit or import session: Continue lets it run on to the
    /// next limit; Stop ends it and keeps what it found so far (no confirm: nothing is lost).
    fn gate_answer(&mut self, proceed: bool, cx: &mut Context<Self>) {
        let paused = self.session(cx).and_then(|s| s.token_gate).is_some_and(|g| g.pause);
        if !paused || self.busy(cx) {
            return;
        }
        let core = self.store.read(cx).core();
        if proceed {
            let fut = core.audit_continue(self.session_id.clone());
            self.track("Continuing…", "Continuing the session", fut, cx);
        } else {
            let fut = core.stop_session(self.session_id.clone(), None);
            self.track("Stopping…", "Stopping the session", fut, cx);
        }
    }

    /// What happens at the reset of the usage limit that stopped the session.
    fn limit_action(&mut self, action: LimitAction, cx: &mut Context<Self>) {
        if self.busy(cx) || self.session(cx).is_none_or(|s| s.usage_limit.is_none()) {
            return;
        }
        let fut = self.store.read(cx).core().set_limit_action(self.session_id.clone(), action);
        let doing = match action {
            LimitAction::Resume => "Arming the resume…",
            LimitAction::Snooze => "Snoozing…",
            LimitAction::Off => "Cancelling…",
        };
        self.track(doing, "Changing what happens at the reset", fut, cx);
    }

    /// The last turn was stopped by the usage limit: when it resets, and Resume at reset /
    /// Snooze until reset (or cancel the one that is armed).
    fn render_usage_limit(&self, s: &Session, stop: &UsageLimitStop, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let busy = self.pending.is_some() || s.stopping;
        let armed = stop.action;
        let mut buttons = h_flex().gap_2().justify_end();
        if armed != LimitAction::Off {
            buttons = buttons.child(
                Button::new("limit-off")
                    .small()
                    .ghost()
                    .label("Cancel")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.limit_action(LimitAction::Off, cx))),
            );
        }
        if armed != LimitAction::Snooze {
            buttons = buttons.child(
                Button::new("limit-snooze")
                    .small()
                    .outline()
                    .icon(X::Clock)
                    .label("Snooze until reset")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.limit_action(LimitAction::Snooze, cx))),
            );
        }
        if armed != LimitAction::Resume {
            buttons = buttons.child(
                Button::new("limit-resume")
                    .small()
                    .primary()
                    .icon(X::CirclePlay)
                    .label("Resume at reset")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.limit_action(LimitAction::Resume, cx))),
            );
        }
        v_flex()
            .flex_none()
            .mx_5()
            .mt_3()
            .p_3()
            .gap_2()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.warning.opacity(0.6))
            .bg(theme.warning.opacity(0.07))
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(X::Gauge).small().text_color(warn_text(cx)))
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("Stopped by the usage limit")),
            )
            .child(div().text_sm().text_color(theme.muted_foreground).child(crate::core::convert::usage_limit_text(stop)))
            .child(buttons)
    }

    fn open_card(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let card = self.store.read(cx).card(id).cloned();
        if let Some(card) = card {
            super::card_editor::CardEditor::open(self.store.clone(), Some(card.clone()), card.column, None, window, cx);
        }
    }

    /// The token budget of an audit or import session: a meter, and the Continue / Stop prompt
    /// once it pauses at the limit.
    fn render_token_gate(&self, s: &Session, gate: audit::TokenGateStatus, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let busy = self.pending.is_some() || s.stopping;
        let what = match s.tool_scope {
            ToolScope::Init => "The import",
            ToolScope::Audit => "The audit",
            ToolScope::Work => "The session",
            ToolScope::Quick => "The chat",
            ToolScope::Plan => "The orchestrator",
            ToolScope::Manage => "The project manager",
        };
        if !gate.pause {
            return h_flex()
                .flex_none()
                .px_5()
                .py_1p5()
                .gap_3()
                .border_b_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(Icon::new(X::Gauge).xsmall())
                .child("Token budget")
                .child(div().w(px(320.)).child(token_meter(gate.used_tokens, gate.limit_tokens, cx)))
                .child("pauses at the limit and asks before it goes on");
        }
        v_flex()
            .flex_none()
            .mx_5()
            .mt_3()
            .p_3()
            .gap_2()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.warning.opacity(0.6))
            .bg(theme.warning.opacity(0.07))
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(X::Gauge).small().text_color(warn_text(cx)))
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("Paused at the token limit"))
                    .child(div().flex_1())
                    .child(div().w(px(300.)).child(token_meter(gate.used_tokens, gate.limit_tokens, cx))),
            )
            .child(div().text_sm().text_color(theme.muted_foreground).child(format!(
                "{what} has used {} tokens. Continue lets it run on to the next limit; Stop ends it and keeps what it found so far.",
                fmt_tokens(gate.used_tokens)
            )))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(key_hint("alt-s", "stop", cx))
                    .child(key_hint("alt-c", "continue", cx))
                    .child(
                        Button::new("gate-stop")
                            .small()
                            .outline()
                            .icon(X::Square)
                            .label("Stop, keep findings")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.gate_answer(false, cx))),
                    )
                    .child(
                        Button::new("gate-continue")
                            .small()
                            .primary()
                            .icon(X::CirclePlay)
                            .label(if busy { "Working…" } else { "Continue" })
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.gate_answer(true, cx))),
                    ),
            )
    }

    /// The card the session works on, and the cards it created (reverse mode, audits, imports).
    fn render_cards(&self, s: &Session, cx: &mut Context<Self>) -> Option<Div> {
        let store = self.store.read(cx);
        let focused = s.card_id.as_deref().and_then(|id| store.card(id)).map(|c| (c.id.clone(), c.title.clone(), c.column));
        let created: Vec<(CardId, String, Column)> = store
            .cards_created_by(&s.id)
            .into_iter()
            .filter(|c| Some(&c.id) != s.card_id.as_ref())
            .map(|c| (c.id.clone(), c.title.clone(), c.column))
            .collect();
        if focused.is_none() && created.is_empty() && !s.reverse {
            return None;
        }
        let theme = cx.theme().clone();
        let chip = |key: String, id: CardId, title: String, column: Column, strong: bool, cx: &mut Context<Self>| {
            h_flex()
                .id(SharedString::from(key))
                .flex_none()
                .max_w(px(280.))
                .h(px(24.))
                .px_2()
                .gap_1p5()
                .rounded(theme.radius)
                .border_1()
                .border_color(if strong { theme.primary.opacity(0.6) } else { theme.border })
                .bg(if strong { theme.primary.opacity(0.08) } else { theme.secondary })
                .text_xs()
                .cursor_pointer()
                .hover(|st| st.bg(theme.secondary_hover))
                .child(Icon::new(X::SquareKanban).xsmall().text_color(theme.muted_foreground))
                .child(div().min_w_0().truncate().child(title))
                .child(div().flex_none().text_color(theme.muted_foreground).child(column.label()))
                .on_click(cx.listener(move |this, _, window, cx| this.open_card(&id, window, cx)))
        };
        let mut row = h_flex().flex_none().flex_wrap().px_5().py_1p5().gap_2().border_b_1().border_color(theme.border).text_xs();
        let has_card = focused.is_some();
        if let Some((id, title, column)) = focused {
            row = row.child(div().text_color(theme.muted_foreground).child("Card")).child(chip(format!("card-{id}"), id, title, column, true, cx));
        }
        if !created.is_empty() {
            row = row.child(div().text_color(theme.muted_foreground).child(format!("Created {}", plural(created.len(), "card", "cards"))));
            for (id, title, column) in created {
                row = row.child(chip(format!("created-{id}"), id, title, column, false, cx));
            }
        } else if s.reverse && !has_card {
            row = row.child(div().text_color(theme.muted_foreground).child("No cards yet: the agent writes them on the board from your prompt."));
        }
        Some(row)
    }

    /// Runs a stop or resume, showing `doing` until the core answers either way.
    fn track(&mut self, doing: &'static str, what: &'static str, fut: CoreResult<()>, cx: &mut Context<Self>) {
        self.pending = Some(doing);
        let done = |this: &mut Self, cx: &mut Context<Self>| {
            this.pending = None;
            cx.notify();
        };
        store::call_or(&self.store, cx, what, fut, move |this: &mut Self, _, cx| done(this, cx), move |this: &mut Self, _, cx| done(this, cx));
        cx.notify();
    }

    /// "Edit from here" on a user message: the core puts the worktree's files back to the state
    /// before it (and rewinds the conversation when it can); the message comes back into the
    /// composer to be edited and sent again.
    fn edit_from(&mut self, node: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy(cx) || !self.session(cx).is_some_and(|s| s.can_edit_from()) {
            return;
        }
        let Some(seq) = self.transcript.seq_of(node) else { return };
        let fut = self.store.read(cx).core().edit_from(self.session_id.clone(), seq);
        self.pending = Some("Going back to that message…");
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let r = fut.await;
            this.update_in(cx, |this, window, cx| {
                this.pending = None;
                match r {
                    Ok(r) => {
                        this.prompt.update(cx, |p, cx| p.set_value(r.draft, window, cx));
                        this.prompt.focus_handle(cx).focus(window, cx);
                        if let Some(note) = r.note {
                            this.store.update(cx, |s, cx| s.notice(NoticeLevel::Info, note, cx));
                        }
                    }
                    Err(e) => this.store.update(cx, |s, cx| s.report("Editing from that message", &e, cx)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Restarts the backend through its own resume (failed or interrupted sessions) and lets it
    /// carry on. Without a note the core continues the cut-off work itself (it sends a short
    /// continue prompt, shown as "from the core"); a note is sent as the next message instead.
    fn resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy(cx) {
            return;
        }
        let note = self.resume_note.read(cx).value().trim().to_string();
        self.resume_note.update(cx, |n, cx| n.set_value("", window, cx));
        let fut = self.store.read(cx).core().resume_session(self.session_id.clone(), (!note.is_empty()).then_some(note));
        self.track("Resuming the agent…", "Resuming the session", fut, cx);
        self.prompt.focus_handle(cx).focus(window, cx);
    }

    pub fn take_over(&mut self, cx: &mut Context<Self>) {
        let Some((state, preset)) = self.session(cx).map(|s| (s.state, s.preset)) else { return };
        // Advisor and Reviewer never edit, so there is nothing to take over from them.
        if !preset.edits() || matches!(state, SessionState::TakenOver | SessionState::Finished) || self.busy(cx) {
            return;
        }
        let fut = self.store.read(cx).core().take_over(self.session_id.clone());
        let title = self.session_id.clone();
        store::call(&self.store, cx, "Taking over", fut, move |this: &mut Self, brief, cx| {
            // The core replies at once and ends the agent in the background: open the terminal
            // when it reports `stopping: false` (at once if it already has).
            this.terminal_after_stop = Some((brief.workspace.clone(), title));
            this.brief = Some(brief);
            this.open_pending_terminal(cx);
            cx.notify();
        });
    }

    fn hand_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session(cx).map(|s| s.state) != Some(SessionState::TakenOver) || self.busy(cx) {
            return;
        }
        let note = self.handback_note.read(cx).value().trim().to_string();
        self.handback_note.update(cx, |n, cx| n.set_value("", window, cx));
        let fut = self.store.read(cx).core().hand_back(self.session_id.clone(), note);
        store::call(&self.store, cx, "Handing back", fut, |this: &mut Self, _, cx| {
            this.brief = None;
            cx.notify();
        });
        self.prompt.focus_handle(cx).focus(window, cx);
    }

    fn answer(&mut self, decision: PermissionDecision, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.store.read(cx).permission_for_session(&self.session_id).map(|(i, _)| i.id.clone()) else { return };
        let msg = self.perm_message.read(cx).value().trim().to_string();
        self.perm_message.update(cx, |m, cx| m.set_value("", window, cx));
        let fut = self.store.read(cx).core().answer_permission(item, decision, (!msg.is_empty()).then_some(msg));
        store::fire(&self.store, cx, "Answering the permission request", fut);
    }

    /// Keeps the question form in step with the question the agent waits on. A new question
    /// takes the keyboard when the user is in this view and not in the middle of a message.
    fn sync_question(&mut self, q: Option<QuestionRequest>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(q) = q else {
            if let Some((form, _)) = self.question.take() {
                // Answered or withdrawn: give the keys back to the message field.
                if form.read(cx).contains_focus(window, cx) {
                    self.prompt.focus_handle(cx).focus(window, cx);
                }
            }
            return;
        };
        if self.question.as_ref().is_some_and(|(f, _)| f.read(cx).id() == q.id.as_str()) {
            return;
        }
        // The message field counts too: on the first frame of a freshly opened session it holds the
        // focus before this view's own focus tree exists, so `contains_focused` is still false.
        let in_prompt = self.prompt.focus_handle(cx).is_focused(window);
        let here = in_prompt || self.focus.contains_focused(window, cx) || self.question.as_ref().is_some_and(|(f, _)| f.read(cx).contains_focus(window, cx));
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

    fn render_question(&self, form: &Entity<QuestionForm>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let r = &form.read(cx).request;
        let title = match r.kind {
            QuestionKind::Plan => "The agent presents a plan for your approval".to_string(),
            QuestionKind::Ask if r.questions.len() > 1 => format!("The agent asks you {} questions", r.questions.len()),
            QuestionKind::Ask => "The agent asks you".to_string(),
        };
        v_flex()
            .flex_none()
            .mx_5()
            .mt_3()
            .p_3()
            .gap_2()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.warning.opacity(0.6))
            .bg(theme.warning.opacity(0.07))
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(question_icon().small().text_color(warn_text(cx)))
                    .child(div().flex_1().min_w_0().text_sm().font_weight(FontWeight::SEMIBOLD).child(title))
                    .child(div().flex_none().text_xs().text_color(theme.muted_foreground).child("It waits until you answer"))
                    .child(
                        Button::new("question-inbox")
                            .xsmall()
                            .ghost()
                            .label("Inbox")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Inbox)))),
                    ),
            )
            // Long plans and many questions scroll inside the banner; the transcript keeps room.
            .child(form.clone())
    }

    fn open_editor(&mut self, files: Vec<String>, cx: &mut Context<Self>) {
        let Some(ws) = self.session(cx).map(|s| s.workspace.clone()) else { return };
        let files = if files.is_empty() { vec![".".to_string()] } else { files };
        cx.emit(Nav::Editor { cwd: ws, files });
    }

    fn open_terminal(&mut self, cx: &mut Context<Self>) {
        let Some(ws) = self.session(cx).map(|s| s.workspace.clone()) else { return };
        cx.emit(Nav::Terminal { cwd: ws, title: self.session_id.clone() });
    }

    fn toggle(&mut self, node: usize, cx: &mut Context<Self>) {
        let up = self.transcript.toggle(node);
        self.apply_rows(up, cx);
    }

    fn set_all_open(&mut self, open: bool, cx: &mut Context<Self>) {
        let up = self.transcript.set_all_open(open);
        self.apply_rows(up, cx);
    }

    fn toggle_group(&mut self, first: usize, cx: &mut Context<Self>) {
        let up = self.transcript.toggle_group(first);
        self.apply_rows(up, cx);
    }

    /// Shows this transcript at `v` and remembers it for the others (`ui_state`).
    fn set_visibility(&mut self, v: Visibility, cx: &mut Context<Self>) {
        if cx.has_global::<UiPrefs>() {
            cx.update_global::<UiPrefs, _>(|p, _| {
                p.state.transcript_visibility = v;
                p.flush();
            });
        }
        if self.transcript.visibility() != v {
            let up = self.transcript.set_visibility(v);
            self.apply_rows(up, cx);
        }
    }

    /// Picks up a visibility chosen in another session's view.
    fn sync_visibility(&mut self, cx: &mut Context<Self>) {
        let want = cx.try_global::<UiPrefs>().map(|p| p.state.transcript_visibility).unwrap_or_default();
        if !self.loading && self.transcript.visibility() != want {
            let up = self.transcript.set_visibility(want);
            self.apply_rows(up, cx);
        }
    }

    /// A folded run of calls: one summary line; a click expands it.
    fn render_group(&mut self, ix: usize, first: usize, count: usize, open: bool, cx: &mut Context<Self>) -> AnyElement {
        let summary = self.transcript.group_summary(first, count);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let line = h_flex()
            .id(("group", first))
            .h(px(24.))
            .px_1()
            .gap_2()
            .rounded(theme.radius)
            .cursor_pointer()
            .hover(|s| s.bg(theme.list_hover))
            .text_xs()
            .text_color(muted)
            .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).xsmall())
            .child(Icon::new(X::Layers).xsmall())
            .child(div().flex_1().min_w_0().truncate().child(summary))
            .child(div().flex_none().child(if count == 1 { "1 step".to_string() } else { format!("{count} steps") }))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(first, cx)));
        h_flex()
            .w_full()
            .justify_center()
            .when(ix == 0, |d| d.pt_4())
            .child(div().w_full().max_w(px(920.)).pb(px(4.)).child(line))
            .into_any_element()
    }

    // ---- rendering -----------------------------------------------------------------------------

    fn render_row(&mut self, ix: usize, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.transcript.rows().get(ix).copied() else { return div().into_any_element() };
        if let Part::Group { count, open } = row.part {
            return self.render_group(ix, row.node, count, open, cx);
        }
        let node = self.transcript.node(row.node).clone();
        let open = self.transcript.is_open(row.node);
        let running = self.transcript.is_running(row.node);
        let workspace = self.store.read(cx).session(&self.session_id).map(|s| s.workspace.clone()).unwrap_or_default();
        let editable = matches!(node.kind, NodeKind::User { .. })
            && self.transcript.seq_of(row.node).is_some()
            && self.session(cx).is_some_and(|s| s.can_edit_from());
        let busy = self.busy(cx);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let nested = row.depth > 0;

        let content: AnyElement = match (&node.kind, row.part) {
            (NodeKind::User { text }, _) => v_flex()
                .gap_1()
                .px_3()
                .py_2()
                .rounded(theme.radius_lg)
                .bg(theme.secondary)
                .border_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .gap_1p5()
                        .text_xs()
                        .text_color(muted)
                        .child(Icon::new(IconName::User).xsmall())
                        .child(div().flex_1().child("You"))
                        .when(editable, |h| {
                            h.child(
                                Button::new(("edit-from", row.node))
                                    .xsmall()
                                    .ghost()
                                    .icon(X::Pencil)
                                    .label("Edit from here")
                                    .tooltip("Put the files back to before this message and edit it in the composer; the conversation resumes from there")
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, window, cx| this.edit_from(row.node, window, cx))),
                            )
                        }),
                )
                .when(!text.is_empty(), |d| d.child(div().text_sm().child(TextView::markdown(("user-md", row.node), text.clone()).selectable(true))))
                .when(!node.images.is_empty(), |d| d.child(attachments::thumbs(row.node, &node.images, cx)))
                .into_any_element(),
            (NodeKind::Assistant { text }, _) => div()
                .text_sm()
                .when(nested, |d| d.text_color(muted))
                .child(TextView::markdown(("md", row.node), text.clone()).selectable(true))
                .into_any_element(),
            (NodeKind::Thinking { text }, _) => {
                let first = text.lines().next().unwrap_or("").to_string();
                v_flex()
                    .child(
                        h_flex()
                            .id(("thinking", row.node))
                            .h(px(26.))
                            .gap_2()
                            .px_1()
                            .rounded(theme.radius)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.list_hover))
                            .text_xs()
                            .text_color(muted)
                            .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).xsmall())
                            .child(Icon::new(X::Brain).xsmall())
                            .child(div().flex_none().child("Thinking"))
                            .when(!open, |d| d.child(div().flex_1().min_w_0().truncate().italic().child(first)))
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle(row.node, cx))),
                    )
                    .when(open, |d| d.child(div().pl(px(26.)).pt_1().text_xs().italic().text_color(muted).child(text.clone())))
                    .into_any_element()
            }
            (NodeKind::Tool { name, input, result, is_error, .. }, Part::Main) => {
                let has_children = !node.children.is_empty();
                let header = h_flex()
                    .id(("tool", row.node))
                    .h(px(28.))
                    .px_2()
                    .gap_2()
                    .rounded(theme.radius)
                    .bg(theme.muted.opacity(0.6))
                    .border_1()
                    .border_color(theme.border.opacity(0.7))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.list_hover))
                    .text_xs()
                    .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).xsmall().text_color(muted))
                    .child(Icon::new(tool_icon(name)).xsmall().text_color(muted))
                    .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).child(name.clone()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(muted)
                            .child(clip_summary(&relative_to_workspace(&tool_summary_line(name, input), &workspace))),
                    )
                    .when(has_children, |d| d.child(div().flex_none().text_color(muted).child(format!("{} steps", node.children.len()))))
                    .when_some(html_preview(name, input, &workspace).filter(|_| !running && !*is_error), |d, page| {
                        d.child(
                            Button::new(("preview", row.node))
                                .xsmall()
                                .ghost()
                                .icon(X::SquareArrowOutUpRight)
                                .label("Open preview")
                                .tooltip("Open the page in your default browser (a plain file, without Driver)")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    // Not the row's click (fold or unfold the call).
                                    cx.stop_propagation();
                                    this.open_preview(&page, cx);
                                })),
                        )
                    })
                    .child(if running {
                        Spinner::new().xsmall().color(theme.blue).into_any_element()
                    } else if *is_error {
                        h_flex().flex_none().gap_1().text_color(theme.danger).child(Icon::new(IconName::CircleX).xsmall()).child("error").into_any_element()
                    } else {
                        Icon::new(IconName::Check).xsmall().text_color(theme.green).into_any_element()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle(row.node, cx)));
                let details = open.then(|| {
                    let rel = |p: &str| relative_to_workspace(p, &workspace);
                    v_flex()
                        .pl(px(24.))
                        .pt_1p5()
                        .gap_1p5()
                        .child(section_label("Input", cx))
                        .child(tool_md(("tool-in", row.node), toolmd::input_markdown(name, input, &rel), false, cx))
                        .when(!has_children, |d| match result {
                            Some(r) => d.child(section_label("Result", cx)).child(tool_md(("tool-out", row.node), toolmd::result_markdown(name, input, r), *is_error, cx)),
                            None => d,
                        })
                });
                v_flex()
                    .child(header)
                    .children(details)
                    .when(!has_children && !node.images.is_empty(), |d| d.child(div().pl(px(24.)).pt_1p5().child(attachments::thumbs(row.node, &node.images, cx))))
                    .into_any_element()
            }
            (NodeKind::Tool { .. }, Part::Group { .. }) => div().into_any_element(),
            (NodeKind::Tool { result, is_error, name, input, .. }, Part::ToolResult) => v_flex()
                .gap_1p5()
                .child(
                    h_flex()
                        .gap_1p5()
                        .text_xs()
                        .text_color(muted)
                        .child(Icon::new(X::CornerDownLeft).xsmall())
                        .child(format!("{name} result")),
                )
                .child(tool_md(("tool-out", row.node), toolmd::result_markdown(name, input, result.as_deref().unwrap_or("")), *is_error, cx))
                .when(!node.images.is_empty(), |d| d.child(attachments::thumbs(row.node, &node.images, cx)))
                .into_any_element(),
            (NodeKind::TurnEnd { usage }, _) => h_flex()
                .gap_2()
                .text_xs()
                .text_color(muted)
                .child(div().flex_1().h(px(1.)).bg(theme.border))
                .child(Icon::new(X::Coins).xsmall())
                .child(usage_line(usage))
                .into_any_element(),
            (NodeKind::System { text }, _) => h_flex()
                .justify_center()
                .items_start()
                .gap_1p5()
                .text_xs()
                .text_color(muted)
                .child(div().flex_none().pt(px(2.)).child(Icon::new(IconName::Info).xsmall()))
                // Shrinks and wraps instead of running off both sides.
                .child(div().min_w_0().line_clamp(3).child(text.clone()))
                .into_any_element(),
        };

        let gap = match &node.kind {
            NodeKind::Tool { .. } | NodeKind::Thinking { .. } => px(4.),
            _ => px(12.),
        };
        let indent = px(row.depth.saturating_sub(1) as f32 * 18.);
        let inner = if nested {
            div()
                .ml(px(10.) + indent)
                .pl_4()
                .border_l_2()
                .border_color(theme.blue.opacity(0.35))
                .pb(px(6.))
                .child(content)
        } else {
            div().pb(gap).child(content)
        };
        h_flex()
            .w_full()
            .justify_center()
            // Breathing room above the first row so it does not touch the header or banner.
            .when(ix == 0, |d| d.pt_4())
            .child(div().w_full().max_w(px(920.)).child(inner))
            .into_any_element()
    }

    fn render_header(&self, s: &Session, changeset: Option<ChangesetId>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let taken = s.state == SessionState::TakenOver;
        let active = s.state.is_active() && !s.stopping;
        let busy = self.pending.is_some() || s.stopping;
        let meta = h_flex()
            .gap_2()
            .text_xs()
            .text_color(muted)
            .min_w_0()
            .child(s.backend.label())
            .child("·")
            .child(s.role_label())
            .child("·")
            .child(s.model.clone())
            .children(s.effort.map(|e| h_flex().gap_1().child("·").child(format!("effort {}", e.as_str()))))
            .children(s.advisor_model.clone().map(|a| h_flex().gap_1().child("·").child(format!("advisor {a}"))))
            .children(s.branch.clone().map(|b| h_flex().gap_1().child("·").child(Icon::new(X::GitBranch).xsmall()).child(b)))
            // Claude Code's classifier decides what would otherwise be asked.
            .when(s.permission_classifier, |d| {
                d.child("·").child(
                    h_flex()
                        .id("classifier-marker")
                        .flex_none()
                        .gap_1()
                        .child(Icon::new(X::ShieldCheck).xsmall())
                        .child("Classifier")
                        .tooltip(|window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(
                                "Claude Code's classifier decides what would otherwise be asked. Deny rules still apply; edits still follow the working agreement.",
                            )
                            .build(window, cx)
                        }),
                )
            })
            .child("·")
            .child(div().min_w_0().truncate().font_family(theme.mono_font_family.clone()).child(shorten_path(&s.workspace)));
        h_flex()
            .flex_none()
            .w_full()
            .px_5()
            .py_2p5()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_3()
                            .min_w_0()
                            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).truncate().child(s.title.clone()))
                            .child(state_pill(s.state, cx)),
                    )
                    .child(meta),
            )
            .children(changeset.map(|cs| {
                Button::new("open-review")
                    .small()
                    .outline()
                    .icon(X::GitPullRequest)
                    .label("Open review")
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::Go(Route::Review(cs.clone())))))
            }))
            // Model, effort and advisor for the next turn (Claude Code restarts with them when idle).
            .when(!s.state.is_final() && !taken, |d| d.child(self.options.clone()))
            .child(
                h_flex()
                    .flex_none()
                    .gap_0p5()
                    .child(
                        Button::new("mode-transcript")
                            .small()
                            .ghost()
                            .icon(X::ScrollText)
                            .label("Transcript")
                            .selected(!self.show_trails)
                            .on_click(cx.listener(|this, _, _, cx| this.set_trails(false, cx))),
                    )
                    .child({
                        let weak = cx.weak_entity();
                        let current = self.transcript.visibility();
                        Button::new("transcript-visibility")
                            .small()
                            .ghost()
                            .icon(if current == Visibility::All { X::Eye } else { X::EyeOff })
                            .tooltip(format!("Transcript: {}", current.label()))
                            .dropdown_menu(move |menu, _, _| {
                                let mut menu = menu.label("Show in the transcript");
                                for v in Visibility::ALL {
                                    let w = weak.clone();
                                    menu = menu.item(PopupMenuItem::new(v.label()).checked(v == current).on_click(move |_, _, cx| {
                                        w.update(cx, |this, cx| this.set_visibility(v, cx)).ok();
                                    }));
                                }
                                menu.separator().label("Permissions, questions and errors always show.")
                            })
                    })
                    .child(
                        Button::new("mode-trails")
                            .small()
                            .ghost()
                            .icon(X::Activity)
                            .label("Trails")
                            .selected(self.show_trails)
                            .tooltip("Where the agent's attention goes, and how fast")
                            .on_click(cx.listener(|this, _, _, cx| this.set_trails(true, cx))),
                    ),
            )
            .child(
                Button::new("session-usage")
                    .small()
                    .ghost()
                    .icon(X::Gauge)
                    .tooltip("Where this session's context went")
                    .on_click(cx.listener(|this, _, window, cx| super::usage::UsageView::open(this.store.clone(), this.session_id.clone(), window, cx))),
            )
            .child(
                Button::new("session-terminal")
                    .small()
                    .ghost()
                    .icon(X::Terminal)
                    .tooltip("Terminal in the session workspace")
                    .on_click(cx.listener(|this, _, _, cx| this.open_terminal(cx))),
            )
            .when(active, |d| {
                d.child(
                    Button::new("interrupt")
                        .small()
                        .outline()
                        .icon(X::CircleStop)
                        .label("Interrupt")
                        .tooltip_with_action("Interrupt", &Interrupt, Some("Session"))
                        .on_click(cx.listener(|this, _, _, cx| this.interrupt(cx))),
                )
            })
            // No Resume for an idle session: its turn is over, and sending a message restarts the
            // backend when none is running (interrupted and failed sessions get a banner).
            .when(!s.state.is_final() && !taken, |d| {
                d.child(
                    Button::new("stop")
                        .small()
                        .ghost()
                        .icon(X::Square)
                        .label(if busy { "Stopping…" } else { "Stop" })
                        .loading(busy)
                        .disabled(busy)
                        .tooltip("End the session and stop the agent process")
                        .on_click(cx.listener(|this, _, window, cx| this.confirm_stop(window, cx))),
                )
            })
            // Advisor and Reviewer only read: there is no work in progress to take over.
            .when(!taken && !matches!(s.state, SessionState::Finished) && s.preset.edits(), |d| {
                d.child(
                    Button::new("take-over")
                        .small()
                        .primary()
                        .icon(X::Hand)
                        .label("Take over")
                        .disabled(busy)
                        .tooltip_with_action("Pause the agent and work by hand", &TakeOver, Some("Session"))
                        .on_click(cx.listener(|this, _, _, cx| this.take_over(cx))),
                )
            })
            .when(taken, |d| {
                d.child(
                    Button::new("hand-back-top")
                        .small()
                        .primary()
                        .icon(X::LogOut)
                        .label(if busy { "Pausing the agent…" } else { "Hand back" })
                        .loading(busy)
                        .disabled(busy)
                        .tooltip_with_action("Resume the agent", &HandBack, Some("Session"))
                        .on_click(cx.listener(|this, _, window, cx| this.hand_back(window, cx))),
                )
            })
    }

    fn render_permission(&self, item: &InboxItem, p: &PermissionRequest, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let workspace = self.store.read(cx).session(&self.session_id).map(|s| s.workspace.clone()).unwrap_or_default();
        let theme = cx.theme();
        let preview = match &p.diff_preview {
            Some(d) => diff_block(d, 400, cx).into_any_element(),
            None => code_block(clip(&p.input), cx).into_any_element(),
        };
        let _ = item;
        v_flex()
            .flex_none()
            .mx_5()
            .mt_3()
            .p_3()
            .gap_2()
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
                            .child(clip_summary(&relative_to_workspace(&tool_summary_line(&p.tool, &p.input), &workspace))),
                    )
                    .when(p.diff_preview.is_some(), |d| d.child(div().flex_none().text_xs().text_color(theme.muted_foreground).child("Nothing is written until you allow it")))
                    .child(
                        Button::new("perm-inbox")
                            .xsmall()
                            .ghost()
                            .label("Inbox")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Inbox)))),
                    ),
            )
            .child(div().id("perm-preview").max_h(px(260.)).overflow_y_scroll().child(preview))
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.perm_message).small()))
                    .child(
                        Button::new("perm-deny")
                            .small()
                            .outline()
                            .label("Deny")
                            .on_click(cx.listener(|this, _, window, cx| this.answer(PermissionDecision::Deny, window, cx))),
                    )
                    .child(
                        Button::new("perm-session")
                            .small()
                            .outline()
                            .label("Allow for session")
                            .on_click(cx.listener(|this, _, window, cx| this.answer(PermissionDecision::AllowForSession, window, cx))),
                    )
                    .child(
                        Button::new("perm-allow")
                            .small()
                            .primary()
                            .icon(IconName::Check)
                            .label("Allow")
                            .on_click(cx.listener(|this, _, window, cx| this.answer(PermissionDecision::Allow, window, cx))),
                    ),
            )
    }

    /// Failed or interrupted: what went wrong and a resume with an optional note.
    fn render_stopped(&self, s: &Session, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let failed = s.state == SessionState::Failed;
        let color = if failed { theme.danger } else { theme.warning };
        let title = if failed { "The session failed" } else { "The session was interrupted" };
        v_flex()
            .flex_none()
            .mx_5()
            .mt_3()
            .p_3()
            .gap_2()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(color.opacity(0.6))
            .bg(color.opacity(0.07))
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(Icon::new(X::TriangleAlert).small().text_color(color))
                    .child(div().flex_none().text_sm().font_weight(FontWeight::SEMIBOLD).child(title))
                    .children(s.error.clone().map(|e| {
                        div().flex_1().min_w_0().truncate().text_xs().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(e)
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.resume_note).small()))
                    .child(
                        Button::new("resume-banner")
                            .small()
                            .primary()
                            .icon(X::RotateCcw)
                            .label("Resume")
                            .disabled(self.pending.is_some() || s.stopping)
                            .on_click(cx.listener(|this, _, window, cx| this.resume(window, cx))),
                    ),
            )
    }

    fn render_brief(&self, b: &HandoffBrief, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let mono = theme.mono_font_family.clone();
        let muted = theme.muted_foreground;
        let section = |label: &'static str, cx: &App| v_flex().gap_1p5().child(section_label(label, cx));
        let files = b.files_touched.clone();
        let mut files_el = v_flex().gap_0p5();
        for (i, f) in b.files_touched.iter().enumerate() {
            let file = f.clone();
            files_el = files_el.child(
                h_flex()
                    .id(("brief-file", i))
                    .h(px(24.))
                    .px_1p5()
                    .gap_1p5()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.list_hover))
                    .text_xs()
                    .font_family(mono.clone())
                    .child(Icon::new(IconName::File).xsmall().text_color(muted))
                    .child(div().min_w_0().truncate().child(f.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| this.open_editor(vec![file.clone()], cx))),
            );
        }
        v_flex()
            .id("handoff-brief")
            .w(px(340.))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .p_4()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Icon::new(X::Hand).small().text_color(theme.magenta))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child("Handoff brief")),
                    )
                    .child(div().text_xs().text_color(muted).child("The agent is paused. Work in the terminal or your editor, then hand back with a note.")),
            )
            .child(section("TASK", cx).child(div().text_sm().child(b.task.clone())))
            .child(
                section("WORKSPACE", cx)
                    .child(div().text_xs().font_family(mono.clone()).child(shorten_path(&b.workspace)))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("brief-term")
                                    .xsmall()
                                    .outline()
                                    .icon(X::Terminal)
                                    .label("Terminal")
                                    .on_click(cx.listener(|this, _, _, cx| this.open_terminal(cx))),
                            )
                            .child(
                                Button::new("brief-editor")
                                    .xsmall()
                                    .outline()
                                    .icon(X::Pencil)
                                    .label("Editor")
                                    .on_click(cx.listener(move |this, _, _, cx| this.open_editor(files.clone(), cx))),
                            ),
                    ),
            )
            .when(!b.files_touched.is_empty(), |d| d.child(section("FILES TOUCHED", cx).child(files_el)))
            .children(b.last_plan.clone().map(|plan| section("LAST PLAN", cx).child(div().text_sm().child(TextView::markdown("brief-plan", plan)))))
            .when(!b.failing_checks.is_empty(), |d| {
                d.child(section("FAILING CHECKS", cx).children(b.failing_checks.iter().map(|c| {
                    h_flex().gap_2().text_xs().child(dot(cx.theme().danger)).child(div().min_w_0().child(c.clone()))
                })))
            })
            .when(!b.open_permissions.is_empty(), |d| {
                d.child(section("OPEN PERMISSIONS", cx).children(b.open_permissions.iter().map(|c| {
                    h_flex().gap_2().text_xs().child(dot(cx.theme().warning)).child(div().min_w_0().child(c.clone()))
                })))
            })
    }

    /// The `/btw` card above the message field: the question, a spinner until the answer
    /// arrives, then the answer (markdown, selectable) and its cost; dismissable.
    fn render_btw(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let card = self.store.read(cx).btw.get(&self.session_id).cloned()?;
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let body: AnyElement = match &card.answer {
            None => h_flex()
                .gap_2()
                .text_xs()
                .text_color(muted)
                .child(Spinner::new().xsmall().color(theme.blue))
                .child("Answering on the side; the agent is not interrupted…")
                .into_any_element(),
            Some(a) => match &a.error {
                Some(e) => div().text_sm().text_color(theme.danger).child(format!("No answer: {e}")).into_any_element(),
                None => div()
                    .id("btw-answer")
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .text_sm()
                    .child(TextView::markdown(SharedString::from(format!("btw-{}", a.btw_id)), a.text.clone()).selectable(true))
                    .into_any_element(),
            },
        };
        let cost = card.answer.as_ref().filter(|a| a.error.is_none() && a.cost_usd > 0.0).map(|a| format!("${:.4}", a.cost_usd));
        Some(
            v_flex()
                .mx_2()
                .mt_2()
                .p_2()
                .gap_1p5()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.blue.opacity(0.35))
                .bg(theme.blue.opacity(0.05))
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .child(Icon::new(X::MessageSquare).xsmall().text_color(theme.blue))
                        .child(div().flex_none().font_weight(FontWeight::MEDIUM).child("btw"))
                        .child(div().flex_1().min_w_0().truncate().text_color(muted).child(card.question.clone()))
                        .when_some(cost, |d, c| d.child(div().flex_none().text_color(muted).child(c)))
                        .child(
                            Button::new("btw-dismiss")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Close)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let sid = this.session_id.clone();
                                    this.store.update(cx, |s, cx| s.dismiss_btw(&sid, cx));
                                })),
                        ),
                )
                .child(body)
                .into_any_element(),
        )
    }

    fn render_composer(&self, s: &Session, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let btw = self.render_btw(cx);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let total = self.transcript.total_usage();
        if s.state == SessionState::TakenOver {
            return v_flex()
                .flex_none()
                .mx_5()
                .mb_4()
                .p_3()
                .gap_2()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.magenta.opacity(0.5))
                .bg(theme.magenta.opacity(0.06))
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(if s.stopping {
                            Spinner::new().small().color(theme.magenta).into_any_element()
                        } else {
                            Icon::new(X::Hand).small().text_color(theme.magenta).into_any_element()
                        })
                        .child(div().font_weight(FontWeight::MEDIUM).child(if s.stopping { "Pausing the agent…" } else { "You have taken over." }))
                        .child(div().text_color(muted).text_xs().child(if s.stopping {
                            "Wait before editing: the terminal opens when the agent has stopped."
                        } else {
                            "The agent waits until you hand back."
                        })),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&self.handback_note)))
                        .child(
                            Button::new("hand-back")
                                .primary()
                                .icon(X::LogOut)
                                .label("Hand back")
                                .disabled(s.stopping)
                                .on_click(cx.listener(|this, _, window, cx| this.hand_back(window, cx))),
                        ),
                )
                .into_any_element();
        }
        let (status_icon, status): (AnyElement, String) = match s.state {
            SessionState::Starting | SessionState::Running => {
                let what = self
                    .transcript
                    .pending_call()
                    .and_then(|n| match &self.transcript.node(n).kind {
                        NodeKind::Tool { name, input, .. } => Some(format!("{name}  {}", tool_summary(name, input))),
                        _ => None,
                    })
                    .unwrap_or_else(|| "Working".into());
                (Spinner::new().xsmall().color(theme.blue).into_any_element(), what)
            }
            SessionState::WaitingPermission => (
                Icon::new(X::ShieldAlert).xsmall().text_color(warn_text(cx)).into_any_element(),
                "Waiting for your permission".into(),
            ),
            SessionState::WaitingAnswer => (
                question_icon().xsmall().text_color(warn_text(cx)).into_any_element(),
                "Waiting for your answer to the question above".into(),
            ),
            SessionState::Idle => (dot(muted).into_any_element(), "Idle. Your turn.".into()),
            SessionState::Interrupted => (
                dot(theme.warning).into_any_element(),
                match &s.error {
                    Some(e) => format!("Interrupted ({e}). Send a message or Resume to continue."),
                    None => "Interrupted. Send a message or Resume to continue.".into(),
                },
            ),
            SessionState::InReview => (dot(theme.cyan).into_any_element(), "Changeset in review. Messages reopen the session.".into()),
            SessionState::Finished => (dot(theme.green).into_any_element(), "Finished. Start a new session from the card to continue.".into()),
            SessionState::Failed => (dot(theme.danger).into_any_element(), "Failed. Resume or send a message to retry.".into()),
            SessionState::TakenOver => unreachable!(),
        };
        let (status_icon, status) = match (self.pending, s.stopping) {
            (Some(doing), _) => (Spinner::new().xsmall().color(theme.blue).into_any_element(), doing.to_string()),
            (None, true) => (
                Spinner::new().xsmall().color(theme.blue).into_any_element(),
                "Stopping the agent… messages wait until it has stopped.".to_string(),
            ),
            (None, false) => (status_icon, status),
        };
        let picks = self.picker_matches(cx);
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
        let asks_btw = btw_question(self.prompt.read(cx).value().trim()).is_some();
        let blocked = !asks_btw && (matches!(s.state, SessionState::WaitingPermission | SessionState::WaitingAnswer | SessionState::Finished) || s.stopping);
        v_flex()
            .flex_none()
            .mx_5()
            .mb_4()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .when_some(btw, |d, b| d.child(b))
            // Image files dropped anywhere on the composer are attached.
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                let (images, refused) = attachments::from_paths(paths.paths());
                this.attach(images, refused, cx);
            }))
            .when_some(tray, |d, t| d.child(t))
            .when(!picks.is_empty(), |d| {
                let weak = cx.weak_entity();
                d.child(skill_picker::render_list(
                    &picks,
                    self.skills.selected,
                    move |name, window, cx| {
                        weak.update(cx, |this, cx| this.insert_skill(name, window, cx)).ok();
                    },
                    cx,
                ))
            })
            .child(
                tab_leaves(div().px_1().pt_1()).child(
                    div()
                        .when(!picks.is_empty(), |d| d.key_context("SkillPicker"))
                        .on_action(cx.listener(|this, _: &PickerUp, _, cx| this.picker_step(-1, cx)))
                        .on_action(cx.listener(|this, _: &PickerDown, _, cx| this.picker_step(1, cx)))
                        .on_action(cx.listener(|this, _: &PickerAccept, window, cx| this.picker_accept(window, cx)))
                        .on_action(cx.listener(|this, _: &PickerClose, _, cx| this.picker_close(cx)))
                        .child(Textarea::new(&self.prompt).appearance(false).on_paste({
                            // An image (or an image file) on the clipboard is attached; text is
                            // pasted as always.
                            let weak = cx.weak_entity();
                            move |item, _, cx| {
                                let (images, refused) = attachments::from_clipboard(item);
                                if images.is_empty() && refused.is_empty() {
                                    return false;
                                }
                                weak.update(cx, |this, cx| this.attach(images, refused, cx)).ok();
                                true
                            }
                        })),
                ),
            )
            .child(
                h_flex()
                    .px_3()
                    .pb_2()
                    .gap_3()
                    .text_xs()
                    .text_color(muted)
                    .child(status_icon)
                    .child(div().flex_1().min_w_0().truncate().child(status))
                    .when(total.input_tokens + total.output_tokens > 0, |d| d.child(div().flex_none().child(usage_line(&total))))
                    .when(s.state.is_active() && !s.stopping, |d| {
                        d.child(
                            Button::new("composer-interrupt")
                                .xsmall()
                                .ghost()
                                .icon(X::CircleStop)
                                .label("Interrupt")
                                .on_click(cx.listener(|this, _, _, cx| this.interrupt(cx))),
                        )
                    })
                    .child(
                        Button::new("send")
                            .xsmall()
                            .primary()
                            .icon(X::Send)
                            .label("Send")
                            .disabled(blocked)
                            .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                    ),
            )
            .into_any_element()
    }
}

impl SessionView {
    /// `--scroll-test` on a session view: once the history is shown, scroll from the top to the
    /// end and print the frame intervals (stdout and `DRIVER_PROBE_OUT`), then quit.
    fn scroll_test_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.probe.as_mut() else { return };
        window.request_animation_frame();
        if self.loading {
            return;
        }
        let now = std::time::Instant::now();
        let loaded = *t.loaded.get_or_insert(now);
        if t.load_ms.is_none() {
            t.load_ms = Some(now.duration_since(t.created).as_secs_f32() * 1000.);
        }
        if now.duration_since(loaded).as_millis() < 1500 {
            return; // let the window settle at the tail first
        }
        let rows = self.transcript.rows().len();
        if !t.started {
            t.started = true;
            t.ix = 0;
            self.scroller.update(cx, |s, cx| {
                s.scroll_to_item(0, cx);
            });
            return;
        }
        if let Some(last) = t.last {
            let ms = now.duration_since(last).as_secs_f32() * 1000.;
            if t.fine.len() < PROBE_FINE_FRAMES { t.fine.push(ms) } else { t.jumps.push(ms) }
        }
        t.last = Some(now);
        if t.ix + 1 >= rows {
            let stats = |v: &[f32]| {
                let mut f = v.to_vec();
                f.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let n = f.len().max(1);
                let pct = |p: f32| f.get(((n as f32 - 1.) * p) as usize).copied().unwrap_or(0.);
                let avg = f.iter().sum::<f32>() / n as f32;
                let slow = f.iter().filter(|&&x| x > 33.4).count();
                format!("frames={} avg_ms={avg:.2} p50_ms={:.2} p95_ms={:.2} max_ms={:.2} over_33ms={slow}", f.len(), pct(0.5), pct(0.95), f.last().copied().unwrap_or(0.))
            };
            let line = format!(
                "transcript_test rows={rows} nodes={} load_ms={:.0} build_ms={:.1} | row_by_row: {} | jumps: {}",
                self.transcript.node_count(),
                t.load_ms.unwrap_or(0.),
                t.build_ms,
                stats(&t.fine),
                stats(&t.jumps)
            );
            println!("{line}");
            if let Ok(p) = std::env::var("DRIVER_PROBE_OUT") {
                let _ = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .and_then(|mut file| std::io::Write::write_all(&mut file, format!("{line}\n").as_bytes()));
            }
            self.probe = None;
            window.on_next_frame(|_, cx| cx.quit());
            return;
        }
        // Row by row first (like a wheel), then jumps covering the rest in about 600 frames.
        let step = if t.fine.len() < PROBE_FINE_FRAMES { 1 } else { rows.div_ceil(600).max(1) };
        t.ix = (t.ix + step).min(rows - 1);
        let ix = t.ix;
        self.scroller.update(cx, |s, cx| {
            s.scroll_to_item(ix, cx);
        });
    }
}

impl Render for SessionView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.scroll_test_tick(window, cx);
        self.sync_visibility(cx);
        let store = self.store.read(cx);
        let Some(session) = store.session(&self.session_id).cloned() else {
            return empty_state(IconName::Bot, "Session not found", "It may belong to another project.", cx).into_any_element();
        };
        let changeset = store.changeset_for_session(&session.id).map(|c| c.id.clone());
        let perm = store.permission_for_session(&session.id).map(|(i, p)| (i.clone(), p.clone()));
        let asked = store.question_for_session(&session.id).map(|(_, q)| q.clone());
        let taken = session.state == SessionState::TakenOver;
        self.sync_question(asked, window, cx);
        self.options.update(cx, |o, cx| o.bind(Some(&session), window, cx));
        let question = self.question.as_ref().map(|(f, _)| f.clone());

        let transcript: AnyElement = if let Some(trails) = self.trails.clone().filter(|_| self.show_trails) {
            trails.into_any_element()
        } else if self.loading {
            h_flex().size_full().justify_center().items_center().gap_2().text_sm().text_color(cx.theme().muted_foreground).child(Spinner::new().small()).child("Loading transcript").into_any_element()
        } else {
            MessageScroller::new("transcript", self.scroller.clone(), cx.processor(|this, ix: usize, window, cx| this.render_row(ix, window, cx)))
                .with_row_style(StyleRefinement::default().px(px(20.)).pb(px(0.)))
                .with_bottom_fade(cx.theme().background)
                .into_any_element()
        };

        let main = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(self.render_header(&session, changeset, cx))
            .children(session.goal.as_ref().map(|g| render_goal(g, cx)))
            .children(self.render_cards(&session, cx))
            // The budget matters while the session runs or waits at the limit, not after it ended.
            .children(session.token_gate.filter(|g| session.is_running() || (g.pause && session.state == SessionState::Idle)).map(|g| self.render_token_gate(&session, g, cx)))
            .children(session.usage_limit.as_ref().filter(|_| !session.state.is_final()).map(|u| self.render_usage_limit(&session, u, cx)))
            .children(perm.map(|(i, p)| self.render_permission(&i, &p, cx)))
            .children(question.map(|f| self.render_question(&f, cx)))
            .when(matches!(session.state, SessionState::Failed | SessionState::Interrupted), |d| d.child(self.render_stopped(&session, cx)))
            .child(div().flex_1().min_h_0().child(transcript))
            .child(self.render_composer(&session, cx));

        h_flex()
            .id("session-view")
            .key_context("Session")
            .track_focus(&self.focus)
            .size_full()
            .on_action(cx.listener(|this, _: &FocusPrompt, window, cx| this.prompt.focus_handle(cx).focus(window, cx)))
            .on_action(cx.listener(|this, _: &Interrupt, _, cx| this.interrupt(cx)))
            .on_action(cx.listener(|this, _: &TakeOver, _, cx| this.take_over(cx)))
            .on_action(cx.listener(|this, _: &HandBack, window, cx| this.hand_back(window, cx)))
            .on_action(cx.listener(|this, _: &AcceptItem, _, cx| this.gate_answer(true, cx)))
            .on_action(cx.listener(|this, _: &RejectItem, _, cx| this.gate_answer(false, cx)))
            .on_action(cx.listener(|this, _: &OpenEditor, _, cx| {
                let files = this.brief.as_ref().map(|b| b.files_touched.clone()).unwrap_or_default();
                this.open_editor(files, cx)
            }))
            .on_action(cx.listener(|this, _: &ExpandAll, _, cx| this.set_all_open(true, cx)))
            .on_action(cx.listener(|this, _: &CollapseAll, _, cx| this.set_all_open(false, cx)))
            .child(main)
            .when(taken, |d| match &self.brief {
                Some(b) => d.child(self.render_brief(b, cx)),
                None => d,
            })
            .into_any_element()
    }
}

fn tool_icon(name: &str) -> Icon {
    match name {
        "Bash" => Icon::new(X::Terminal),
        "Read" => Icon::new(IconName::FileText),
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => Icon::new(X::Pencil),
        "Grep" | "Glob" => Icon::new(IconName::Search),
        "Task" | "Agent" => Icon::new(IconName::Bot),
        "WebFetch" | "WebSearch" => Icon::new(IconName::Globe),
        _ => Icon::new(X::Wrench),
    }
}

/// Clips long tool text for inline display.
pub fn clip(text: &str) -> String {
    let total = text.lines().count();
    let mut out: String = text.lines().take(MAX_BLOCK_LINES).collect::<Vec<_>>().join("\n");
    if out.len() > MAX_BLOCK_CHARS {
        let mut cut = MAX_BLOCK_CHARS;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("\n…");
    } else if total > MAX_BLOCK_LINES {
        out.push_str(&format!("\n… {} more lines", total - MAX_BLOCK_LINES));
    }
    out
}

/// The question of a `/btw <question>` message (empty for a bare `/btw`); `None` for any
/// other message.
fn btw_question(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("/btw")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

/// The page of a `Write` / `Edit` of an `.html` file, absolute (relative paths are in the
/// workspace); `None` for any other call.
fn html_preview(name: &str, input: &str, workspace: &std::path::Path) -> Option<std::path::PathBuf> {
    if !matches!(name, "Write" | "Edit" | "MultiEdit") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(input).ok()?;
    let path = std::path::Path::new(v.get("file_path")?.as_str()?);
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if ext != "html" && ext != "htm" {
        return None;
    }
    Some(if path.is_absolute() { path.to_path_buf() } else { workspace.join(path) })
}

#[cfg(test)]
mod tests {
    use super::{btw_question, clip, html_preview};

    #[test]
    fn html_preview_for_written_pages_only() {
        let ws = std::path::Path::new("/w");
        assert_eq!(html_preview("Write", r#"{"file_path": "out/Report.HTML"}"#, ws), Some(ws.join("out/Report.HTML")));
        assert_eq!(html_preview("Edit", r#"{"file_path": "/abs/x.htm"}"#, ws).unwrap(), std::path::Path::new("/abs/x.htm"));
        assert_eq!(html_preview("Read", r#"{"file_path": "x.html"}"#, ws), None);
        assert_eq!(html_preview("Write", r#"{"file_path": "x.md"}"#, ws), None);
        assert_eq!(html_preview("Write", "not json", ws), None);
    }

    #[test]
    fn btw_takes_the_rest_of_the_message() {
        assert_eq!(btw_question("/btw why is the test slow?"), Some("why is the test slow?"));
        assert_eq!(btw_question("/btw\nmulti\nline"), Some("multi\nline"));
        assert_eq!(btw_question("/btw"), Some(""));
        assert_eq!(btw_question("/btwx"), None);
        assert_eq!(btw_question("tell me /btw"), None);
    }

    #[test]
    fn clip_keeps_short_text() {
        assert_eq!(clip("a\nb"), "a\nb");
    }

    #[test]
    fn clip_elides_long_text() {
        let long: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let c = clip(&long);
        assert!(c.ends_with("… 60 more lines"));
        assert_eq!(c.lines().count(), 41);
    }
}

/// The session's goal (`/goal`) under the header: the condition and the backend's status note.
fn render_goal(g: &SessionGoal, cx: &App) -> Div {
    let theme = cx.theme();
    let status = if g.pending {
        Some("sent after this turn".to_string())
    } else {
        g.status.clone()
    };
    h_flex()
        .gap_2()
        .px_5()
        .py_1p5()
        .border_b_1()
        .border_color(theme.border)
        .text_xs()
        .child(Icon::new(X::CircleCheck).xsmall().text_color(theme.muted_foreground))
        .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).child("Goal"))
        .child(div().flex_1().min_w_0().truncate().child(g.condition.clone()))
        .children(status.map(|t| div().flex_none().text_color(theme.muted_foreground).child(t)))
}
