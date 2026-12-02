//! Orchestrator sessions (`tool_scope: plan`): the `plan.*` gateway tools, and the
//! notices that tell an orchestrator what happens in its plan.
//!
//! A step session (one with `parent_session`) reports to its orchestrator through
//! hooks: [`on_state`] when it fails or waits for the user, [`step_turn_ended`] when a
//! turn ends, [`step_stopped`] when the user stopped it and [`step_closed`] when the
//! user merged or discarded its work (the last two once its card has moved, so the news
//! says where the card is). The hooks only queue a [`Notice`]; a task per wake-up delivers the
//! queue as one core message while the orchestrator is idle ([`start`]). Plan edits by
//! the user ([`card_created`], [`card_updated`], [`card_deleted`]) are queued without
//! waking it and go before its next message ([`take_news`], called by
//! [`crate::sessions::send_with`]). A wait for the user does not wake it either: the
//! user answers, not the orchestrator.
//!
//! The project manager ([`crate::manage`]) gets the same news about the sessions it
//! started, plus board news ([`tell_board`]): a card became ready, or a done card let
//! others start.
//!
//! Notices live in memory: a restart loses the ones not delivered yet (`plan.status`
//! still shows where every step stands).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use driver_proto::methods::SessionStartParams;
use driver_proto::{
    Card, CardId, CardState, Changeset, ChangesetId, EventData, MessageOrigin, ProjectId, Session,
    SessionId, SessionStartExtra, SessionState, ToolScope, DEFAULT_PLAN_PARALLEL,
};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::gateway::{handler, CallCtx, Scopes, ToolDef, ToolOutput, ToolRegistry};
use crate::review::flow;
use crate::sessions::{self, SessionEntry, StartOpts};
use crate::untrusted::neutralize;

/// A step's last message in `plan.status` is cut to this many characters.
const SUMMARY_CHARS: usize = 400;

// ------------------------------------------------------------------ notices

/// Queued news for orchestrators, by orchestrator session.
pub struct Notices {
    queue: Mutex<HashMap<SessionId, Vec<Notice>>>,
    kick_tx: mpsc::UnboundedSender<SessionId>,
    kick_rx: Mutex<Option<mpsc::UnboundedReceiver<SessionId>>>,
}

impl Default for Notices {
    fn default() -> Self {
        Notices::new()
    }
}

impl Notices {
    pub fn new() -> Notices {
        let (kick_tx, kick_rx) = mpsc::unbounded_channel();
        Notices {
            queue: Mutex::new(HashMap::new()),
            kick_tx,
            kick_rx: Mutex::new(Some(kick_rx)),
        }
    }

    /// Deliver what waits for orchestrator `orch` if it is idle (its turn ended, or a
    /// step reported something).
    pub fn kick(&self, orch: &SessionId) {
        let _ = self.kick_tx.send(orch.clone());
    }

    fn push(&self, orch: &SessionId, n: Notice) {
        let wake = n.wakes();
        {
            let mut q = self.queue.lock().unwrap();
            merge(q.entry(orch.clone()).or_default(), n);
        }
        if wake {
            self.kick(orch);
        }
    }

    fn clear(&self, orch: &SessionId) {
        self.queue.lock().unwrap().remove(orch);
    }

    /// Take the whole batch; with `need_wake`, only when something in it wakes the
    /// orchestrator.
    fn take(&self, orch: &SessionId, need_wake: bool) -> Vec<Notice> {
        let mut q = self.queue.lock().unwrap();
        match q.get(orch) {
            Some(v) if !v.is_empty() && (!need_wake || v.iter().any(Notice::wakes)) => {
                q.remove(orch).unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    /// A batch that could not be delivered goes back; what was queued meanwhile is newer.
    fn put_back(&self, orch: &SessionId, taken: Vec<Notice>) {
        let mut q = self.queue.lock().unwrap();
        let v = q.entry(orch.clone()).or_default();
        let newer = std::mem::replace(v, taken);
        for n in newer {
            merge(v, n);
        }
    }
}

#[derive(Clone, Debug)]
struct Notice {
    card: CardId,
    title: String,
    what: What,
}

#[derive(Clone, Debug)]
enum What {
    /// News from a step session.
    Step { session: SessionId, news: StepNews },
    /// A plan edit by the user.
    Edit(Edit),
    /// Board news for the project manager; `wake`: it can start something now.
    Board { news: BoardNews, wake: bool },
    /// A look at the board the manager's settings ask for (no card).
    Check { text: String, wake: bool },
}

/// What happened on the board, for the project manager.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BoardNews {
    /// The card became ready: created there, or moved there from the backlog or done.
    Ready,
    /// The card is done, and these ready cards waited only on cards that are done now.
    Done { unblocked: Vec<(CardId, String)> },
}

#[derive(Clone, Debug)]
enum StepNews {
    Queued { changeset: ChangesetId, revision: u32 },
    /// The turn ended and nothing waits for review; why, when there is a reason.
    Idle(Option<String>),
    Failed(Option<String>),
    Waiting(SessionState, Option<String>),
    /// The user stopped it (with what went wrong when its work could not be queued).
    Stopped(Option<String>),
    /// The user merged its changeset.
    Merged(ChangesetId),
    /// The user discarded its changeset.
    Discarded(ChangesetId),
}

#[derive(Clone, Debug, PartialEq)]
enum Edit {
    Added,
    Changed(Vec<&'static str>),
    Removed,
}

impl Notice {
    /// A wait for the user goes with the next news; plan edits go before the next message.
    fn wakes(&self) -> bool {
        match &self.what {
            What::Step { news, .. } => !matches!(news, StepNews::Waiting(..)),
            What::Edit(_) => false,
            What::Board { wake, .. } | What::Check { wake, .. } => *wake,
        }
    }
}

/// Add `n` to a queue: a step's newer news replaces its older one; edits of one card fold
/// into one (added then changed is added, added then removed is nothing); a card's newer
/// board news replaces its older one, a check an older check.
fn merge(v: &mut Vec<Notice>, n: Notice) {
    match &n.what {
        What::Board { wake, .. } => {
            let mut wake = *wake;
            v.retain(|o| match &o.what {
                What::Board { wake: w, .. } if o.card == n.card => {
                    wake |= *w;
                    false
                }
                _ => true,
            });
            let mut n = n;
            if let What::Board { wake: w, .. } = &mut n.what {
                *w = wake;
            }
            v.push(n);
        }
        What::Check { wake, .. } => {
            let mut wake = *wake;
            v.retain(|o| match &o.what {
                What::Check { wake: w, .. } => {
                    wake |= *w;
                    false
                }
                _ => true,
            });
            let mut n = n;
            if let What::Check { wake: w, .. } = &mut n.what {
                *w = wake;
            }
            v.push(n);
        }
        What::Step { session, .. } => {
            v.retain(|o| !matches!(&o.what, What::Step { session: s, .. } if s == session));
            v.push(n);
        }
        What::Edit(e) => {
            let Some(i) = v
                .iter()
                .position(|o| o.card == n.card && matches!(o.what, What::Edit(_)))
            else {
                v.push(n);
                return;
            };
            let old = v.remove(i);
            let What::Edit(prev) = old.what else { return };
            let folded = match (prev, e) {
                (Edit::Added, Edit::Removed) => None,
                (Edit::Added, _) => Some(Edit::Added),
                (Edit::Changed(mut a), Edit::Changed(b)) => {
                    for f in b {
                        if !a.contains(f) {
                            a.push(f);
                        }
                    }
                    Some(Edit::Changed(a))
                }
                (_, e) => Some(e.clone()),
            };
            if let Some(e) = folded {
                v.push(Notice {
                    card: n.card,
                    title: n.title,
                    what: What::Edit(e),
                });
            }
        }
    }
}

/// Queue news for the orchestrator of step `rec`, unless it is gone or final.
fn notify(app: &App, orch: &SessionId, n: Notice) {
    let Ok(o) = app.session(orch) else { return };
    if o.snapshot().state.is_final() {
        return;
    }
    app.plan.push(orch, n);
}

/// State hook ([`SessionEntry::set_state_if`], [`SessionEntry::transition`]); runs with
/// the session's record locked, so it reads only `rec` and other sessions.
pub fn on_state(app: &App, rec: &Session, was_stopping: bool, reason: Option<&str>) {
    if rec.tool_scope.runs_sessions() {
        if rec.state.is_final() {
            app.plan.clear(&rec.id);
        } else if rec.state == SessionState::Idle && !was_stopping {
            app.plan.kick(&rec.id);
        }
        return;
    }
    // A stop is reported by `step_stopped` once it is done; a merge or discard (which
    // finish the session) by `step_closed` once the card moved; a turn's end by
    // `step_turn_ended`, with what it queued.
    if was_stopping {
        return;
    }
    let reason = reason.map(str::to_string);
    let news = match rec.state {
        SessionState::Failed => StepNews::Failed(reason),
        st @ (SessionState::WaitingPermission | SessionState::WaitingAnswer) => {
            StepNews::Waiting(st, reason)
        }
        _ => return,
    };
    tell_step(app, rec, news);
}

/// Queue `news` for the orchestrator of step `rec` (when it is one).
fn tell_step(app: &App, rec: &Session, news: StepNews) {
    let (Some(parent), Some(card)) = (&rec.parent_session, &rec.card_id) else { return };
    let Some(orch) = owner(app, &rec.project_id, parent) else { return };
    notify(
        app,
        &orch,
        Notice {
            card: card.clone(),
            title: rec.title.clone(),
            what: What::Step { session: rec.id.clone(), news },
        },
    );
}

/// Who hears about a session started by `parent`: that orchestrator; for a session a
/// project manager started, the project's open manager (a later one than `parent` when
/// the user stopped and started the manager since). Reads only the unlocked `scope` of
/// `parent`, and the records of managers.
fn owner(app: &App, project: &ProjectId, parent: &SessionId) -> Option<SessionId> {
    let ps = app.session(parent).ok()?;
    if ps.scope.is_manage() {
        crate::manage::open_manager(app, project).map(|m| m.id.clone())
    } else {
        Some(parent.clone())
    }
}

/// Queue board news about `card` for project manager `orch`.
pub(crate) fn tell_board(app: &App, orch: &SessionId, card: &Card, news: BoardNews, wake: bool) {
    notify(
        app,
        orch,
        Notice {
            card: card.id.clone(),
            title: card.title.clone(),
            what: What::Board { news, wake },
        },
    );
}

/// Queue a look at the board for project manager `orch`.
pub(crate) fn tell_check(app: &App, orch: &SessionId, text: String, wake: bool) {
    notify(
        app,
        orch,
        Notice {
            card: CardId::new(""),
            title: String::new(),
            what: What::Check { text, wake },
        },
    );
}

/// Drop board news about `card` queued for `orch`: the manager did it itself.
pub(crate) fn forget_board(app: &App, orch: &SessionId, card: &CardId) {
    let mut q = app.plan.queue.lock().unwrap();
    if let Some(v) = q.get_mut(orch) {
        v.retain(|n| !(matches!(n.what, What::Board { .. }) && &n.card == card));
    }
}

/// A step's turn ended (after an implementer's work was queued, when it was): `cs` is
/// its changeset, `note` why nothing was queued when there is a reason.
pub fn step_turn_ended(
    app: &App,
    s: &SessionEntry,
    cs: Option<&Changeset>,
    note: Option<String>,
) {
    let news = match cs {
        Some(cs) if !cs.state.is_final() => StepNews::Queued {
            changeset: cs.id.clone(),
            revision: cs.revision,
        },
        _ => StepNews::Idle(note),
    };
    tell_step(app, &s.snapshot(), news);
}

/// A stop of a step finished (its work queued, or its card released): told unless the
/// orchestrator asked for it (`plan.stop`, or its own stop). `problem`: why the work
/// could not be queued.
pub fn step_stopped(app: &App, s: &SessionEntry, problem: Option<String>) {
    if s.quiet_stop.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    tell_step(app, &s.snapshot(), StepNews::Stopped(problem));
}

/// The user merged (`merged`) or discarded step `s`'s changeset `cs`; its card has moved.
pub fn step_closed(app: &App, s: &SessionEntry, cs: &Changeset, merged: bool) {
    let news = if merged {
        StepNews::Merged(cs.id.clone())
    } else {
        StepNews::Discarded(cs.id.clone())
    };
    tell_step(app, &s.snapshot(), news);
}

/// Everything queued for orchestrator `s`, as the text of one message; `None` when
/// nothing is queued (or, with `need_wake`, nothing that wakes it).
pub fn take_news(app: &App, s: &SessionEntry, need_wake: bool) -> Option<String> {
    let batch = app.plan.take(&s.id, need_wake);
    if batch.is_empty() {
        return None;
    }
    Some(render(&s.project, s.snapshot().card_id.as_ref(), s.scope.is_manage(), &batch))
}

fn title_of(t: &str) -> String {
    neutralize(&crate::util::one_line(t, 80))
}

fn why(r: &Option<String>) -> String {
    match r {
        Some(r) if !r.trim().is_empty() => format!(": {}", neutralize(&crate::util::one_line(r, 200))),
        _ => String::new(),
    }
}

/// Where a card stands now, for a news line.
fn card_where(p: &ProjectCtx, card: &CardId) -> &'static str {
    match p.board.get(card).map(|c| c.state) {
        Ok(CardState::Backlog) => "in the backlog",
        Ok(CardState::Ready) => "ready",
        Ok(CardState::InProgress) => "in progress",
        Ok(CardState::Review) => "in review",
        Ok(CardState::Done) => "done",
        Err(_) => "deleted",
    }
}

fn render(p: &ProjectCtx, plan: Option<&CardId>, manager: bool, batch: &[Notice]) -> String {
    let mut s = match plan {
        _ if manager => "Agentic Driver: news from the board:\n".to_string(),
        Some(id) => format!("Agentic Driver: news from your plan (card {id}):\n"),
        None => "Agentic Driver: news from your plan:\n".to_string(),
    };
    let cards = if manager { p.board.list().unwrap_or_default() } else { Vec::new() };
    for n in batch {
        let who = format!("{} \"{}\"", n.card, title_of(&n.title));
        let line = match &n.what {
            What::Step { session, news } => match news {
                StepNews::Queued { changeset, revision } => format!(
                    "{who}: its work is queued for review (changeset {changeset}, revision {revision})."
                ),
                StepNews::Idle(None) => format!("{who}: ended its turn; nothing waits for review."),
                StepNews::Idle(note) => format!("{who}: ended its turn{}.", why(note)),
                StepNews::Failed(r) => format!("{who}: session {session} failed{}.", why(r)),
                StepNews::Waiting(st, r) => {
                    let on = if *st == SessionState::WaitingAnswer { "an answer" } else { "a permission" };
                    format!("{who}: waits for the user ({on}){}.", why(r))
                }
                StepNews::Stopped(r) => format!(
                    "{who}: the user stopped session {session}{}; the card is {}.",
                    why(r),
                    card_where(p, &n.card)
                ),
                StepNews::Merged(cs) => format!(
                    "{who}: the user merged its work (changeset {cs}); the card is {}.",
                    card_where(p, &n.card)
                ),
                StepNews::Discarded(cs) => format!(
                    "{who}: the user discarded its work (changeset {cs}); the card is {}.",
                    card_where(p, &n.card)
                ),
            },
            What::Edit(Edit::Added) => format!("the user added step {who}."),
            What::Edit(Edit::Changed(f)) => format!("the user changed step {who}: {}.", f.join(", ")),
            What::Edit(Edit::Removed) => format!("the user removed {who} from the plan."),
            What::Board { news: BoardNews::Ready, .. } => {
                let now = cards.iter().find(|c| c.id == n.card);
                let open: Vec<&str> = now
                    .map(|c| crate::board::blocked_by(&cards, c).into_iter().map(|b| b.id.as_str()).collect())
                    .unwrap_or_default();
                if let Some(c) = now.filter(|c| c.state != CardState::Ready) {
                    format!("{who} became ready; it is {} now.", c.state.as_str())
                } else if open.is_empty() {
                    format!("{who} is ready.")
                } else {
                    format!("{who} is ready but waits on {}.", open.join(", "))
                }
            }
            What::Board { news: BoardNews::Done { unblocked }, .. } => {
                let list: Vec<String> = unblocked
                    .iter()
                    .map(|(id, t)| format!("{id} \"{}\"", title_of(t)))
                    .collect();
                format!("{who} is done; these ready cards can start now: {}.", list.join(", "))
            }
            What::Check { text, .. } => text.clone(),
        };
        s.push_str("- ");
        s.push_str(&line);
        s.push('\n');
    }
    if manager {
        s.push_str("Call manage.status only when this news is not enough to decide what to do next.");
    } else {
        s.push_str("Call plan.status only when this news is not enough to decide what to do next.");
    }
    s
}

/// Start the delivery of queued news (once, at core start).
pub fn start(app: &Arc<App>) {
    let Some(mut rx) = app.plan.kick_rx.lock().unwrap().take() else { return };
    let weak = Arc::downgrade(app);
    let mut stop = app.shutdown_rx();
    tokio::spawn(async move {
        loop {
            let id = tokio::select! {
                id = rx.recv() => match id {
                    Some(id) => id,
                    None => break,
                },
                _ = stop.changed() => break,
            };
            let Some(app) = weak.upgrade() else { break };
            tokio::spawn(async move { deliver(&app, &id).await });
        }
    });
}

async fn deliver(app: &Arc<App>, id: &SessionId) {
    if app.is_shutting_down() {
        return;
    }
    let Ok(s) = app.session(id) else {
        app.plan.clear(id);
        return;
    };
    let rec = s.snapshot();
    if rec.state.is_final() || rec.stopping {
        app.plan.clear(id);
        return;
    }
    if rec.state != SessionState::Idle
        || rec.usage_limit.is_some()
        || rec.token_gate.is_some_and(|g| g.pause)
    {
        return;
    }
    let batch = app.plan.take(id, true);
    if batch.is_empty() {
        return;
    }
    let text = render(&s.project, rec.card_id.as_ref(), s.scope.is_manage(), &batch);
    if let Err(e) = sessions::send_with(app, &s, &text, &[], MessageOrigin::Core).await {
        tracing::warn!("session {id}: plan news not delivered: {e}");
        app.plan.put_back(id, batch);
    }
}

// ------------------------------------------------------------------ plan edits

/// Open orchestrators of card `parent`.
pub(crate) fn orchestrators_of(app: &App, p: &ProjectCtx, parent: &CardId) -> Vec<SessionId> {
    app.sessions_of(Some(&p.id))
        .into_iter()
        .filter(|s| {
            let r = s.snapshot();
            r.tool_scope.is_plan() && r.card_id.as_ref() == Some(parent) && !r.state.is_final()
        })
        .map(|s| s.id.clone())
        .collect()
}

fn tell_edit(app: &App, p: &ProjectCtx, parent: Option<&CardId>, card: &Card, e: Edit) {
    let Some(parent) = parent else { return };
    for o in orchestrators_of(app, p, parent) {
        app.plan.push(
            &o,
            Notice {
                card: card.id.clone(),
                title: card.title.clone(),
                what: What::Edit(e.clone()),
            },
        );
    }
}

/// The user created `card`.
pub fn card_created(app: &App, p: &ProjectCtx, card: &Card) {
    tell_edit(app, p, card.parent.as_ref(), card, Edit::Added);
}

/// The user changed or moved a card.
pub fn card_updated(app: &App, p: &ProjectCtx, before: &Card, after: &Card) {
    if before.parent != after.parent {
        tell_edit(app, p, before.parent.as_ref(), before, Edit::Removed);
        tell_edit(app, p, after.parent.as_ref(), after, Edit::Added);
        return;
    }
    let mut f = Vec::new();
    if before.title != after.title {
        f.push("title");
    }
    if before.description != after.description {
        f.push("description");
    }
    if before.acceptance != after.acceptance {
        f.push("acceptance");
    }
    if before.depends_on != after.depends_on {
        f.push("depends_on");
    }
    if before.model != after.model {
        f.push("model");
    }
    if before.effort != after.effort {
        f.push("effort");
    }
    if before.state != after.state {
        f.push(match after.state {
            CardState::Backlog => "moved to backlog",
            CardState::Ready => "moved to ready",
            CardState::InProgress => "moved to in_progress",
            CardState::Review => "moved to review",
            CardState::Done => "moved to done",
        });
    }
    if !f.is_empty() {
        tell_edit(app, p, after.parent.as_ref(), after, Edit::Changed(f));
    }
}

/// The user deleted `card`.
pub fn card_deleted(app: &App, p: &ProjectCtx, card: &Card) {
    tell_edit(app, p, card.parent.as_ref(), card, Edit::Removed);
}

// ------------------------------------------------------------------ tools

pub const START: &str = "plan.start";
pub const STATUS: &str = "plan.status";
pub const SEND: &str = "plan.send";
pub const STOP: &str = "plan.stop";

fn parse<T: DeserializeOwned>(args: Value) -> CoreResult<T> {
    serde_json::from_value(args)
        .map_err(|e| CoreError::invalid_params(format!("invalid arguments: {e}")))
}

fn schema(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required})
}

/// Register the orchestrator tools (with the builtins, per opened project).
pub fn register_tools(reg: &ToolRegistry) {
    for def in defs() {
        if let Err(e) = reg.register(def) {
            tracing::error!("gateway: plan tool not registered: {e}");
        }
    }
}

fn defs() -> Vec<ToolDef> {
    let plan = || Scopes::Only(vec![ToolScope::Plan]);
    vec![
        ToolDef::new(
            START,
            "Start a session on a step of your card, as if the user pressed Start on it (the card's preset, model and effort). Refused for a card that is not a step of your card, waits on steps not done yet, is in review or done, or already has a session; also when plan_parallel steps already run or the session cap is reached.\nArguments: card_id; prompt (optional: extra instructions for this step, after the card text).",
            schema(
                json!({
                    "card_id": {"type": "string"},
                    "prompt": {"type": "string"}
                }),
                &["card_id"],
            ),
            handler(|cx, a| async move { plan_start(cx, parse(a)?).await }),
        )
        .scopes(plan()),
        ToolDef::new(
            STATUS,
            "Where every step of your plan stands: card state, what it waits on, its session's state, its changeset in review, and the start of its session's last message.",
            schema(json!({}), &[]),
            handler(|cx, _a| async move { plan_status(&cx) }),
        )
        .scopes(plan())
        .read_only(),
        ToolDef::new(
            SEND,
            "Send a message to the idle session of one of your steps (one you started with plan.start).\nArguments: card_id; text.",
            schema(
                json!({
                    "card_id": {"type": "string"},
                    "text": {"type": "string"}
                }),
                &["card_id", "text"],
            ),
            handler(|cx, a| async move { plan_send(cx, parse(a)?).await }),
        )
        .scopes(plan()),
        ToolDef::new(
            STOP,
            "Stop the session of one of your steps (one you started with plan.start). Its work goes to review as with any stop.\nArguments: card_id.",
            schema(json!({"card_id": {"type": "string"}}), &["card_id"]),
            handler(|cx, a| async move { plan_stop(cx, parse(a)?).await }),
        )
        .scopes(plan()),
    ]
}

/// The orchestrator's card.
fn plan_card(cx: &CallCtx) -> CoreResult<CardId> {
    cx.session
        .snapshot()
        .card_id
        .ok_or_else(|| CoreError::invalid_state("this orchestrator has no card"))
}

/// A direct step of the orchestrator's card.
fn step_of<'a>(cards: &'a [Card], plan: &CardId, id: &CardId) -> CoreResult<&'a Card> {
    let card = cards
        .iter()
        .find(|c| &c.id == id)
        .ok_or_else(|| CoreError::not_found(format!("card {id}")))?;
    if card.parent.as_ref() != Some(plan) {
        return Err(CoreError::invalid_params(format!(
            "card {id} is not a step of {plan}; the plan tools work on the steps of your card"
        )));
    }
    Ok(card)
}

/// Sessions this orchestrator started that are not final.
fn my_steps(cx: &CallCtx) -> Vec<Arc<SessionEntry>> {
    cx.app
        .sessions_of(Some(&cx.project.id))
        .into_iter()
        .filter(|s| {
            let r = s.snapshot();
            r.parent_session.as_ref() == Some(&cx.session.id) && !r.state.is_final()
        })
        .collect()
}

/// The open session this orchestrator started on step `card`.
fn step_session(cx: &CallCtx, card: &CardId) -> CoreResult<Arc<SessionEntry>> {
    if let Some(s) = my_steps(cx)
        .into_iter()
        .find(|s| s.snapshot().card_id.as_ref() == Some(card))
    {
        return Ok(s);
    }
    match sessions::other_session_on(&cx.app, &cx.project, &cx.session.id, card) {
        Some(o) => Err(CoreError::forbidden(format!(
            "session {o} on {card} was not started by this plan; the user runs it"
        ))),
        None => Err(CoreError::invalid_state(format!(
            "card {card} has no open session; start one with plan.start"
        ))),
    }
}

fn plan_parallel(p: &ProjectCtx) -> usize {
    p.settings().plan_parallel.unwrap_or(DEFAULT_PLAN_PARALLEL).max(1) as usize
}

/// Steps that count against `plan_parallel`: started by this orchestrator, not final,
/// card in progress (work in review does not count).
fn running(cx: &CallCtx, cards: &[Card]) -> usize {
    my_steps(cx)
        .iter()
        .filter(|s| {
            let r = s.snapshot();
            r.card_id
                .as_ref()
                .and_then(|id| cards.iter().find(|c| &c.id == id))
                .is_some_and(|c| c.state == CardState::InProgress)
        })
        .count()
}

#[derive(Deserialize)]
struct StartArgs {
    #[serde(alias = "id", alias = "card")]
    card_id: CardId,
    #[serde(default)]
    prompt: Option<String>,
}

async fn plan_start(cx: CallCtx, a: StartArgs) -> CoreResult<ToolOutput> {
    let plan = plan_card(&cx)?;
    let p = &cx.project;
    let cards = p.board.list()?;
    let card = step_of(&cards, &plan, &a.card_id)?;
    if matches!(card.state, CardState::Review | CardState::Done) {
        return Err(CoreError::invalid_state(format!(
            "card {} is {}; plan.start starts steps that are not in review or done",
            card.id,
            card.state.as_str()
        )));
    }
    let open: Vec<String> = crate::board::blocked_by(&cards, card)
        .into_iter()
        .map(|b| format!("{} ({})", b.id, b.state.as_str()))
        .collect();
    if !open.is_empty() {
        return Err(CoreError::invalid_state(format!(
            "card {} waits on {}; it can start once they are merged",
            card.id,
            open.join(", ")
        )));
    }
    if let Some(o) = sessions::other_session_on(&cx.app, p, &cx.session.id, &card.id) {
        return Err(CoreError::invalid_state(format!(
            "session {o} already works on card {}",
            card.id
        )));
    }
    let limit = plan_parallel(p);
    let now = running(&cx, &cards);
    if now >= limit {
        return Err(CoreError::invalid_state(format!(
            "{now} steps already run (plan_parallel {limit}); start this one when one of them is in review"
        )));
    }
    let parent_title = cards
        .iter()
        .find(|c| c.id == plan)
        .map(|c| title_of(&c.title))
        .unwrap_or_default();
    let mut prompt = format!(
        "This card is a step of {plan} \"{parent_title}\". An orchestrator session runs that plan and reads your last message when your turn ends: end your work with a short summary of what you did and what is left."
    );
    if let Some(t) = a.prompt.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        prompt.push_str("\n\nFrom the orchestrator:\n");
        prompt.push_str(&neutralize(t));
    }
    let rec = sessions::start_with(
        &cx.app,
        SessionStartParams {
            project_id: p.id.clone(),
            card_id: Some(card.id.clone()),
            backend: None,
            preset: None,
            model: None,
            effort: None,
            advisor_model: None,
            prompt: Some(prompt),
            review_changeset: None,
            goal: None,
        },
        SessionStartExtra::default(),
        StartOpts {
            parent_session: Some(cx.session.id.clone()),
            ..StartOpts::default()
        },
    )
    .await?;
    Ok(ToolOutput::text(format!(
        "Started session {} ({}) on {} \"{}\". You hear when it queues work for review, ends a turn, fails or finishes; end your turn meanwhile.",
        rec.id,
        rec.preset.as_str(),
        card.id,
        title_of(&card.title)
    )))
}

/// The start of `text` on one line, cut to `max` characters.
fn summary(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

fn plan_status(cx: &CallCtx) -> CoreResult<ToolOutput> {
    let plan = plan_card(cx)?;
    let p = &cx.project;
    let cards = p.board.list()?;
    let kids = crate::board::children(&cards, &plan);
    if kids.is_empty() {
        return Ok(ToolOutput::text(format!(
            "Card {plan} has no steps yet: create them with board.create (parent defaults to your card)."
        )));
    }
    let sessions = cx.app.sessions_of(Some(&p.id));
    let done = kids.iter().filter(|c| c.state == CardState::Done).count();
    let mut s = format!(
        "Plan of {plan}: {done}/{} done; {} of {} running.\n",
        kids.len(),
        running(cx, &cards),
        plan_parallel(p)
    );
    for c in crate::board::plan_order(&kids) {
        s.push_str(&format!("{} [{}] \"{}\"", c.id, c.state.as_str(), title_of(&c.title)));
        let open: Vec<&str> = crate::board::blocked_by(&cards, c)
            .into_iter()
            .map(|b| b.id.as_str())
            .collect();
        if !open.is_empty() && c.state != CardState::Done {
            s.push_str(&format!(" waits on: {}", open.join(",")));
        }
        let Some(sid) = c.sessions.last() else {
            s.push_str(" no session yet\n");
            continue;
        };
        let rec = sessions.iter().find(|x| &x.id == sid).map(|x| x.snapshot());
        match &rec {
            Some(r) => {
                s.push_str(&format!(" session {sid} ({}, {}", r.state.as_str(), r.preset.as_str()));
                if r.parent_session.as_ref() != Some(&cx.session.id) {
                    s.push_str(", not yours");
                }
                s.push(')');
                if let Some(cs) = r.changeset_id.as_ref().and_then(|id| flow::get(p, id).ok()) {
                    s.push_str(&format!(
                        " changeset {} ({}, revision {}",
                        cs.id,
                        cs.state.as_str(),
                        cs.revision
                    ));
                    // Whether it merges says nothing once it is merged or discarded.
                    if !cs.state.is_final() {
                        s.push_str(&format!(", {}", mergeable_str(cs.mergeable)));
                    }
                    s.push(')');
                }
            }
            None => s.push_str(&format!(" session {sid}")),
        }
        if let Ok(Some(EventData::AssistantText { text, .. })) =
            p.store.last_of_kind(sid, "assistant_text")
        {
            s.push_str(&format!(
                "\n  last message: {}",
                neutralize(&summary(&text, SUMMARY_CHARS))
            ));
        }
        s.push('\n');
    }
    Ok(ToolOutput::text(s.trim_end().to_string()))
}

fn mergeable_str(m: driver_proto::Mergeability) -> &'static str {
    match m {
        driver_proto::Mergeability::Unknown => "mergeability unknown",
        driver_proto::Mergeability::Clean => "merges cleanly",
        driver_proto::Mergeability::Conflicts => "has conflicts",
    }
}

#[derive(Deserialize)]
struct SendArgs {
    #[serde(alias = "id", alias = "card")]
    card_id: CardId,
    text: String,
}

async fn plan_send(cx: CallCtx, a: SendArgs) -> CoreResult<ToolOutput> {
    let plan = plan_card(&cx)?;
    let cards = cx.project.board.list()?;
    step_of(&cards, &plan, &a.card_id)?;
    if a.text.trim().is_empty() {
        return Err(CoreError::invalid_params("text is empty"));
    }
    let step = step_session(&cx, &a.card_id)?;
    let rec = step.snapshot();
    if rec.state != SessionState::Idle || rec.stopping {
        return Err(CoreError::invalid_state(format!(
            "session {} is {}; message it when it is idle (you hear when its turn ends)",
            step.id,
            if rec.stopping { "stopping" } else { rec.state.as_str() }
        )));
    }
    let text = format!("From the orchestrator:\n{}", neutralize(a.text.trim()));
    sessions::send_with(&cx.app, &step, &text, &[], MessageOrigin::Orchestrator).await?;
    Ok(ToolOutput::text(format!(
        "Sent to session {} on {}. You hear when its turn ends.",
        step.id, a.card_id
    )))
}

#[derive(Deserialize)]
struct StopArgs {
    #[serde(alias = "id", alias = "card")]
    card_id: CardId,
}

async fn plan_stop(cx: CallCtx, a: StopArgs) -> CoreResult<ToolOutput> {
    let plan = plan_card(&cx)?;
    let cards = cx.project.board.list()?;
    step_of(&cards, &plan, &a.card_id)?;
    let step = step_session(&cx, &a.card_id)?;
    if step.snapshot().stopping {
        return Ok(ToolOutput::text(format!("Session {} is already stopping.", step.id)));
    }
    sessions::stop_for_orchestrator(&cx.app, &step).await?;
    Ok(ToolOutput::text(format!(
        "Stopping session {} on {}; its work goes to review.",
        step.id, a.card_id
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(card: &str, session: &str, news: StepNews) -> Notice {
        Notice {
            card: CardId::new(card),
            title: card.to_string(),
            what: What::Step { session: SessionId::new(session), news },
        }
    }

    fn edit(card: &str, e: Edit) -> Notice {
        Notice {
            card: CardId::new(card),
            title: card.to_string(),
            what: What::Edit(e),
        }
    }

    #[test]
    fn newer_step_news_replaces_older() {
        let mut v = Vec::new();
        merge(&mut v, step("c-1", "s-1", StepNews::Waiting(SessionState::WaitingPermission, None)));
        merge(&mut v, step("c-2", "s-2", StepNews::Idle(None)));
        merge(&mut v, step("c-1", "s-1", StepNews::Failed(Some("boom".into()))));
        assert_eq!(v.len(), 2);
        assert!(matches!(&v[1].what, What::Step { news: StepNews::Failed(_), .. }));
        // A new session on the same card is separate news.
        merge(&mut v, step("c-1", "s-3", StepNews::Idle(None)));
        assert_eq!(v.len(), 3);
    }

    #[test]
    fn edits_of_one_card_fold() {
        let mut v = Vec::new();
        merge(&mut v, edit("c-1", Edit::Changed(vec!["title"])));
        merge(&mut v, edit("c-1", Edit::Changed(vec!["depends_on", "title"])));
        assert_eq!(v.len(), 1);
        assert!(matches!(&v[0].what, What::Edit(Edit::Changed(f)) if f == &vec!["title", "depends_on"]));
        merge(&mut v, edit("c-2", Edit::Added));
        merge(&mut v, edit("c-2", Edit::Changed(vec!["model"])));
        assert!(matches!(&v[1].what, What::Edit(Edit::Added)));
        merge(&mut v, edit("c-2", Edit::Removed));
        assert_eq!(v.len(), 1);
        merge(&mut v, edit("c-1", Edit::Removed));
        assert!(matches!(&v[0].what, What::Edit(Edit::Removed)));
    }

    #[test]
    fn waits_and_edits_do_not_wake() {
        assert!(!step("c-1", "s-1", StepNews::Waiting(SessionState::WaitingAnswer, None)).wakes());
        assert!(!edit("c-1", Edit::Added).wakes());
        assert!(step("c-1", "s-1", StepNews::Idle(None)).wakes());
        let n = Notices::new();
        let o = SessionId::new("s-o");
        n.push(&o, edit("c-1", Edit::Added));
        assert!(n.take(&o, true).is_empty());
        n.push(&o, step("c-2", "s-2", StepNews::Stopped(None)));
        assert_eq!(n.take(&o, true).len(), 2);
        assert!(n.take(&o, false).is_empty());
    }

    #[test]
    fn put_back_keeps_newer_news() {
        let n = Notices::new();
        let o = SessionId::new("s-o");
        n.push(&o, step("c-1", "s-1", StepNews::Idle(None)));
        let batch = n.take(&o, true);
        n.push(&o, step("c-1", "s-1", StepNews::Failed(None)));
        n.put_back(&o, batch);
        let v = n.take(&o, false);
        assert_eq!(v.len(), 1);
        assert!(matches!(&v[0].what, What::Step { news: StepNews::Failed(_), .. }));
    }

    /// Board news for the project manager: a card's newer news replaces its older one,
    /// checks fold, and either wakes when any of the folded ones did.
    #[test]
    fn board_news_folds_and_keeps_the_wake() {
        let board = |card: &str, news: BoardNews, wake: bool| Notice {
            card: CardId::new(card),
            title: "T".into(),
            what: What::Board { news, wake },
        };
        let check = |wake: bool| Notice {
            card: CardId::new(""),
            title: String::new(),
            what: What::Check { text: "look".into(), wake },
        };
        let n = Notices::new();
        let o = SessionId::new("s-m");
        n.push(&o, board("c-1", BoardNews::Ready, false));
        n.push(&o, check(false));
        assert!(n.take(&o, true).is_empty(), "nothing woke");
        n.push(&o, board("c-1", BoardNews::Ready, true));
        n.push(&o, board("c-2", BoardNews::Done { unblocked: vec![] }, false));
        n.push(&o, check(true));
        n.push(&o, check(false));
        let v = n.take(&o, true);
        assert_eq!(v.len(), 3, "{v:?}");
        assert!(v.iter().filter(|x| x.card.as_str() == "c-1").count() == 1);
        assert!(v.iter().any(|x| matches!(x.what, What::Check { wake: true, .. })));
    }

    #[test]
    fn summary_flattens_and_cuts() {
        assert_eq!(summary("Done.\n\n- a\n- b", 100), "Done. - a - b");
        assert_eq!(summary("abcdef", 4), "abc…");
    }
}
