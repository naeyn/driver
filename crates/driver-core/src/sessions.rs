//! Session manager: start (on a card or free-standing), send, interrupt, stop,
//! resume, take over / hand back, handoff brief, restart recovery.
//!
//! A session owns at most one live backend process at a time ("generation"). Each
//! generation has a pump task that appends the adapter's events to the log and
//! derives the session's state from them. Stop / take over / core exit first detach
//! the generation (so its late events no longer change state and its exit is not an
//! error), then shut the process down. Stop and take over reply before that, with
//! `stopping: true`, and finish in a background task that holds `proc_lock`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use driver_proto::methods::{BridgePermissionResult, SessionListParams, SessionStartParams};
use driver_proto::notifications::SessionUpdated;
use driver_proto::{
    Behavior, CardId, CardState, CardsMode, CompiledAgreement, Effort, ErrorCode, EventData, HandoffBrief,
    MessageOrigin, PermissionRule, PlanSource, Preset, Session, SessionId, SessionStartExtra,
    SessionState, TouchedFile, TurnOutcome, Usage, Workspace, WorkspaceKind, GoalReport, SessionGoal,
    ImageRef, ToolScope,
};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::adapter::{AdapterEvent, BackendSession, BridgeSpec, SessionSpec};
use crate::agreement;
use crate::app::{App, ProjectCtx, EXIT_GRACE};
use crate::board;
use crate::diffutil;
use crate::error::{CoreError, CoreResult};
use crate::permissions;
use crate::review::{blocking, flow};
use crate::store::{kind, MAX_LIMIT};
use crate::util;

/// How long take-over waits for an interrupted turn to end.
pub const INTERRUPT_WAIT: Duration = Duration::from_secs(10);
/// Hand-back messages include at most this much diff text.
pub const HANDBACK_DIFF_CHARS: usize = 12_000;

#[derive(Clone)]
struct Live {
    gen: u64,
    handle: Arc<dyn BackendSession>,
    /// Model, effort and advisor model the process was started with: a send after
    /// `session.set_options` changed them restarts an idle process.
    opts: (Option<String>, Option<Effort>, Option<String>),
}

pub struct SessionEntry {
    pub id: SessionId,
    pub project: Arc<ProjectCtx>,
    /// The record's tool scope, which never changes: readable without the record's lock
    /// (a state hook runs with one session's record locked and must not lock others
    /// that may be waiting on it).
    pub scope: ToolScope,
    rec: Mutex<Session>,
    live: Mutex<Option<Live>>,
    gen: AtomicU64,
    compiled: Mutex<CompiledAgreement>,
    rules: Mutex<Vec<PermissionRule>>,
    state_tx: watch::Sender<SessionState>,
    /// Serializes process start / stop. Shared so a background stop can hold it.
    proc_lock: Arc<tokio::sync::Mutex<()>>,
    /// The current process was started with the classifier option: check the mode
    /// its first init reports.
    classifier_check: AtomicBool,
    /// The running turn got a `rejected` rate-limit status: its reset time and window,
    /// read when the turn ends (see [`crate::limits`]).
    pub(crate) limit_hit: Mutex<Option<(driver_proto::Timestamp, Option<String>)>>,
    /// The backend's latest main-conversation message id ([`AdapterEvent::ResumePoint`]),
    /// kept with the turn's checkpoint.
    pub(crate) resume_point: Mutex<Option<String>>,
    /// The running stop came from this session's orchestrator (`plan.stop`, or the
    /// orchestrator itself stopping): it is not told about it. Set by every stop.
    pub(crate) quiet_stop: AtomicBool,
}

fn kv_compiled(sid: &SessionId) -> String {
    format!("compiled:{sid}")
}
fn kv_rules(sid: &SessionId) -> String {
    format!("rules:{sid}")
}
fn kv_takeover(sid: &SessionId) -> String {
    format!("takeover:{sid}")
}
/// Usage the backend reported for the running turn so far (removed when the turn
/// ends); left behind when the core died during a turn.
fn kv_turn_usage(sid: &SessionId) -> String {
    format!("turnusage:{sid}")
}
/// Message `session.resume` sends when called without text: the first prompt that
/// never reached the backend, or [`CONTINUE_PROMPT`] after a cut-off turn. Removed by
/// the next delivered message.
fn kv_pending_prompt(sid: &SessionId) -> String {
    format!("pendingprompt:{sid}")
}
/// Where the next resume continues the conversation ("Edit from here"); kept until the
/// backend reports its init.
pub(crate) fn kv_resume_at(sid: &SessionId) -> String {
    format!("resumeat:{sid}")
}

/// Sent by `session.resume` (without text) when the last turn was cut off.
pub const CONTINUE_PROMPT: &str =
    "Continue where you left off; your previous turn was cut off before it finished.";

/// Commit message for the user's edits during a take-over (committed as the user).
pub const USER_EDITS_MESSAGE: &str = "Manual edits during take over";

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingPrompt {
    text: String,
    origin: MessageOrigin,
    /// Images of a first prompt (stored blobs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    images: Vec<ImageRef>,
}

fn set_pending_prompt(
    s: &SessionEntry,
    text: &str,
    images: &[ImageRef],
    origin: MessageOrigin,
    replace: bool,
) {
    let key = kv_pending_prompt(&s.id);
    if !replace && matches!(s.project.store.kv_get(&key), Ok(Some(_))) {
        return;
    }
    let p = PendingPrompt {
        text: text.to_string(),
        origin,
        images: images.to_vec(),
    };
    if let Ok(j) = serde_json::to_string(&p) {
        if let Err(e) = s.project.store.kv_set(&key, &j) {
            tracing::warn!("session {}: cannot remember the pending prompt: {e}", s.id);
        }
    }
}

fn pending_prompt(s: &SessionEntry) -> Option<PendingPrompt> {
    s.project
        .store
        .kv_get(&kv_pending_prompt(&s.id))
        .ok()
        .flatten()
        .and_then(|j| serde_json::from_str(&j).ok())
}

/// The last turn was cut off with no process left: `session.resume` continues it.
fn mark_cut_off(s: &SessionEntry) {
    set_pending_prompt(s, CONTINUE_PROMPT, &[], MessageOrigin::Core, false);
}

/// A question the agent asked died with its process (core stop or restart): the
/// continue prompt of `session.resume` tells the agent it was never answered. Leaves a
/// first prompt that never reached the backend alone.
pub(crate) fn note_unanswered_question(p: &ProjectCtx, sid: &SessionId, question: &str) {
    let key = kv_pending_prompt(sid);
    let existing: Option<PendingPrompt> = p
        .store
        .kv_get(&key)
        .ok()
        .flatten()
        .and_then(|j| serde_json::from_str(&j).ok());
    if existing
        .as_ref()
        .is_some_and(|e| !e.text.starts_with(CONTINUE_PROMPT))
    {
        return;
    }
    let text = format!(
        "{CONTINUE_PROMPT} Your question to the user ({question}) was never answered: Agentic Driver stopped while it was open. Ask it again if you still need the answer."
    );
    let pp = PendingPrompt {
        text,
        origin: MessageOrigin::Core,
        images: Vec::new(),
    };
    if let Ok(j) = serde_json::to_string(&pp) {
        if let Err(e) = p.store.kv_set(&key, &j) {
            tracing::warn!("session {sid}: cannot remember the continue prompt: {e}");
        }
    }
}

impl SessionEntry {
    fn new(
        project: Arc<ProjectCtx>,
        rec: Session,
        compiled: CompiledAgreement,
        rules: Vec<PermissionRule>,
    ) -> Arc<Self> {
        let (state_tx, _) = watch::channel(rec.state);
        Arc::new(SessionEntry {
            id: rec.id.clone(),
            project,
            scope: rec.tool_scope,
            rec: Mutex::new(rec),
            live: Mutex::new(None),
            gen: AtomicU64::new(0),
            compiled: Mutex::new(compiled),
            rules: Mutex::new(rules),
            state_tx,
            proc_lock: Arc::new(tokio::sync::Mutex::new(())),
            classifier_check: AtomicBool::new(false),
            limit_hit: Mutex::new(None),
            resume_point: Mutex::new(None),
            quiet_stop: AtomicBool::new(false),
        })
    }

    pub fn snapshot(&self) -> Session {
        self.rec.lock().unwrap().clone()
    }

    pub fn compiled(&self) -> CompiledAgreement {
        self.compiled.lock().unwrap().clone()
    }

    pub fn session_rules(&self) -> Vec<PermissionRule> {
        self.rules.lock().unwrap().clone()
    }

    /// "Always allow" for the rest of the session.
    pub fn add_session_rule(&self, r: PermissionRule) {
        let rules = {
            let mut g = self.rules.lock().unwrap();
            if !g.contains(&r) {
                g.push(r);
            }
            g.clone()
        };
        if let Ok(j) = serde_json::to_string(&rules) {
            let _ = self.project.store.kv_set(&kv_rules(&self.id), &j);
        }
    }

    fn set_compiled(&self, c: CompiledAgreement) {
        if let Ok(j) = serde_json::to_string(&c) {
            let _ = self.project.store.kv_set(&kv_compiled(&self.id), &j);
        }
        *self.compiled.lock().unwrap() = c;
    }

    /// Change the record, persist it and publish `session.updated`.
    pub fn update(&self, app: &App, f: impl FnOnce(&mut Session)) -> Session {
        let mut g = self.rec.lock().unwrap();
        f(&mut g);
        self.commit(app, &mut g)
    }

    /// Persist and publish while holding the record lock, so concurrent updates reach
    /// the store and the clients in the order they were made.
    fn commit(&self, app: &App, g: &mut Session) -> Session {
        g.updated = util::now();
        let rec = g.clone();
        if rec.state == SessionState::Finished {
            // A finished session never starts again: its generated MCP config (which
            // holds the bridge secret) and CLI settings are not needed any more.
            let dir = app.paths.session_dir(&self.project.id, self.id.as_str());
            if dir.exists() {
                let _ = std::fs::remove_dir_all(&dir);
            }
            // Nor are its spilled gateway results.
            crate::gateway::remove_spill(app, &self.project, self.id.as_str());
        }
        self.state_tx.send_replace(rec.state);
        if let Err(e) = self
            .project
            .store
            .put(kind::SESSION, self.id.as_str(), &rec)
        {
            tracing::error!("cannot store session {}: {e}", self.id);
        }
        app.bus
            .publish::<SessionUpdated>(Some(&self.project.id), Some(&self.id), &rec);
        rec
    }

    /// Change the state (no-op when unchanged); records `session_state_changed`.
    pub fn set_state(&self, app: &App, to: SessionState, reason: Option<String>) {
        self.set_state_if(app, |_| true, to, reason);
    }

    /// Change the state only when the current state passes `from`; check and change
    /// are atomic. Returns whether the state changed.
    pub fn set_state_if(
        &self,
        app: &App,
        from_ok: impl FnOnce(SessionState) -> bool,
        to: SessionState,
        reason: Option<String>,
    ) -> bool {
        let mut g = self.rec.lock().unwrap();
        let from = g.state;
        if from == to || !from_ok(from) {
            return false;
        }
        app.record(
            &self.project,
            Some(&self.id),
            EventData::SessionStateChanged { from, to, reason: reason.clone() },
        );
        g.state = to;
        if to == SessionState::Running {
            g.error = None;
        }
        let stopping = g.stopping;
        let rec = self.commit(app, &mut g);
        crate::plan::on_state(app, &rec, stopping, reason.as_deref());
        true
    }

    /// Change the state (recording `session_state_changed` when it differs) and other
    /// fields in one commit, so clients see one `session.updated`.
    fn transition(
        &self,
        app: &App,
        to: SessionState,
        reason: Option<String>,
        f: impl FnOnce(&mut Session),
    ) {
        let mut g = self.rec.lock().unwrap();
        let from = g.state;
        let stopping = g.stopping;
        if from != to {
            app.record(
                &self.project,
                Some(&self.id),
                EventData::SessionStateChanged { from, to, reason: reason.clone() },
            );
            g.state = to;
        }
        f(&mut g);
        let rec = self.commit(app, &mut g);
        if from != to {
            crate::plan::on_state(app, &rec, stopping, reason.as_deref());
        }
    }

    fn handle(&self) -> Option<Arc<dyn BackendSession>> {
        self.live.lock().unwrap().as_ref().map(|l| l.handle.clone())
    }

    fn is_current(&self, gen: u64) -> bool {
        self.live
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|l| l.gen == gen)
    }

    fn take_live(&self) -> Option<Live> {
        self.live.lock().unwrap().take()
    }

    fn take_live_if(&self, gen: u64) -> Option<Live> {
        let mut g = self.live.lock().unwrap();
        if g.as_ref().is_some_and(|l| l.gen == gen) {
            g.take()
        } else {
            None
        }
    }

    /// Wait until the session is not busy (or `timeout`).
    pub async fn wait_not_busy(&self, timeout: Duration) -> bool {
        let mut rx = self.state_tx.subscribe();
        let wait = async {
            loop {
                if !rx.borrow_and_update().is_busy() {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::time::timeout(timeout, wait).await.is_ok()
    }
}

// ---------------------------------------------------------------------- start

/// How inbox items name the session: its title, marked when it is a quick chat.
pub fn label(rec: &Session) -> String {
    if rec.tool_scope.is_quick() {
        format!("Quick chat: {}", rec.title)
    } else {
        rec.title.clone()
    }
}

fn system_prompt(p: &ProjectCtx, rec: &Session, c: &CompiledAgreement) -> String {
    let w = &rec.workspace;
    let mut s = String::from("You are running inside Agentic Driver, a desktop app in which a developer supervises coding agents.\n");
    match w.kind {
        WorkspaceKind::Worktree => s.push_str(&format!(
            "Your workspace is a git worktree at {} on branch {} (cut from {}). Work only inside it. Committing, and merging or rebasing onto the base branch when asked to update, is fine; do not switch to other branches, push, fetch or delete the branch. When your turn ends, Agentic Driver commits any uncommitted changes and puts the branch in the user's review queue; you may also commit yourself.\n",
            w.path,
            w.branch.as_deref().unwrap_or("?"),
            w.base_branch.as_deref().unwrap_or("?"),
        )),
        WorkspaceKind::Checkout => s.push_str(&format!(
            "Your workspace is the user's own checkout at {}. Do not commit, stash, reset or switch branches unless the user asks.\n",
            w.path
        )),
    }
    if rec.tool_scope.is_plan() {
        s.push_str(&format!(
            "You are the orchestrator of card {}: its plan is the cards whose parent it is (its steps; board.plan lists them in dependency order). You change no files yourself; sessions on the steps do the work. Start a step's session with plan.start (only a direct step that is not blocked, not in review or done and has no open session; a few run at once), read where every step stands with plan.status, answer or redirect a step's idle session with plan.send, and stop one with plan.stop (its work goes to the user's review). You may add, edit and order steps with board.create (parent defaults to your card), board.update and board.move. Agentic Driver tells you in a message when a step's session queues work for review, ends a turn with nothing for review, fails, finishes or waits for the user, and what the user changed in the plan; until then end your turn instead of polling. The user reviews and merges every step's work: you never review, merge or discard it, and no tool sets a card done. A step that waits on another starts once that one is merged (done). Permission requests and questions from steps go to the user, not to you.\n",
            rec.card_id.as_ref().map_or("?", |c| c.as_str()),
        ));
    }
    if rec.tool_scope.is_manage() {
        s.push_str(&crate::manage::system_prompt(p));
    }
    if rec.tool_scope.is_quick() {
        s.push_str("This is a quick chat:the user asks for small, direct tasks (git, builds, devops, questions about the code). There is no card and no review; answer briefly and do only what is asked. When an idea for further work comes up, you may write it down as cards (board.create; board.update and board.move to refine them; split a larger idea into several cards with depends_on between them), but never implement a card here: it waits on the board for a task session. Tell the user which cards you created.\n");
    }
    s.push_str("Every tool call is checked against the project's working agreement; a denied call comes back with a reason. Do not try to work around a denial. Never write to the .driver/ folder (except .driver/plugins/ when you build a plugin) or to Agentic Driver's app data.\n");
    if rec.tool_scope.is_work() {
        s.push_str(&crate::audit::tools::propose_hint());
        s.push('\n');
    }
    s.push_str("Working agreement:\n");
    for line in &c.summary {
        s.push_str("- ");
        s.push_str(line);
        s.push('\n');
    }
    s
}

/// Core-side options for [`start_with`] (audit and init sessions).
#[derive(Clone, Debug, Default)]
pub struct StartOpts {
    /// Session title instead of the one derived from card or prompt.
    pub title: Option<String>,
    /// Origin of the first message (default: `card` with a card, else `user`).
    pub origin: Option<MessageOrigin>,
    /// Project kv entries written right after the session exists, before its first
    /// message: each key gets `.<session id>` appended.
    pub kv: Vec<(String, String)>,
    /// Images sent with the first message (stored blobs).
    pub images: Vec<ImageRef>,
    /// The orchestrator (`plan.start`) or project manager (`manage.start`) starting this
    /// session: set on the record and in `session_started`. Never from a client.
    pub parent_session: Option<SessionId>,
}

/// `session.start`. `extra` holds the optional fields of the params object that are
/// not in [`SessionStartParams`] (reverse mode, tool scope).
pub async fn start(
    app: &Arc<App>,
    params: SessionStartParams,
    extra: SessionStartExtra,
) -> CoreResult<Session> {
    // Quick chats are made by `quick.send` only (one active chat per project).
    if extra.tool_scope.is_some_and(|t| t.is_quick()) {
        return Err(CoreError::invalid_params(
            "quick chats start with quick.send",
        ));
    }
    if extra.tool_scope.is_some_and(|t| t.is_manage()) {
        return Err(CoreError::invalid_params(
            "the project manager starts with manager.start",
        ));
    }
    start_with(app, params, extra, StartOpts::default()).await
}

/// [`start`] with core-side options. A session whose tool scope is not `work` (audit,
/// init) must run under a read-only preset (advisor or reviewer).
pub async fn start_with(
    app: &Arc<App>,
    params: SessionStartParams,
    extra: SessionStartExtra,
    opts: StartOpts,
) -> CoreResult<Session> {
    if app.is_shutting_down() {
        return Err(CoreError::new(
            ErrorCode::ShuttingDown,
            "the core is shutting down",
        ));
    }
    let p = app.project(&params.project_id)?;
    app.check_agreement(&p);
    let settings = p.settings();
    let agreement_now = p.agreement();
    let card = match &params.card_id {
        Some(id) => Some(p.board.get(id)?),
        None => None,
    };
    let prompt = params.prompt.clone().filter(|t| !t.trim().is_empty());
    if card.is_none()
        && prompt.is_none()
        && params.review_changeset.is_none()
        && opts.images.is_empty()
    {
        return Err(CoreError::invalid_params(
            "a session without a card needs a prompt",
        ));
    }
    let cards = extra.cards;
    if cards.is_some() && (card.is_some() || params.review_changeset.is_some()) {
        return Err(CoreError::invalid_params(
            "cards: \"create\" is for a session started without a card",
        ));
    }
    if cards.is_some() && prompt.is_none() {
        return Err(CoreError::invalid_params(
            "cards: \"create\" needs a prompt",
        ));
    }
    // An orchestrator or project manager is an advisor whatever the card's override or
    // the project's default preset say: it changes no files.
    let plan = extra.tool_scope.is_some_and(|t| t.is_plan());
    let manage = extra.tool_scope.is_some_and(|t| t.is_manage());
    let preset = match (plan || manage, params.preset) {
        (true, p) => p.unwrap_or(Preset::Advisor),
        (false, p) => agreement::session_preset(
            &agreement_now,
            settings.default_preset,
            p,
            card.as_ref().map(|c| &c.id),
        ),
    };
    if plan {
        if card.is_none()
            || cards.is_some()
            || params.review_changeset.is_some()
            || preset != Preset::Advisor
        {
            return Err(CoreError::invalid_params(
                "an orchestrator (tool_scope: plan) is an advisor session on a card",
            ));
        }
        if let Some(c) = &card {
            if let Some(o) = app.sessions_of(Some(&p.id)).into_iter().find(|o| {
                let r = o.snapshot();
                r.tool_scope.is_plan() && r.card_id.as_ref() == Some(&c.id) && !r.state.is_final()
            }) {
                return Err(CoreError::invalid_state(format!(
                    "session {} already runs the plan of {}; stop it first",
                    o.id, c.id
                )));
            }
        }
    }
    if manage {
        if card.is_some()
            || cards.is_some()
            || params.review_changeset.is_some()
            || preset != Preset::Advisor
        {
            return Err(CoreError::invalid_params(
                "the project manager (tool_scope: manage) is an advisor session without a card",
            ));
        }
        if let Some(o) = crate::manage::open_manager(app, &p.id) {
            return Err(CoreError::invalid_state(format!(
                "session {} is already the project manager; stop it first",
                o.id
            )));
        }
    }
    let quick = extra.tool_scope.is_some_and(|t| t.is_quick());
    if quick
        && (card.is_some()
            || cards.is_some()
            || params.review_changeset.is_some()
            || preset != Preset::Pair)
    {
        return Err(CoreError::invalid_params(
            "a quick chat is a pair conversation without a card",
        ));
    }
    if extra.tool_scope.unwrap_or_default().is_audit_like()
        && matches!(preset, Preset::Pair | Preset::Implementer)
    {
        return Err(CoreError::invalid_params(
            "an audit or init session runs read-only: use the advisor preset",
        ));
    }
    let review_cs = match &params.review_changeset {
        Some(cid) => {
            if preset != Preset::Reviewer {
                return Err(CoreError::invalid_params(
                    "review_changeset needs the reviewer preset",
                ));
            }
            let cs = flow::get(&p, cid)?;
            if cs.state.is_final() || cs.worktree.is_none() {
                return Err(CoreError::invalid_state(format!(
                    "changeset {cid} is {}",
                    cs.state.as_str()
                )));
            }
            Some(cs)
        }
        None => None,
    };
    let backend = params
        .backend
        .clone()
        .unwrap_or_else(|| settings.default_backend.clone());
    let adapter = app.adapter(&backend)?;
    if !adapter.info().available {
        // Installed since the core started?
        adapter.probe().await;
    }
    if !adapter.info().available {
        let why = adapter.unavailable_reason();
        tracing::info!(project = %p.id, backend = %backend, "session not started: {why}");
        return Err(CoreError::backend(why));
    }
    // Installed but not usable (Claude Code not logged in): refuse before anything is
    // created, instead of a session whose first turn fails.
    if let Some(why) = adapter.check_ready().await {
        tracing::info!(project = %p.id, backend = %backend, "session not started: {why}");
        return Err(CoreError::backend(why));
    }
    // Quick chats neither count against the cap nor block the checkout.
    let others: Vec<_> = app
        .sessions_of(Some(&p.id))
        .into_iter()
        .filter(|s| !s.snapshot().tool_scope.is_quick())
        .collect();
    if let Some(cap) = settings.session_cap.filter(|_| !quick) {
        let active = others
            .iter()
            .map(|s| s.snapshot())
            .filter(|r| r.live || r.state.is_busy())
            .count();
        if active as u32 >= cap {
            return Err(CoreError::new(
                ErrorCode::SessionCapReached,
                format!("{active} sessions are running; the project's cap is {cap}"),
            ));
        }
    }
    let kind = if review_cs.is_some() {
        WorkspaceKind::Worktree
    } else {
        preset.workspace_kind()
    };
    if kind == WorkspaceKind::Checkout && preset == Preset::Pair && !quick {
        if let Some(o) = others.iter().map(|s| s.snapshot()).find(|r| {
            r.preset == Preset::Pair
                && !r.state.is_final()
                && r.state != SessionState::TakenOver
                && r.workspace.kind == WorkspaceKind::Checkout
        }) {
            return Err(CoreError::new(
                ErrorCode::CheckoutBusy,
                format!(
                    "session {} already pairs in the checkout; stop it first",
                    o.id
                ),
            ));
        }
    }

    let sid = SessionId::new(util::uuid());
    let git = p.git.clone();
    let workspace = match (&review_cs, kind) {
        (Some(cs), _) => Workspace {
            kind: WorkspaceKind::Worktree,
            path: cs.worktree.clone().unwrap_or_default(),
            branch: Some(cs.branch.clone()),
            base_branch: Some(cs.base_branch.clone()),
            base_commit: Some(cs.base_commit.clone()),
        },
        (None, WorkspaceKind::Worktree) => {
            let dir = app.paths.worktree(&p.id, sid.as_str());
            let s = sid.to_string();
            let (branch, nw) = blocking(move || {
                let branch = git.current_branch()?.ok_or_else(|| {
                    CoreError::invalid_state("the checkout has no current branch (detached HEAD); check out a branch first")
                })?;
                if !git.has_commits()? {
                    return Err(CoreError::invalid_state(
                        "the repository has no commits yet; commit once before starting a session in a worktree",
                    ));
                }
                let nw = git.create_worktree(&s, &branch, &dir)?;
                Ok((branch, nw))
            })
            .await?;
            Workspace {
                kind: WorkspaceKind::Worktree,
                path: util::slash(&nw.path),
                branch: Some(nw.branch),
                base_branch: Some(branch),
                base_commit: Some(nw.base_commit),
            }
        }
        (None, WorkspaceKind::Checkout) => {
            let (branch, head) = blocking(move || {
                let b = git.current_branch()?;
                let h = match &b {
                    Some(b) => git.branch_tip(b)?,
                    None => None,
                };
                Ok((b, h))
            })
            .await?;
            Workspace {
                kind: WorkspaceKind::Checkout,
                path: util::slash(&p.root),
                branch: None,
                base_branch: branch,
                base_commit: head,
            }
        }
    };
    let compiled = agreement::compile(
        &agreement_now,
        Some(preset),
        card.as_ref().map(|c| &c.id),
        Some(kind),
    );
    let title = match (&opts.title, &card, &review_cs, &prompt) {
        (Some(t), _, _, _) => t.clone(),
        (None, Some(c), _, _) => c.title.clone(),
        (None, None, Some(cs), _) => format!("Review: {}", cs.title),
        (None, None, None, Some(t)) => util::one_line(t, 80),
        // A first message of images only.
        _ if !opts.images.is_empty() => "Image".into(),
        _ => "Session".into(),
    };
    // The classifier option: Pair and Implementer work sessions only. Advisor,
    // reviewer, audit and init sessions keep their rule-based modes.
    let tool_scope = extra.tool_scope.unwrap_or_default();
    let permission_classifier = extra
        .permission_classifier
        .unwrap_or(settings.permission_classifier)
        && matches!(preset, Preset::Pair | Preset::Implementer)
        && (tool_scope.is_work() || tool_scope.is_quick())
        && review_cs.is_none();
    let now = util::now();
    let rec = Session {
        id: sid.clone(),
        project_id: p.id.clone(),
        card_id: card.as_ref().map(|c| c.id.clone()),
        also_card_ids: Vec::new(),
        title,
        backend: backend.clone(),
        preset,
        // The session's own choice, then the card's, then the project's.
        model: params
            .model
            .clone()
            .or_else(|| card.as_ref().and_then(|c| c.model.clone()))
            .or_else(|| settings.default_model.clone()),
        effort: params
            .effort
            .or_else(|| card.as_ref().and_then(|c| c.effort))
            .or(settings.default_effort),
        advisor_model: params
            .advisor_model
            .clone()
            .or_else(|| settings.default_advisor_model.clone())
            .filter(|a| !a.trim().is_empty()),
        state: SessionState::Starting,
        live: false,
        workspace: workspace.clone(),
        backend_session_id: None,
        changeset_id: None,
        usage: Default::default(),
        reported_model: None,
        background_tasks: 0,
        stalled_until: None,
        error: None,
        created: now.clone(),
        updated: now,
        stopping: false,
        tool_scope,
        cards,
        token_gate: None,
        permission_classifier,
        archived: false,
        usage_limit: None,
        // Sent after the first turn, so the agent reads the task before the goal.
        goal: params
            .goal
            .as_deref()
            // One line: the backend takes the rest of the command line. Acceptance notes
            // may be an agent's: no hidden characters, no `$` or `@` expansion.
            .map(|g| crate::untrusted::neutralize(&g.split_whitespace().collect::<Vec<_>>().join(" ")))
            .filter(|g| !g.is_empty())
            .map(|condition| SessionGoal {
                condition,
                pending: true,
                ..SessionGoal::default()
            }),
        parent_session: opts.parent_session.clone(),
    };
    let s = SessionEntry::new(p.clone(), rec.clone(), compiled.clone(), Vec::new());
    s.set_compiled(compiled);
    app.add_session(s.clone());
    for (k, v) in &opts.kv {
        if let Err(e) = p.store.kv_set(&format!("{k}.{sid}"), v) {
            tracing::warn!("session {sid}: cannot store {k}: {e}");
        }
    }
    app.record(
        &p,
        Some(&sid),
        EventData::SessionStarted {
            backend,
            preset,
            model: rec.model.clone(),
            effort: rec.effort,
            advisor_model: rec.advisor_model.clone(),
            card_id: rec.card_id.clone(),
            workspace,
            tool_scope: rec.tool_scope,
            parent_session: rec.parent_session.clone(),
        },
    );
    s.update(app, |_| {});
    if let Some(c) = &card {
        {
            let _g = p.board_lock.lock().unwrap();
            if let Ok(c) = p.board.add_session(&c.id, &sid) {
                app.publish_card(&p, &c);
            }
        }
        if preset != Preset::Reviewer {
            app.move_card_quiet(&p, Some(&c.id), CardState::InProgress, "session started");
        }
    }
    tracing::info!(
        session = %sid,
        project = %p.id,
        card = ?rec.card_id.as_ref().map(|c| c.to_string()),
        preset = ?preset,
        backend = %rec.backend,
        model = ?rec.model,
        effort = ?rec.effort,
        advisor_model = ?rec.advisor_model,
        workspace = %rec.workspace.path,
        "session started"
    );

    let mut first = String::new();
    if kind == WorkspaceKind::Worktree && review_cs.is_none() {
        if let Some(note) = run_worktree_setup(app, &s, &settings).await {
            first.push_str(&note);
            first.push('\n');
        }
    }
    if let Some(c) = &card {
        if plan {
            first.push_str(&format!(
                "Run the plan of card {}: read it with board.plan, start the steps that can start with plan.start, then end your turn until news arrives. If the card has no steps yet, split it into steps first (board.create, with depends_on where one step needs another's work).\n\n",
                c.id
            ));
        }
        first.push_str(&board::card_prompt(c));
    }
    if let Some(cs) = &review_cs {
        first.push_str(&format!(
            "Review the changes on branch {} against {} (changeset {}, revision {}). Report problems with file and line; do not edit files.\n",
            cs.branch, cs.base_branch, cs.id, cs.revision
        ));
    }
    if cards == Some(CardsMode::Create) {
        // Blocked ready cards are only counted: they wait on cards not done yet.
        let all = p.board.list().unwrap_or_default();
        let (mut ready, blocked): (Vec<_>, Vec<_>) = all
            .iter()
            .filter(|c| {
                c.state == CardState::Ready && other_session_on(app, &p, &sid, &c.id).is_none()
            })
            .cloned()
            .partition(|c| crate::board::blocked_by(&all, c).is_empty());
        ready.sort_by(crate::board::board_order);
        first.push_str(&crate::gateway::reverse_mode_instruction(
            &ready,
            blocked.len(),
        ));
        first.push('\n');
        // For the fallback card when the agent creates none in its first turn.
        crate::gateway::builtins::remember_reverse_prompt(
            &p,
            &sid,
            prompt.as_deref().unwrap_or_default(),
        );
    }
    if let Some(t) = &prompt {
        if !first.is_empty() {
            first.push('\n');
        }
        first.push_str(t);
    }
    let origin = match (opts.origin, &card) {
        (Some(o), _) => o,
        (None, Some(_)) => MessageOrigin::Card,
        (None, None) => MessageOrigin::User,
    };
    // Kept until it reaches the backend, so a resume after a failed start sends it.
    set_pending_prompt(&s, &first, &opts.images, origin, true);

    {
        let _g = s.proc_lock.lock().await;
        if let Err(e) = spawn(app, &s, None).await {
            fail(app, &s, &format!("could not start the backend: {e}"));
            if kind == WorkspaceKind::Worktree && review_cs.is_none() {
                let git = p.git.clone();
                let sid = sid.to_string();
                let target = s.snapshot().workspace.base_branch.unwrap_or_default();
                let _ = blocking(move || git.remove_session(&sid, &target, false)).await;
            }
            return Err(e);
        }
    }
    send_with(app, &s, &first, &opts.images, origin).await
}

/// `task_id` of the worktree setup's task events.
pub const WORKTREE_SETUP_TASK: &str = "worktree-setup";

/// Run the project's `worktree_setup` command in a new session's worktree (recorded as
/// a task, kind `setup`). Returns the line for the agent's first prompt: what ran, and
/// the output tail when it failed. `None` when no command is set.
async fn run_worktree_setup(
    app: &App,
    s: &SessionEntry,
    settings: &driver_proto::ProjectSettings,
) -> Option<String> {
    let command = settings.worktree_setup.as_deref().map(str::trim).filter(|c| !c.is_empty())?.to_string();
    let p = &s.project;
    let secs = settings
        .worktree_setup_timeout_secs
        .unwrap_or(driver_proto::project::DEFAULT_WORKTREE_SETUP_TIMEOUT_SECS)
        .clamp(1, driver_audit::checks::MAX_TIMEOUT_SECS);
    let dir = PathBuf::from(&s.snapshot().workspace.path);
    app.record(
        p,
        Some(&s.id),
        EventData::TaskStarted {
            task_id: WORKTREE_SETUP_TASK.into(),
            tool_use_id: None,
            description: command.clone(),
            kind: Some("setup".into()),
            background: false,
        },
    );
    let c = command.clone();
    let r = blocking(move || {
        Ok(driver_audit::checks::run_command(
            "worktree setup",
            &c,
            &dir,
            Duration::from_secs(secs as u64),
            16 * 1024,
        ))
    })
    .await
    .ok()?;
    let ok = r.status == driver_proto::audit::CheckStatus::Passed;
    tracing::info!(session = %s.id, status = ?r.status, ms = r.duration_ms, "worktree setup: {command}");
    app.record(
        p,
        Some(&s.id),
        EventData::TaskFinished {
            task_id: WORKTREE_SETUP_TASK.into(),
            status: match r.status {
                driver_proto::audit::CheckStatus::Passed => "completed",
                driver_proto::audit::CheckStatus::TimedOut => "timed out",
                _ => "failed",
            }
            .into(),
            summary: (!r.message.is_empty()).then(|| r.message.clone()),
        },
    );
    Some(if ok {
        format!("Agentic Driver already ran the project's setup command `{command}` in this worktree.")
    } else {
        let why = match r.exit_code {
            Some(code) => format!("exit code {code}"),
            None => r.message.clone(),
        };
        format!(
            "The project's setup command `{command}` failed in this worktree ({why}). Output tail:\n{}",
            r.message
        )
    })
}

fn fail(app: &App, s: &SessionEntry, error: &str) {
    tracing::warn!(session = %s.id, project = %s.project.id, "session failed: {error}");
    if s.snapshot().state.is_busy() {
        mark_cut_off(s);
    }
    app.record(
        &s.project,
        Some(&s.id),
        EventData::Error {
            message: error.to_string(),
        },
    );
    s.update(app, |r| r.error = Some(error.to_string()));
    s.set_state(app, SessionState::Failed, Some(util::one_line(error, 200)));
    let rec = s.snapshot();
    app.add_inbox_failure(&s.project, &s.id, rec.card_id.as_ref(), error);
    // Nothing runs any more; an implementer's card keeps its place for the failure's
    // review or a resume, a non-implementing session's card goes back to ready.
    if rec.preset != Preset::Implementer {
        release_card(app, s);
    }
}

/// Start (or resume) the backend process. Caller holds `proc_lock`.
async fn spawn(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    resume: Option<String>,
) -> CoreResult<Arc<dyn BackendSession>> {
    let rec = s.snapshot();
    let p = &s.project;
    if !PathBuf::from(&rec.workspace.path).is_dir() {
        return Err(CoreError::invalid_state(format!(
            "the workspace {} no longer exists",
            rec.workspace.path
        )));
    }
    // The agreement may have changed since the last start.
    let compiled = agreement::compile(
        &p.agreement(),
        Some(rec.preset),
        rec.card_id.as_ref(),
        Some(rec.workspace.kind),
    );
    s.set_compiled(compiled.clone());
    let adapter = app.adapter(&rec.backend)?;
    let session_dir = app.paths.session_dir(&p.id, s.id.as_str());
    std::fs::create_dir_all(&session_dir)?;
    let spec = SessionSpec {
        session_id: s.id.clone(),
        project_id: p.id.clone(),
        workspace: PathBuf::from(&rec.workspace.path),
        model: rec.model.clone(),
        effort: rec.effort,
        advisor_model: rec.advisor_model.clone(),
        append_system_prompt: Some(system_prompt(p, &rec, &compiled)),
        compiled,
        bridge: BridgeSpec {
            exe: app.cfg.core_exe.clone(),
            socket: app.cfg.socket.clone(),
            secret: app.auth.register_bridge(&s.id),
        },
        session_dir,
        app_data: app.paths.root.clone(),
        resume: None,
        resume_at: match &resume {
            Some(_) => p.store.kv_get(&kv_resume_at(&s.id)).ok().flatten(),
            None => None,
        },
        inherit_user_mcp: p.settings().inherit_user_mcp,
        permission_classifier: rec.permission_classifier,
        project_root: p.root.clone(),
    };
    let started = match &resume {
        Some(id) => adapter.resume(spec, id).await?,
        None => adapter.start(spec).await?,
    };
    s.classifier_check
        .store(started.classifier, Ordering::SeqCst);
    let gen = s.gen.fetch_add(1, Ordering::SeqCst) + 1;
    tracing::info!(
        session = %s.id,
        project = %p.id,
        backend = %rec.backend,
        pid = ?started.pid,
        resumed = resume.is_some(),
        "backend started"
    );
    let handle: Arc<dyn BackendSession> = Arc::from(started.handle);
    *s.live.lock().unwrap() = Some(Live {
        gen,
        handle: handle.clone(),
        opts: (rec.model.clone(), rec.effort, rec.advisor_model.clone()),
    });
    app.record(
        p,
        Some(&s.id),
        EventData::BackendStarted {
            pid: started.pid,
            resumed: resume.is_some(),
            args: started.args,
        },
    );
    for n in started.notices {
        app.record(p, Some(&s.id), n);
    }
    s.update(app, |r| r.live = true);
    pump(app.clone(), s.clone(), gen, started.events);
    Ok(handle)
}

async fn ensure_live(app: &Arc<App>, s: &Arc<SessionEntry>) -> CoreResult<Arc<dyn BackendSession>> {
    if let Some(h) = s.handle() {
        return Ok(h);
    }
    let _g = s.proc_lock.lock().await;
    if let Some(h) = s.handle() {
        return Ok(h);
    }
    // A stop or take-over may have run while this waited for the lock.
    let rec = s.snapshot();
    if rec.stopping || matches!(rec.state, SessionState::Finished | SessionState::TakenOver) {
        return Err(CoreError::invalid_state(format!(
            "the session is {}",
            if rec.stopping {
                "stopping"
            } else {
                rec.state.as_str()
            }
        )));
    }
    spawn(app, s, rec.backend_session_id).await
}

// ---------------------------------------------------------------------- pump

fn pump(
    app: Arc<App>,
    s: Arc<SessionEntry>,
    gen: u64,
    mut rx: mpsc::UnboundedReceiver<AdapterEvent>,
) {
    tokio::spawn(async move {
        // Usage the backend reported for the running turn so far.
        let mut running: Option<Usage> = None;
        while let Some(ev) = rx.recv().await {
            match ev {
                AdapterEvent::TurnUsage(u) => {
                    if let Ok(j) = serde_json::to_string(&u) {
                        let _ = s.project.store.kv_set(&kv_turn_usage(&s.id), &j);
                    }
                    running = Some(u);
                }
                AdapterEvent::ResumePoint(id) => {
                    *s.resume_point.lock().unwrap() = Some(id);
                }
                AdapterEvent::CommandOutput { command, text } => {
                    if command == "goal" && s.is_current(gen) {
                        on_goal_report(&app, &s, &text);
                    }
                }
                AdapterEvent::Image { media_type, bytes } => {
                    // Before the `ToolResult` that refers to it is recorded.
                    if let Err(e) = app.blobs().put(&media_type, &bytes) {
                        tracing::warn!(session = %s.id, "cannot store a tool result image: {e}");
                    }
                }
                AdapterEvent::Record(mut data) => {
                    if let EventData::TurnEnded {
                        outcome,
                        usage,
                        partial,
                        ..
                    } = &mut data
                    {
                        let _ = s.project.store.kv_delete(&kv_turn_usage(&s.id));
                        // An interrupted turn reports no usage (Claude: zeros with
                        // `aborted_streaming`); keep what the stream showed instead.
                        if let Some(r) = running.take() {
                            if *outcome == TurnOutcome::Interrupted
                                && tokens(usage) == 0
                                && tokens(&r) > 0
                            {
                                *usage = as_partial(r, usage.cost_usd);
                                *partial = true;
                            }
                        }
                    }
                    on_record(&app, &s, gen, data)
                }
                AdapterEvent::PermissionAsked {
                    key,
                    tool_name,
                    input,
                    tool_use_id,
                } => {
                    let (app, s) = (app.clone(), s.clone());
                    tokio::spawn(async move {
                        let d =
                            permissions::request(&app, &s, &tool_name, input.clone(), tool_use_id)
                                .await;
                        let answer = BridgePermissionResult {
                            behavior: d.behavior,
                            message: d.message,
                            updated_input: (d.behavior == Behavior::Allow)
                                .then(|| d.updated_input.unwrap_or(input)),
                        };
                        if let Some(h) = s.handle() {
                            if let Err(e) = h.answer_permission(&key, &answer).await {
                                tracing::warn!("session {}: cannot answer permission: {e}", s.id);
                            }
                        }
                    });
                }
                AdapterEvent::Stderr(line) => tracing::debug!(session = %s.id, "backend: {line}"),
                AdapterEvent::Exited { code, error } => {
                    if let Some(u) = running.take() {
                        record_cut_off_turn(&app, &s, u, "the backend process ended mid-turn");
                    }
                    on_exit(&app, &s, gen, code, error);
                    break;
                }
            }
        }
    });
}

fn tokens(u: &Usage) -> u64 {
    u.input_tokens + u.output_tokens + u.cache_read_tokens + u.cache_creation_tokens
}

/// Running usage of a cut-off turn as a turn's usage: counted under `partial_turns`.
fn as_partial(u: Usage, cost_usd: f64) -> Usage {
    Usage {
        cost_usd,
        turns: 0,
        partial_turns: 1,
        ..u
    }
}

/// Record a turn that ended without the backend's final report (process killed or
/// crashed, core died): `turn_ended` with `partial: true`, `terminal_reason: cut_off`
/// and the usage seen so far, added to the session's totals. Does not change state.
fn record_cut_off_turn(app: &App, s: &SessionEntry, running: Usage, why: &str) {
    let _ = s.project.store.kv_delete(&kv_turn_usage(&s.id));
    let usage = as_partial(running, 0.0);
    tracing::info!(
        session = %s.id,
        input_tokens = usage.input_tokens,
        output_tokens = usage.output_tokens,
        "recorded the partial usage of a cut-off turn ({why})"
    );
    app.record(
        &s.project,
        Some(&s.id),
        EventData::TurnEnded {
            outcome: TurnOutcome::Interrupted,
            result: None,
            usage,
            duration_ms: None,
            stop_reason: None,
            terminal_reason: Some("cut_off".into()),
            denials: 0,
            background_pending: 0,
            error: None,
            partial: true,
            wakeup: false,
        },
    );
    s.update(app, |r| add_usage(&mut r.usage, &usage));
}

/// The backend reported on its goal (`/goal` output): keep it on the session.
fn on_goal_report(app: &Arc<App>, s: &Arc<SessionEntry>, text: &str) {
    let Some(report) = GoalReport::parse(text) else {
        return;
    };
    s.update(app, |r| {
        r.goal = match report {
            GoalReport::Goal(g) => Some(g),
            GoalReport::Cleared => None,
        }
    });
}

/// After a completed turn: send a goal the backend does not have yet (`/goal
/// <condition>`, as a core message). A failed send keeps it pending.
fn send_pending_goal(app: &Arc<App>, s: &Arc<SessionEntry>) {
    let rec = s.snapshot();
    let Some(goal) = rec.goal.filter(|g| g.pending) else {
        return;
    };
    if rec.state != SessionState::Idle || rec.usage_limit.is_some() {
        return;
    }
    s.update(app, |r| {
        if let Some(g) = r.goal.as_mut() {
            g.pending = false;
        }
    });
    let (app, s) = (app.clone(), s.clone());
    tokio::spawn(async move {
        let text = format!("/goal {}", goal.condition);
        if let Err(e) = send(&app, &s, &text, MessageOrigin::Core).await {
            tracing::warn!(session = %s.id, "cannot send the goal: {e}");
            s.update(&app, |r| {
                if let Some(g) = r.goal.as_mut().filter(|g| g.condition == goal.condition) {
                    g.pending = true;
                }
            });
        }
    });
}

fn on_record(app: &Arc<App>, s: &Arc<SessionEntry>, gen: u64, data: EventData) {
    let recorded = app.record(&s.project, Some(&s.id), data.clone());
    if !s.is_current(gen) {
        // A detached process (stop, take-over, close): log only, but count what its
        // last turn cost.
        if let EventData::TurnEnded { usage, .. } = &data {
            s.update(app, |r| add_usage(&mut r.usage, usage));
        }
        return;
    }
    let state = s.snapshot().state;
    let settled = state.is_final() || state == SessionState::TakenOver;
    match data {
        EventData::BackendInit {
            backend_session_id,
            model,
            permission_mode,
            ..
        } => {
            // Started with the classifier option, but the backend runs another mode:
            // say so once per process (asks then reach the inbox as usual).
            if s.classifier_check.swap(false, Ordering::SeqCst)
                && permission_mode.as_deref() != Some("auto")
            {
                app.record(
                    &s.project,
                    Some(&s.id),
                    EventData::ClassifierInactive {
                        reason: format!(
                            "Claude Code reported permission mode {} instead of auto. Asks go to the Inbox as usual.",
                            permission_mode.as_deref().unwrap_or("(none)")
                        ),
                    },
                );
            }
            // A conversation pin ("Edit from here") is used up once the backend runs.
            let _ = s.project.store.kv_delete(&kv_resume_at(&s.id));
            s.update(app, |r| {
                r.backend_session_id = Some(backend_session_id);
                if model.is_some() {
                    r.reported_model = model;
                }
            });
            if !settled && !state.is_busy() {
                s.set_state(app, SessionState::Running, None);
            }
        }
        EventData::TaskStarted {
            background: true, ..
        } => {
            s.update(app, |r| r.background_tasks += 1);
        }
        EventData::TaskFinished { .. } => {
            s.update(app, |r| {
                r.background_tasks = r.background_tasks.saturating_sub(1)
            });
        }
        EventData::RateLimit {
            status,
            resets_at,
            limit_type,
            ..
        } => {
            let stalled = status != "allowed" && status != "allowed_warning";
            // Kept for the end of the turn: whether the limit stopped it.
            *s.limit_hit.lock().unwrap() = match (&*status, &resets_at) {
                ("rejected", Some(at)) => Some((at.clone(), limit_type)),
                _ => None,
            };
            s.update(app, |r| {
                r.stalled_until = if stalled { resets_at } else { None }
            });
        }
        EventData::TurnEnded {
            outcome,
            usage,
            background_pending,
            error,
            result,
            ..
        } => {
            let limit = crate::limits::detect(
                // Kept while the status stays `rejected`: the stream reports changes only.
                s.limit_hit.lock().unwrap().clone(),
                outcome,
                error.as_deref().or(result.as_deref()),
                chrono::Utc::now(),
            );
            s.update(app, |r| {
                add_usage(&mut r.usage, &usage);
                r.stalled_until = None;
                r.error = match outcome {
                    TurnOutcome::Error => error
                        .clone()
                        .or(result.clone())
                        .or(Some("the turn failed".into())),
                    _ => None,
                };
            });
            // Reverse mode: no card after the first turn means the core makes one,
            // before anything is queued for review.
            crate::gateway::builtins::ensure_card(app, s);
            if settled {
                return;
            }
            // The process is live (this is its current generation), so an interrupted
            // turn leaves the session idle: `interrupted` means "cut off, no process".
            let (to, reason) = match outcome {
                TurnOutcome::Completed => (SessionState::Idle, None),
                TurnOutcome::Interrupted => (SessionState::Idle, Some("interrupted".to_string())),
                TurnOutcome::Error => (
                    SessionState::Idle,
                    Some(util::one_line(
                        error.as_deref().unwrap_or("turn failed"),
                        200,
                    )),
                ),
            };
            // What a step's orchestrator hears when this turn ended without queueing.
            let step_note = match outcome {
                _ if limit.is_some() => Some("it stopped at a usage limit".to_string()),
                TurnOutcome::Completed if background_pending > 0 => {
                    Some("its background tasks are still running".to_string())
                }
                TurnOutcome::Completed => None,
                TurnOutcome::Interrupted => Some("its turn was interrupted".to_string()),
                TurnOutcome::Error => reason.as_deref().map(|r| format!("its turn failed: {r}")),
            };
            s.set_state(app, to, reason);
            if let Some((resets_at, limit_type)) = limit {
                crate::limits::stopped(app, s, resets_at, limit_type);
            }
            if outcome == TurnOutcome::Completed {
                send_pending_goal(app, s);
            }
            let rec = s.snapshot();
            if rec.tool_scope.runs_sessions() {
                // An orchestrator's or manager's turn ended: news that came during it
                // goes out now.
                app.plan.kick(&s.id);
            }
            let step = rec.parent_session.is_some();
            if rec.tool_scope.is_audit_like() {
                // Audit / init: token gate, audit bookkeeping.
                crate::audit::on_turn_end(app, s, outcome);
            }
            // Per-turn checkpoint of an implementer worktree ("Edit from here"). Its
            // number counts every `turn_ended` of the session so far, this one included.
            let resume_at = s.resume_point.lock().unwrap().take();
            let checkpoint = match &recorded {
                Some(ev)
                    if rec.preset == Preset::Implementer
                        && rec.workspace.kind == WorkspaceKind::Worktree =>
                {
                    s.project
                        .store
                        .count_kind(&s.id, "turn_ended", ev.seq)
                        .ok()
                        .filter(|n| *n > 0)
                        // Only a completed turn is a clean point to resume the conversation.
                        .map(|n| (n, resume_at.filter(|_| outcome == TurnOutcome::Completed)))
                }
                _ => None,
            };
            if outcome == TurnOutcome::Completed
                && background_pending == 0
                && rec.preset == Preset::Implementer
                && rec.workspace.kind == WorkspaceKind::Worktree
            {
                let (app, s, final_text) = (app.clone(), s.clone(), result.clone());
                tokio::spawn(async move {
                    if let Some((n, at)) = checkpoint {
                        crate::review::checkpoint::take(&app, &s, n, at).await;
                    }
                    match flow::on_turn_end(&app, &s, final_text.as_deref()).await {
                        Ok(cs) if step => crate::plan::step_turn_ended(&app, &s, cs.as_ref(), None),
                        Ok(_) => {}
                        Err(e) => {
                            tracing::warn!("session {}: queueing the changeset failed: {e}", s.id);
                            app.record(
                                &s.project,
                                Some(&s.id),
                                EventData::Error {
                                    message: format!("could not queue the changes for review: {e}"),
                                },
                            );
                            if step {
                                let note = format!(
                                    "its work could not be queued for review: {}",
                                    util::one_line(&e.to_string(), 200)
                                );
                                crate::plan::step_turn_ended(&app, &s, None, Some(note));
                            }
                        }
                    }
                    // A target update (accepted proposal) that waited for this turn.
                    crate::review::propagate::drain_pending(&app, &s).await;
                });
                return;
            }
            if step {
                crate::plan::step_turn_ended(app, s, None, step_note);
            }
            if rec.workspace.kind == WorkspaceKind::Worktree {
                let (app, s) = (app.clone(), s.clone());
                tokio::spawn(async move {
                    if let Some((n, at)) = checkpoint {
                        crate::review::checkpoint::take(&app, &s, n, at).await;
                    }
                    crate::review::propagate::drain_pending(&app, &s).await
                });
            }
        }
        _ => {}
    }
}

fn add_usage(total: &mut Usage, turn: &Usage) {
    total.input_tokens += turn.input_tokens;
    total.output_tokens += turn.output_tokens;
    total.cache_read_tokens += turn.cache_read_tokens;
    total.cache_creation_tokens += turn.cache_creation_tokens;
    total.cost_usd += turn.cost_usd;
    total.turns += turn.turns;
    total.partial_turns += turn.partial_turns;
}

fn on_exit(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    gen: u64,
    code: Option<i32>,
    error: Option<String>,
) {
    if s.take_live_if(gen).is_none() {
        // Stopped, taken over or detached on purpose: the core ended the process, so
        // its exit status (often 1 after a kill) is not an error. The transcript gets
        // a plain `backend_exited`; the status goes to the log only.
        tracing::info!(
            session = %s.id,
            code = ?code,
            "backend ended by the core{}",
            error
                .as_deref()
                .map(|e| format!(": {}", util::one_line(e, 300)))
                .unwrap_or_default()
        );
        app.record(
            &s.project,
            Some(&s.id),
            EventData::BackendExited {
                code: None,
                error: None,
            },
        );
        return;
    }
    if code == Some(0) && error.is_none() {
        tracing::info!(session = %s.id, "backend exited");
    } else {
        tracing::warn!(
            session = %s.id,
            code = ?code,
            "backend exited unexpectedly: {}",
            error.as_deref().unwrap_or("")
        );
    }
    app.record(
        &s.project,
        Some(&s.id),
        EventData::BackendExited {
            code,
            error: error.clone(),
        },
    );
    permissions::cancel_session(app, &s.project, &s.id, "the backend exited");
    s.update(app, |r| {
        r.live = false;
        r.background_tasks = 0;
    });
    let state = s.snapshot().state;
    if state.is_final() || state == SessionState::TakenOver {
        return;
    }
    if code == Some(0) && error.is_none() {
        s.set_state(app, SessionState::Idle, Some("the backend exited".into()));
        // A clean exit can end a turn without `TurnEnded`: queue what it left behind.
        let rec = s.snapshot();
        if rec.preset == Preset::Implementer && rec.workspace.kind == WorkspaceKind::Worktree {
            let (app, s) = (app.clone(), s.clone());
            tokio::spawn(async move {
                if let Err(e) = flow::on_turn_end(&app, &s, None).await {
                    tracing::warn!("session {}: queueing after exit failed: {e}", s.id);
                }
                crate::review::propagate::drain_pending(&app, &s).await;
            });
        }
    } else {
        let msg = error.unwrap_or_else(|| {
            format!(
                "the backend exited with code {}",
                code.map(|c| c.to_string()).unwrap_or("?".into())
            )
        });
        fail(app, s, &msg);
    }
}

// ---------------------------------------------------------------------- control

/// Send a user message (starting or resuming the backend if needed).
pub async fn send(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    text: &str,
    origin: MessageOrigin,
) -> CoreResult<Session> {
    send_with(app, s, text, &[], origin).await
}

/// [`send`] with images, already stored as blobs ([`crate::blobs::Blobs::ingest`]).
pub async fn send_with(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    text: &str,
    images: &[ImageRef],
    origin: MessageOrigin,
) -> CoreResult<Session> {
    if app.is_shutting_down() {
        return Err(CoreError::new(
            ErrorCode::ShuttingDown,
            "the core is shutting down",
        ));
    }
    let rec = s.snapshot();
    match rec.state {
        SessionState::TakenOver => {
            return Err(CoreError::invalid_state(
                "the user has taken over this session; hand it back first",
            ))
        }
        SessionState::Finished => return Err(CoreError::invalid_state("the session has finished")),
        _ => {}
    }
    if rec.stopping {
        return Err(CoreError::invalid_state("the session is stopping"));
    }
    if rec.token_gate.is_some_and(|g| g.pause) {
        return Err(CoreError::invalid_state(
            "the session paused at its token limit; continue it with audit.continue or stop it",
        ));
    }
    if text.trim().is_empty() && images.is_empty() {
        return Err(CoreError::invalid_params("empty message"));
    }
    let blobs = app.blobs();
    let data = images
        .iter()
        .map(|r| blobs.load(r))
        .collect::<CoreResult<Vec<_>>>()?;
    restart_for_options(app, s).await;
    let h = match ensure_live(app, s).await {
        Ok(h) => h,
        Err(e) => {
            if s.snapshot().state == SessionState::Starting {
                fail(app, s, &e.to_string());
            }
            return Err(e);
        }
    };
    // An orchestrator (or the project manager) hears what happened in its plan (on the
    // board) before any other message: the news goes first, as its own core message.
    let mut wire = None;
    if rec.tool_scope.runs_sessions() && origin != MessageOrigin::Core {
        if let Some(news) = crate::plan::take_news(app, s, false) {
            app.record(
                &s.project,
                Some(&s.id),
                EventData::UserMessage {
                    text: news.clone(),
                    origin: MessageOrigin::Core,
                    images: Vec::new(),
                },
            );
            wire = Some(format!("{news}\n\n{text}"));
        }
    }
    app.record(
        &s.project,
        Some(&s.id),
        EventData::UserMessage {
            text: text.to_string(),
            origin,
            images: images.to_vec(),
        },
    );
    let text = wire.as_deref().unwrap_or(text);
    // A new message supersedes a usage-limit stop (and its armed timer).
    crate::limits::clear(app, s);
    // A message sent while the agent waits for an answer or a permission is queued by
    // the backend; the session still waits, so the state stays.
    s.set_state_if(app, |st| !st.is_waiting(), SessionState::Running, None);
    if let Err(e) = h.send(text, &data).await {
        s.set_state(app, SessionState::Idle, Some(format!("send failed: {e}")));
        return Err(e);
    }
    // A delivered message supersedes the first prompt or continue note `resume` kept.
    let _ = s.project.store.kv_delete(&kv_pending_prompt(&s.id));
    Ok(s.snapshot())
}

/// `session.set_options`: change model, effort and/or advisor model (`None`:
/// unchanged, `Some(None)`: the backend's default, no advisor). Applies from the next
/// message (see [`restart_for_options`]).
pub fn set_options(
    app: &App,
    s: &SessionEntry,
    model: Option<Option<String>>,
    effort: Option<Option<Effort>>,
    advisor_model: Option<Option<String>>,
) -> CoreResult<Session> {
    let rec = s.snapshot();
    if rec.state == SessionState::Finished {
        return Err(CoreError::invalid_state("the session has finished"));
    }
    let model = model.map(|m| m.filter(|m| !m.trim().is_empty()));
    let advisor_model = advisor_model.map(|a| a.filter(|a| !a.trim().is_empty()));
    if effort.flatten().is_some() {
        let info = app.adapter(&rec.backend)?.info();
        if !info.capabilities.effort_selection {
            return Err(CoreError::invalid_params(format!(
                "{} has no effort levels",
                info.name
            )));
        }
    }
    if advisor_model.as_ref().is_some_and(Option::is_some) {
        let info = app.adapter(&rec.backend)?.info();
        if !info.capabilities.advisor_selection {
            return Err(CoreError::invalid_params(format!(
                "{} has no advisor tool",
                info.name
            )));
        }
    }
    let changed = model.as_ref().is_some_and(|m| *m != rec.model)
        || effort.is_some_and(|e| e != rec.effort)
        || advisor_model.as_ref().is_some_and(|a| *a != rec.advisor_model);
    if !changed {
        return Ok(rec);
    }
    tracing::info!(session = %s.id, model = ?model, effort = ?effort, advisor_model = ?advisor_model, "session options changed");
    Ok(s.update(app, |r| {
        if let Some(m) = model {
            r.model = m;
        }
        if let Some(e) = effort {
            r.effort = e;
        }
        if let Some(a) = advisor_model {
            r.advisor_model = a;
        }
    }))
}

/// Model, effort and advisor model are command-line flags: when `session.set_options` changed them
/// since the live process started, end that process before the next message so it
/// starts again through the backend's resume with the new flags. Only while nothing
/// runs (a running turn, an open prompt or a background task keep the old process).
async fn restart_for_options(app: &Arc<App>, s: &Arc<SessionEntry>) {
    let _g = s.proc_lock.lock().await;
    let rec = s.snapshot();
    let stale = s
        .live
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|l| l.opts != (rec.model.clone(), rec.effort, rec.advisor_model.clone()));
    if !stale
        || rec.state.is_busy()
        || rec.background_tasks > 0
        || rec.backend_session_id.is_none()
    {
        return;
    }
    let Some(l) = s.take_live() else {
        return;
    };
    tracing::info!(session = %s.id, model = ?rec.model, effort = ?rec.effort, advisor_model = ?rec.advisor_model, "restarting the backend for new options");
    l.handle.shutdown(EXIT_GRACE).await;
    s.update(app, |r| r.live = false);
}

/// End an idle session's process so the next message starts it again through the
/// backend's resume (used by "Edit from here" to apply its conversation pin).
pub(crate) async fn end_idle_process(app: &Arc<App>, s: &Arc<SessionEntry>) {
    let _g = s.proc_lock.lock().await;
    let rec = s.snapshot();
    if rec.state.is_busy() || rec.background_tasks > 0 {
        return;
    }
    let Some(l) = s.take_live() else {
        return;
    };
    tracing::info!(session = %s.id, "restarting the backend to resume at an earlier turn");
    l.handle.shutdown(EXIT_GRACE).await;
    s.update(app, |r| r.live = false);
}

/// End the running turn; the session stays resumable.
pub async fn interrupt(app: &Arc<App>, s: &Arc<SessionEntry>) -> CoreResult<Session> {
    let rec = s.snapshot();
    if let (Some(h), true) = (s.handle(), rec.state.is_busy()) {
        h.interrupt().await?;
        permissions::cancel_session(app, &s.project, &s.id, "interrupted by the user");
    }
    Ok(s.snapshot())
}

/// Shut the process down without changing the session's state (core exit, project
/// close). Busy sessions become `interrupted`.
pub async fn detach(app: &Arc<App>, s: &Arc<SessionEntry>) {
    park(app, s, "the core is stopping", "the core stopped").await;
}

/// [`detach`] with reasons: `why` for cancelled prompts, `state_reason` for a busy
/// session becoming `interrupted`. Also used to archive a quick chat.
pub async fn park(app: &Arc<App>, s: &Arc<SessionEntry>, why: &str, state_reason: &str) {
    let _g = s.proc_lock.lock().await;
    let live = s.take_live();
    // Open questions die with the process; the continue prompt says so.
    crate::questions::cancel_session(app, &s.project, &s.id, why, true);
    permissions::cancel_session(app, &s.project, &s.id, why);
    if let Some(l) = live {
        l.handle.shutdown(EXIT_GRACE).await;
        s.update(app, |r| r.live = false);
    }
    if s.snapshot().state.is_busy() {
        mark_cut_off(s);
        s.set_state(
            app,
            SessionState::Interrupted,
            Some(state_reason.into()),
        );
    }
}

/// Stop the process and set `to` (Finished, or Idle when review work remains).
pub async fn halt(app: &Arc<App>, s: &Arc<SessionEntry>, to: SessionState, reason: &str) {
    let _g = s.proc_lock.lock().await;
    let live = s.take_live();
    permissions::cancel_session(app, &s.project, &s.id, reason);
    if let Some(l) = live {
        l.handle.shutdown(EXIT_GRACE).await;
    }
    s.update(app, |r| {
        r.live = false;
        r.background_tasks = 0;
    });
    s.set_state(app, to, Some(reason.to_string()));
    if to.is_final() {
        crate::gateway::builtins::forget_reverse_prompt(&s.project, &s.id);
    }
    if to == SessionState::Finished {
        crate::audit::session_finished(app, s);
    }
}

/// End a detached process: interrupt a running turn (so the agent stops editing), then
/// close its input and wait up to [`EXIT_GRACE`] before killing it.
async fn end_process(live: Option<Live>, busy: bool) {
    if let Some(l) = live {
        if busy {
            let _ = l.handle.interrupt().await;
        }
        l.handle.shutdown(EXIT_GRACE).await;
    }
}

/// `session.stop`: replies at once with `stopping: true`; the rest runs in the
/// background, each step publishing `session.updated`. The process is ended; then an
/// implementer's captured work is queued for review (the session stays `idle` until
/// the review decides), and a session without work finishes and loses its worktree and
/// branch at once. If queueing fails the session stays `idle` with the error, and the
/// worktree is kept. The last update has `stopping: false`. `card_to`: where the
/// session's cards go when it finishes without work for review (see [`card_destination`]).
/// An orchestrator takes the open sessions it started on its plan's steps with it: they
/// stop the same way (their work goes to review, cards without work back to ready).
/// The project manager does not: the sessions it started keep running, and the next
/// manager hears about them.
pub async fn stop(app: &Arc<App>, s: &Arc<SessionEntry>, card_to: CardState) -> CoreResult<Session> {
    let now = stop_one(app, s, card_to, false).await?;
    if now.tool_scope.is_plan() {
        for step in app.sessions_of(Some(&s.project.id)) {
            let r = step.snapshot();
            if r.parent_session.as_ref() == Some(&s.id) && !r.state.is_final() && !r.stopping {
                if let Err(e) = stop_one(app, &step, CardState::Ready, true).await {
                    tracing::warn!("session {}: cannot stop step session {}: {e}", s.id, step.id);
                }
            }
        }
    }
    Ok(now)
}

/// `plan.stop`: [`stop`] a step's session without telling its orchestrator about it.
pub(crate) async fn stop_for_orchestrator(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
) -> CoreResult<Session> {
    stop_one(app, s, CardState::Ready, true).await
}

async fn stop_one(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    card_to: CardState,
    quiet: bool,
) -> CoreResult<Session> {
    let rec = s.snapshot();
    if rec.state == SessionState::Finished || (rec.stopping && rec.state != SessionState::TakenOver)
    {
        return Ok(rec);
    }
    // Waits only while a backend start (or a take-over) is in progress.
    let guard = s.proc_lock.clone().lock_owned().await;
    let rec = s.snapshot();
    if rec.state == SessionState::Finished {
        return Ok(rec);
    }
    // Detach now: late events of the running turn no longer change the state, and the
    // exit is not reported as an error.
    let live = s.take_live();
    permissions::cancel_session(app, &s.project, &s.id, "stopped by the user");
    s.quiet_stop.store(quiet, Ordering::SeqCst);
    let now = s.update(app, |r| {
        r.stopping = true;
        // A stopped session is not resumed at a usage-limit reset.
        r.usage_limit = None;
        // The next process gets the goal again, after its first completed turn.
        if let Some(g) = r.goal.as_mut() {
            g.pending = true;
        }
    });
    tracing::info!(session = %s.id, state = rec.state.as_str(), "stopping");
    let (app, s) = (app.clone(), s.clone());
    tokio::spawn(async move {
        let _g = guard;
        finish_stop(&app, &s, live, rec, card_to).await;
    });
    Ok(now)
}

async fn finish_stop(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    live: Option<Live>,
    rec: Session,
    card_to: CardState,
) {
    const REASON: &str = "stopped by the user";
    end_process(live, rec.state.is_busy()).await;
    s.update(app, |r| {
        r.live = false;
        r.background_tasks = 0;
    });
    let implementer =
        rec.preset == Preset::Implementer && rec.workspace.kind == WorkspaceKind::Worktree;
    if implementer {
        match flow::on_turn_end(app, s, None).await {
            Ok(Some(cs)) if !cs.state.is_final() => {
                let _ = s.project.store.kv_delete(&kv_pending_prompt(&s.id));
                s.transition(app, SessionState::Idle, Some(REASON.into()), |r| {
                    r.stopping = false
                });
                tracing::info!(session = %s.id, changeset = %cs.id, "stopped; work queued for review");
                crate::plan::step_stopped(app, s, None);
                return;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!("session {}: queueing on stop failed: {e}", s.id);
                let msg = format!("could not queue the changes for review: {e}");
                app.record(
                    &s.project,
                    Some(&s.id),
                    EventData::Error {
                        message: msg.clone(),
                    },
                );
                s.transition(
                    app,
                    SessionState::Idle,
                    Some(util::one_line(&msg, 200)),
                    |r| {
                        r.error = Some(msg.clone());
                        r.stopping = false;
                    },
                );
                crate::plan::step_stopped(app, s, Some(msg));
                return;
            }
        }
        if let Some(target) = rec.workspace.base_branch.as_deref() {
            if card_to == CardState::Done {
                crate::settle::for_session(app, s, "card done").await;
            }
            crate::cleanup::release_session(app, &s.project, &s.id, target).await;
        }
    }
    s.transition(app, SessionState::Finished, Some(REASON.into()), |r| {
        r.stopping = false
    });
    app.auth.forget_bridge(&s.id);
    forget_session_kv(s);
    tracing::info!(session = %s.id, project = %s.project.id, "stopped; finished");
    release_card_to(app, s, card_to);
    crate::plan::step_stopped(app, s, None);
    crate::audit::session_finished(app, s);
}

fn forget_session_kv(s: &SessionEntry) {
    let _ = s.project.store.kv_delete(&kv_pending_prompt(&s.id));
    let _ = s.project.store.kv_delete(&kv_turn_usage(&s.id));
    crate::gateway::builtins::forget_reverse_prompt(&s.project, &s.id);
}

/// A card is `in_progress` only while a session works on it: when its last open
/// session finished (stopped without leaving work for review), it goes back to
/// `ready`. Cards in review, done or elsewhere are left alone.
pub fn release_card(app: &App, s: &SessionEntry) {
    release_card_to(app, s, CardState::Ready);
}

/// [`release_card`] to the column the user chose when stopping the session.
fn release_card_to(app: &App, s: &SessionEntry, to: CardState) {
    let rec = s.snapshot();
    let ids = rec.card_id.iter().chain(rec.also_card_ids.iter());
    for cid in ids {
        release_one(app, s, cid, to);
    }
}

/// Where the user may send a session's cards when it ends without a merge
/// (`session.stop {card_to}`, `review.discard {card_to}`): `ready` (default),
/// `backlog`, or `done` for work settled without anything to merge.
pub fn card_destination(to: Option<CardState>) -> CoreResult<CardState> {
    match to.unwrap_or(CardState::Ready) {
        to @ (CardState::Ready | CardState::Backlog | CardState::Done) => Ok(to),
        other => Err(CoreError::invalid_params(format!(
            "card_to must be ready, backlog or done, not {}",
            other.as_str()
        ))),
    }
}

/// [`release_card`] for the session's current card only (`board.focus` switching
/// away from it; the included cards stay with the session).
pub fn release_main_card(app: &App, s: &SessionEntry) {
    if let Some(cid) = s.snapshot().card_id {
        release_one(app, s, &cid, CardState::Ready);
    }
}

fn release_one(app: &App, s: &SessionEntry, cid: &CardId, to: CardState) {
    let p = &s.project;
    match p.board.get(cid) {
        Ok(c) if c.state == CardState::InProgress => {}
        _ => return,
    }
    if other_session_on(app, p, &s.id, cid).is_none() {
        let reason = if to == CardState::Ready {
            "no session is working on the card"
        } else {
            "session stopped by the user"
        };
        tracing::info!(card = %cid, session = %s.id, to = to.as_str(), "card released: {reason}");
        app.move_card_quiet(p, Some(cid), to, reason);
    }
}

/// Another unfinished session works on the card (as its card or an included one).
pub fn other_session_on(
    app: &App,
    p: &ProjectCtx,
    me: &SessionId,
    id: &CardId,
) -> Option<SessionId> {
    app.sessions_of(Some(&p.id)).into_iter().find_map(|o| {
        let r = o.snapshot();
        let on = r.card_id.as_ref() == Some(id) || r.also_card_ids.contains(id);
        (o.id != *me && on && !r.state.is_final()).then_some(o.id.clone())
    })
}

/// Move a session's card (`main`) and the cards the session also works on
/// (`also_card_ids`) to `to`. An included card that is done, or that another
/// unfinished session works on, stays where it is.
pub fn move_work_cards(
    app: &App,
    p: &ProjectCtx,
    main: Option<&CardId>,
    s: Option<&SessionEntry>,
    to: CardState,
    reason: &str,
) {
    app.move_card_quiet(p, main, to, reason);
    let Some(s) = s else {
        return;
    };
    for id in s.snapshot().also_card_ids {
        if Some(&id) == main {
            continue;
        }
        if !matches!(p.board.get(&id), Ok(c) if c.state != CardState::Done && c.state != to) {
            continue;
        }
        if other_session_on(app, p, &s.id, &id).is_some() {
            continue;
        }
        app.move_card_quiet(p, Some(&id), to, reason);
    }
}

/// The reverse of [`release_card`] on resume: a ready card whose session works again
/// is `in_progress` (reviewers never move cards).
fn reclaim_card(app: &App, s: &SessionEntry) {
    let rec = s.snapshot();
    if rec.preset == Preset::Reviewer {
        return;
    }
    for cid in rec.card_id.iter().chain(rec.also_card_ids.iter()) {
        if matches!(s.project.board.get(cid), Ok(c) if c.state == CardState::Ready) {
            app.move_card_quiet(&s.project, Some(cid), CardState::InProgress, "session resumed");
        }
    }
}

/// `session.resume`: start the backend again (after a restart, a failure or an
/// interrupt), optionally with a message.
pub async fn resume(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    text: Option<String>,
) -> CoreResult<Session> {
    if let Some(t) = text.filter(|t| !t.trim().is_empty()) {
        return resume_with(app, s, &t, MessageOrigin::User).await;
    }
    let rec = check_resumable(app, s).await?;
    // Without text the work continues: the first prompt if it never reached the
    // backend, else a short continue note after a cut-off turn.
    if let Some(p) = pending_prompt(s) {
        tracing::info!(session = %s.id, origin = ?p.origin, "resuming with the pending prompt");
        let r = send_with(app, s, &p.text, &p.images, p.origin).await?;
        resumed(app, s);
        return Ok(r);
    }
    ensure_live(app, s).await?;
    if matches!(
        rec.state,
        SessionState::Failed | SessionState::Starting | SessionState::Interrupted
    ) {
        s.set_state_if(
            app,
            |st| matches!(st, SessionState::Failed | SessionState::Starting | SessionState::Interrupted),
            SessionState::Idle,
            Some("resumed".into()),
        );
    }
    resumed(app, s);
    tracing::info!(session = %s.id, "resumed");
    Ok(s.snapshot())
}

/// `session.resume` with a message (also `review.resolve_conflicts`): the same checks,
/// then the message starts the next turn, starting the backend process again when it
/// is not running.
pub async fn resume_with(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    text: &str,
    origin: MessageOrigin,
) -> CoreResult<Session> {
    resume_with_images(app, s, text, &[], origin).await
}

/// [`resume_with`] with images (stored blobs).
pub async fn resume_with_images(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    text: &str,
    images: &[ImageRef],
    origin: MessageOrigin,
) -> CoreResult<Session> {
    check_resumable(app, s).await?;
    let r = send_with(app, s, text, images, origin).await?;
    resumed(app, s);
    Ok(r)
}

async fn check_resumable(app: &Arc<App>, s: &Arc<SessionEntry>) -> CoreResult<Session> {
    let rec = s.snapshot();
    match rec.state {
        SessionState::TakenOver => {
            return Err(CoreError::invalid_state("hand the session back instead"))
        }
        SessionState::Finished => return Err(CoreError::invalid_state("the session has finished")),
        _ => {}
    }
    if rec.stopping {
        return Err(CoreError::invalid_state("the session is stopping"));
    }
    // Not logged in (any more): say so instead of another failed turn.
    if let Some(why) = app.adapter(&rec.backend)?.check_ready().await {
        tracing::info!(session = %s.id, "session not resumed: {why}");
        return Err(CoreError::backend(why));
    }
    Ok(rec)
}

/// After a resume: a failed-session inbox item is answered, and the card is taken back.
fn resumed(app: &Arc<App>, s: &Arc<SessionEntry>) {
    let sid = s.id.clone();
    crate::inbox::resolve_where(app, &s.project, "resumed", |i| {
        i.kind == driver_proto::InboxKind::SessionFailed && i.session_id.as_ref() == Some(&sid)
    });
    reclaim_card(app, s);
}

fn check_take_over(rec: &Session) -> CoreResult<()> {
    if rec.state == SessionState::TakenOver {
        return Err(CoreError::invalid_state(
            "the session is already taken over",
        ));
    }
    if rec.stopping {
        return Err(CoreError::invalid_state("the session is stopping"));
    }
    if rec.state.is_final() {
        return Err(CoreError::invalid_state(format!(
            "the session is {}",
            rec.state.as_str()
        )));
    }
    Ok(())
}

/// `session.take_over`: replies at once with the handoff brief (built from the log and
/// git, no model call); the session is `taken_over` with `stopping: true`. In the
/// background the turn is interrupted, the process ended and the workspace state
/// remembered for the hand-back; then `stopping` clears. `session.hand_back` waits
/// for that.
pub async fn take_over(app: &Arc<App>, s: &Arc<SessionEntry>) -> CoreResult<HandoffBrief> {
    check_take_over(&s.snapshot())?;
    // Waits only while a backend start is in progress.
    let guard = s.proc_lock.clone().lock_owned().await;
    let rec = s.snapshot();
    check_take_over(&rec)?;
    let live = s.take_live();
    permissions::cancel_session(app, &s.project, &s.id, "the user took over");
    s.transition(
        app,
        SessionState::TakenOver,
        Some("taken over by the user".into()),
        |r| r.stopping = true,
    );
    tracing::info!(session = %s.id, "taken over");
    let (app2, s2) = (app.clone(), s.clone());
    tokio::spawn(async move {
        let _g = guard;
        finish_take_over(&app2, &s2, live, rec.state.is_busy()).await;
    });
    brief(app, s).await
}

async fn finish_take_over(app: &Arc<App>, s: &Arc<SessionEntry>, live: Option<Live>, busy: bool) {
    end_process(live, busy).await;
    let rec = s.snapshot();
    let git = s.project.git.clone();
    let (k, sid) = (rec.workspace.kind, s.id.to_string());
    // In a worktree the agent's work so far is committed first (as the driver), so
    // the user's edits during the take-over can be committed separately as the user.
    let cap = flow::agent_work_message(
        &s.project,
        rec.card_id.as_ref(),
        &rec.title,
        &sid,
    );
    match blocking(move || {
        if k == WorkspaceKind::Worktree && git.has_session_worktree(&sid)? {
            git.capture_with(&sid, &cap)?;
        }
        git.workspace_tree(k, &sid)
    })
    .await
    {
        Ok(tree) => {
            if let Err(e) = s.project.store.kv_set(&kv_takeover(&s.id), &tree) {
                tracing::warn!("session {}: cannot store the take-over state: {e}", s.id);
            }
            app.record(
                &s.project,
                Some(&s.id),
                EventData::TakenOver { snapshot: tree },
            );
        }
        Err(e) => {
            tracing::warn!("session {}: no workspace snapshot at take-over: {e}", s.id);
            app.record(
                &s.project,
                Some(&s.id),
                EventData::Error {
                    message: format!("could not record the workspace state for the hand-back: {e}"),
                },
            );
        }
    }
    s.update(app, |r| {
        r.live = false;
        r.background_tasks = 0;
        r.stopping = false;
    });
}

/// `session.hand_back`: describe what the user changed and continue the backend
/// conversation with it.
pub async fn hand_back(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    note: Option<String>,
) -> CoreResult<Session> {
    // A take-over that is still ending the backend finishes first.
    drop(s.proc_lock.lock().await);
    let rec = s.snapshot();
    if rec.state != SessionState::TakenOver {
        return Err(CoreError::invalid_state("the session is not taken over"));
    }
    let tree = s.project.store.kv_get(&kv_takeover(&s.id))?;
    let diff = match tree {
        Some(tree) => {
            let git = s.project.git.clone();
            let (k, sid) = (rec.workspace.kind, s.id.to_string());
            Some(blocking(move || git.changes_since(&tree, k, &sid)).await?)
        }
        None => None,
    };
    // In a worktree the user's edits are committed as the user, apart from the
    // agent's work (captured at take-over).
    if rec.workspace.kind == WorkspaceKind::Worktree
        && diff.as_ref().is_some_and(|d| !d.files.is_empty())
    {
        let git = s.project.git.clone();
        let sid = s.id.to_string();
        match blocking(move || git.capture_as_user(&sid, USER_EDITS_MESSAGE)).await {
            Ok(true) => tracing::info!(session = %s.id, "committed the user's take-over edits"),
            Ok(false) => {}
            Err(e) => tracing::warn!("session {}: cannot commit the user's edits: {e}", s.id),
        }
    }
    let mut msg = String::from(
        "The user took over this session for a while and is handing it back to you.\n",
    );
    let summary = match &diff {
        Some(d) if !d.files.is_empty() => {
            let mut list = String::new();
            for f in &d.files {
                list.push_str(&format!(
                    "- {:?} {} (+{} -{})\n",
                    f.status,
                    f.path(),
                    f.additions,
                    f.deletions
                ));
            }
            msg.push_str(&format!(
                "Changes the user made in the workspace:\n{list}\n```diff\n{}```\n",
                diffutil::render_unified(d, HANDBACK_DIFF_CHARS)
            ));
            format!(
                "{} file(s) changed by the user: +{} -{}",
                d.stats.files, d.stats.additions, d.stats.deletions
            )
        }
        Some(_) => {
            msg.push_str("The user made no changes to the files.\n");
            "no changes by the user".to_string()
        }
        None => {
            msg.push_str(
                "(The state before the take-over is unknown; check the workspace with git.)\n",
            );
            "unknown changes".to_string()
        }
    };
    if let Some(n) = note.as_deref().filter(|n| !n.trim().is_empty()) {
        msg.push_str(&format!("\nNote from the user: {}\n", n.trim()));
    }
    msg.push_str("\nContinue the task from here. Keep the user's changes unless they conflict with the task.");
    let files: Vec<String> = diff
        .as_ref()
        .map(|d| d.files.iter().map(|f| f.path().to_string()).collect())
        .unwrap_or_default();
    app.record(
        &s.project,
        Some(&s.id),
        EventData::HandedBack { summary, files },
    );
    let _ = s.project.store.kv_delete(&kv_takeover(&s.id));
    s.set_state(app, SessionState::Idle, Some("handed back".into()));
    send(app, s, &msg, MessageOrigin::HandBack).await
}

// ---------------------------------------------------------------------- brief

fn todos_markdown(input: &Value) -> Option<String> {
    let todos = input.get("todos")?.as_array()?;
    let mut s = String::new();
    for t in todos {
        let content = t.get("content").and_then(Value::as_str).unwrap_or("");
        let status = t.get("status").and_then(Value::as_str).unwrap_or("pending");
        let mark = if status == "completed" { "x" } else { " " };
        let extra = if status == "in_progress" {
            " (in progress)"
        } else {
            ""
        };
        s.push_str(&format!("- [{mark}] {content}{extra}\n"));
    }
    (!s.is_empty()).then_some(s)
}

/// `session.brief`.
pub async fn brief(_app: &Arc<App>, s: &Arc<SessionEntry>) -> CoreResult<HandoffBrief> {
    let rec = s.snapshot();
    let p = &s.project;
    let mut task: Option<String> = rec
        .card_id
        .as_ref()
        .and_then(|c| p.board.get(c).ok())
        .map(|c| board::card_prompt(&c));
    let mut plan: (PlanSource, Option<String>) = (PlanSource::None, None);
    let mut last_text: Option<String> = None;
    let mut edited: Vec<String> = Vec::new();
    let workspace = PathBuf::from(&rec.workspace.path);
    let mut after = None;
    loop {
        let page = p.store.query(Some(&s.id), after, Some(MAX_LIMIT), None)?;
        for ev in &page.events {
            match &ev.data {
                EventData::UserMessage { text, .. } if task.is_none() => task = Some(text.clone()),
                EventData::AssistantText {
                    text,
                    parent_tool_use_id: None,
                } if !text.trim().is_empty() => last_text = Some(text.clone()),
                EventData::ToolCall {
                    name,
                    input,
                    parent_tool_use_id: None,
                    ..
                } => {
                    if name == "TodoWrite" {
                        if let Some(md) = todos_markdown(input) {
                            plan = (PlanSource::Todos, Some(md));
                        }
                    } else if name == "ExitPlanMode" {
                        if let Some(pl) = input.get("plan").and_then(Value::as_str) {
                            plan = (PlanSource::Plan, Some(pl.to_string()));
                        }
                    } else if agreement::is_edit_tool(name) {
                        if let Some(abs) = agreement::target_path(name, input, &workspace) {
                            let rel = util::relative_to(&util::slash(&abs), &rec.workspace.path)
                                .unwrap_or_else(|| util::slash(&abs));
                            if !edited.contains(&rel) {
                                edited.push(rel);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        after = page.events.last().map(|e| e.seq);
        if !page.more {
            break;
        }
    }
    if plan.1.is_none() {
        if let Some(t) = last_text {
            plan = (PlanSource::LastMessage, Some(t));
        }
    }
    let git = p.git.clone();
    let (k, sid, from) = (
        rec.workspace.kind,
        s.id.to_string(),
        match rec.workspace.kind {
            WorkspaceKind::Worktree => rec.workspace.base_commit.clone(),
            WorkspaceKind::Checkout => None,
        },
    );
    let diff = blocking(move || git.diff_workspace(from.as_deref(), k, &sid)).await;
    let mut files: Vec<TouchedFile> = match &diff {
        Ok(d) => d
            .files
            .iter()
            .map(|f| TouchedFile {
                path: f.path().to_string(),
                status: Some(f.status),
                additions: f.additions,
                deletions: f.deletions,
            })
            .collect(),
        Err(e) => {
            tracing::warn!("brief of {}: no git diff: {e}", s.id);
            Vec::new()
        }
    };
    for e in edited {
        if !files.iter().any(|f| f.path == e) {
            files.push(TouchedFile {
                path: e,
                status: None,
                additions: 0,
                deletions: 0,
            });
        }
    }
    let open = permissions::list(p, Some(&s.id), false);
    let task = task.unwrap_or_default();

    let mut md = format!("# Handoff: {}\n\n", rec.title);
    md.push_str(&format!(
        "- Session `{}` ({}, preset {}, {})\n- Workspace: `{}`{}\n\n",
        rec.id,
        rec.backend,
        rec.preset.as_str(),
        rec.state.as_str(),
        rec.workspace.path,
        rec.workspace
            .branch
            .as_ref()
            .map(|b| format!(" on `{b}`"))
            .unwrap_or_default()
    ));
    md.push_str("## Task\n\n");
    md.push_str(task.trim());
    md.push_str("\n\n## Files touched\n\n");
    if files.is_empty() {
        md.push_str("None.\n");
    }
    for f in &files {
        let st = f
            .status
            .map(|s| format!("{s:?}").to_lowercase())
            .unwrap_or_else(|| "edited".into());
        md.push_str(&format!(
            "- `{}` ({st}, +{} -{})\n",
            f.path, f.additions, f.deletions
        ));
    }
    md.push_str("\n## Plan\n\n");
    match &plan.1 {
        Some(t) => {
            if plan.0 == PlanSource::LastMessage {
                md.push_str("Last message from the agent:\n\n");
            }
            md.push_str(t.trim());
            md.push('\n');
        }
        None => md.push_str("No plan recorded.\n"),
    }
    md.push_str("\n## Checks\n\nNo checks configured.\n");
    if !open.is_empty() {
        md.push_str("\n## Open permission requests\n\n");
        for r in &open {
            md.push_str(&format!("- {}\n", r.summary));
        }
    }
    let asked = crate::questions::list(p, Some(&s.id), false);
    if !asked.is_empty() {
        md.push_str("\n## Open questions to the user\n\n");
        for q in &asked {
            md.push_str(&format!("- {}\n", q.summary()));
        }
    }
    Ok(HandoffBrief {
        session_id: rec.id.clone(),
        task,
        card_id: rec.card_id.clone(),
        workspace: rec.workspace.clone(),
        files_touched: files,
        last_plan: plan.1,
        plan_source: plan.0,
        failing_checks: Vec::new(),
        checks_available: false,
        open_permission_requests: open,
        markdown: md,
    })
}

// ---------------------------------------------------------------------- list / recovery

/// Sessions for `session.list` and the project snapshot. Quick chats are left out
/// (`quick.list` lists them).
pub fn list(app: &App, q: &SessionListParams) -> Vec<Session> {
    app.sessions_of(q.project_id.as_ref())
        .into_iter()
        .map(|s| s.snapshot())
        .filter(|r| !r.tool_scope.is_quick())
        .filter(|r| q.include_final || !r.state.is_final())
        .filter(|r| match &q.card_id {
            None => true,
            Some(c) => r.card_id.as_ref() == Some(c) || r.also_card_ids.contains(c),
        })
        .collect()
}

/// Recompile the agreement of the project's sessions (after `agreement.set`). Rules
/// apply to the next permission prompt; backend flags on the next start.
pub fn recompile(app: &App, p: &ProjectCtx) {
    let a = p.agreement();
    for s in app.sessions_of(Some(&p.id)) {
        let r = s.snapshot();
        if !r.state.is_final() {
            s.set_compiled(agreement::compile(
                &a,
                Some(r.preset),
                r.card_id.as_ref(),
                Some(r.workspace.kind),
            ));
        }
    }
}

/// Load the project's sessions after (re)opening it. Nothing runs yet: sessions that
/// were busy become `interrupted` and can be resumed (the backend conversation id
/// was persisted).
pub fn recover(app: &Arc<App>, p: &Arc<ProjectCtx>) {
    let sessions: Vec<Session> = match p.store.all(kind::SESSION) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("cannot load sessions of {}: {e}", p.id);
            return;
        }
    };
    let a = p.agreement();
    for rec in sessions {
        let compiled = p
            .store
            .kv_get(&kv_compiled(&rec.id))
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_else(|| {
                agreement::compile(
                    &a,
                    Some(rec.preset),
                    rec.card_id.as_ref(),
                    Some(rec.workspace.kind),
                )
            });
        let rules = p
            .store
            .kv_get(&kv_rules(&rec.id))
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_default();
        let was_live = rec.live;
        let busy = rec.state.is_busy();
        let stopping = rec.stopping;
        let s = SessionEntry::new(p.clone(), rec, compiled, rules);
        app.add_session(s.clone());
        if was_live || busy || stopping {
            // A stop cut short by the restart: the process is gone; `session.stop`
            // can be called again.
            s.update(app, |r| {
                r.live = false;
                r.background_tasks = 0;
                r.stopping = false;
            });
        }
        // A turn the core died in: record what the stream had reported.
        let left: Option<Usage> = p
            .store
            .kv_get(&kv_turn_usage(&s.id))
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str(&j).ok());
        if let Some(u) = left {
            record_cut_off_turn(app, &s, u, "the core stopped mid-turn");
        }
        if busy {
            mark_cut_off(&s);
            s.set_state(
                app,
                SessionState::Interrupted,
                Some("the core restarted".into()),
            );
            tracing::info!(session = %s.id, project = %p.id, "session interrupted by the core restart");
        }
        // A usage-limit timer armed before the restart (fires now when overdue).
        crate::limits::rearm(app, &s);
    }
}

/// Whether a session id is still in use (worktree must be kept).
pub fn in_use(app: &App, p: &ProjectCtx, sid: &str) -> bool {
    let changesets = flow::all(p);
    app.sessions_of(Some(&p.id))
        .iter()
        .any(|s| s.id.as_str() == sid && s.snapshot().state != SessionState::Finished)
        || changesets.iter().any(|c| {
            !c.state.is_final() && c.session_id.as_ref().is_some_and(|s| s.as_str() == sid)
        })
}
