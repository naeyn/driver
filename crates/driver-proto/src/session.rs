//! Sessions: one conversation with one backend, bound to a card or free-standing.

use serde::{Deserialize, Serialize};

use crate::agreement::Preset;
use crate::audit::TokenGateStatus;
use crate::diff::FileStatus;
use crate::gateway::{CardsMode, ToolScope};
use crate::ids::{BackendId, CardId, ChangesetId, ProjectId, SessionId};
use crate::permission::PermissionRequest;
use crate::Timestamp;

/// Session state machine.
///
/// ```text
///  starting ──► running ◄──► waiting_permission
///      │          │  ▲  ◄──► waiting_answer
///      │          ▼  │ send
///      │         idle ◄─────────────┐
///      │          │                 │ send / resume
///      ▼          ▼                 │
///   failed   interrupted ───────────┤
///                 │                 │
///             taken_over ── hand_back
///   any non-final ── stop / merge / discard ──► finished
/// ```
///
/// * `waiting_permission`: a tool call waits for the user's decision
///   (`permission.answer`).
/// * `waiting_answer`: the agent asked the user a question or presented a plan and
///   waits for the answer (`question.answer`). Takes precedence over
///   `waiting_permission` when both are open.
/// * `idle`: the turn ended (also after a user interrupt: `state_reason`
///   `interrupted`) and the agent waits for the next message.
/// * `interrupted`: the turn was cut off and no backend process is left (core
///   restart, `session.close`, a detached core shutting down). `session.resume` without
///   text continues the work (the core sends a short continue prompt itself); a send
///   resumes it with that message instead.
/// * `taken_over`: the user works in the workspace by hand; only `session.hand_back`
///   leaves this state.
/// * `finished` and `failed` are final; a failed session can still be resumed with
///   `session.resume` when the backend keeps its transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Starting,
    Running,
    WaitingPermission,
    /// The agent waits for the user to answer a question (see [`crate::question`]).
    WaitingAnswer,
    Idle,
    Interrupted,
    TakenOver,
    Finished,
    Failed,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionState::Starting => "starting",
            SessionState::Running => "running",
            SessionState::WaitingPermission => "waiting_permission",
            SessionState::WaitingAnswer => "waiting_answer",
            SessionState::Idle => "idle",
            SessionState::Interrupted => "interrupted",
            SessionState::TakenOver => "taken_over",
            SessionState::Finished => "finished",
            SessionState::Failed => "failed",
        }
    }

    /// `finished` or `failed`.
    pub fn is_final(self) -> bool {
        matches!(self, SessionState::Finished | SessionState::Failed)
    }

    /// The agent is working on a turn.
    pub fn is_busy(self) -> bool {
        matches!(
            self,
            SessionState::Starting
                | SessionState::Running
                | SessionState::WaitingPermission
                | SessionState::WaitingAnswer
        )
    }

    /// Blocked on the user: `waiting_permission` or `waiting_answer`.
    pub fn is_waiting(self) -> bool {
        matches!(
            self,
            SessionState::WaitingPermission | SessionState::WaitingAnswer
        )
    }
}

/// Where the agent works.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceKind {
    /// The user's own checkout (Advisor, Reviewer, Pair).
    Checkout,
    /// A dedicated git worktree in app data (Implementer).
    Worktree,
}

/// A session's workspace. The shell opens its terminal pane at `path`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub kind: WorkspaceKind,
    /// Absolute path the backend runs in.
    pub path: String,
    /// Worktree branch, e.g. `driver/<session-id>`.
    #[serde(default)]
    pub branch: Option<String>,
    /// Branch the work started from and merges into.
    #[serde(default)]
    pub base_branch: Option<String>,
    /// Commit the worktree was created at.
    #[serde(default)]
    pub base_commit: Option<String>,
}

/// Token and cost totals. Cost is the backend's client-side estimate in USD.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cost_usd: f64,
    /// Completed turns.
    pub turns: u32,
    /// Turns that were cut off (core stopped, backend killed or crashed) before the
    /// backend reported their final usage. Their tokens are what the stream reported
    /// up to the cut, so the totals are a lower bound when this is non-zero.
    #[serde(default)]
    pub partial_turns: u32,
}

/// A session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub project_id: ProjectId,
    #[serde(default)]
    pub card_id: Option<CardId>,
    /// Further cards this session works on besides `card_id` (gateway `board.include`,
    /// `board.create { this_session: true }`). They move with `card_id`: in progress
    /// while the session works, review with its changeset, done when it merges.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_card_ids: Vec<CardId>,
    /// Card title or the start of the first prompt.
    pub title: String,
    pub backend: BackendId,
    pub preset: Preset,
    #[serde(default)]
    pub model: Option<String>,
    /// Reasoning effort passed to the backend; `None`: the backend's default.
    /// `session.set_options` changes it (and `model`) from the next message on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Model of the backend's advisor tool (Claude Code: `--advisor`); `None`: no
    /// advisor. `session.set_options` changes it like `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_model: Option<String>,
    pub state: SessionState,
    /// A backend process (or connection) is running for this session right now.
    #[serde(default)]
    pub live: bool,
    pub workspace: Workspace,
    /// The backend's own session id, used to resume after a restart.
    #[serde(default)]
    pub backend_session_id: Option<String>,
    /// Changeset of an implementing session, once it produced changes.
    #[serde(default)]
    pub changeset_id: Option<ChangesetId>,
    #[serde(default)]
    pub usage: Usage,
    /// Model the backend reported at init.
    #[serde(default)]
    pub reported_model: Option<String>,
    /// Background subagents/tasks still running after the turn ended.
    #[serde(default)]
    pub background_tasks: u32,
    /// Set while the backend reports a rate-limit stall: when it resets.
    #[serde(default)]
    pub stalled_until: Option<Timestamp>,
    /// Why the session failed or was interrupted.
    #[serde(default)]
    pub error: Option<String>,
    pub created: Timestamp,
    pub updated: Timestamp,
    /// `session.stop` or `session.take_over` returned and the core is still ending the
    /// backend process (and, for stop, capturing and queueing the work). Messages and
    /// resume are refused meanwhile. A `session.updated` with `stopping: false` and
    /// the final state follows.
    #[serde(default)]
    pub stopping: bool,
    /// Which gateway tools the session can find. Omitted when `work`.
    #[serde(default, skip_serializing_if = "ToolScope::is_work")]
    pub tool_scope: ToolScope,
    /// Reverse mode (`session.start { cards: "create" }`): the session creates its
    /// own card. `card_id` is set once it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cards: Option<CardsMode>,
    /// Audit and init sessions: estimated tokens used against the session's limit.
    /// `pause: true`: the session stopped at the limit and waits for
    /// `audit.continue` (or `session.stop`); messages are refused meanwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_gate: Option<TokenGateStatus>,
    /// The session was started with the classifier option (`permission_classifier`):
    /// the backend's classifier decides default asks. Whether a running process
    /// actually uses it shows in `classifier_inactive` events.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub permission_classifier: bool,
    /// Quick chat only (`tool_scope: quick`): the chat was replaced by a newer one
    /// (`quick.new`, `quick.open`). Archived chats can be reopened.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
}

/// Reasoning effort level (Claude Code: `--effort`). Higher levels think longer and
/// cost more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub const ALL: [Effort; 5] = [
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
    pub fn parse(s: &str) -> Option<Effort> {
        Effort::ALL.into_iter().find(|e| e.as_str() == s)
    }
}

/// Brief shown on Take over, assembled from recorded data without a model call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HandoffBrief {
    pub session_id: SessionId,
    /// Card title, description and acceptance notes; or the first prompt.
    pub task: String,
    #[serde(default)]
    pub card_id: Option<CardId>,
    pub workspace: Workspace,
    /// Files changed in the workspace (worktree: since the base commit; checkout:
    /// uncommitted changes), plus files the agent's edit tools touched.
    pub files_touched: Vec<TouchedFile>,
    /// The agent's last plan, todo list, or final message.
    #[serde(default)]
    pub last_plan: Option<String>,
    pub plan_source: PlanSource,
    /// Names of project checks failing on the session's changeset (latest checked
    /// revision).
    pub failing_checks: Vec<String>,
    /// The project has checks (`.driver/checks/`) and they ran on the changeset.
    pub checks_available: bool,
    /// Permission requests that were open when the session was taken over.
    pub open_permission_requests: Vec<PermissionRequest>,
    /// Markdown rendering of everything above.
    pub markdown: String,
}

/// A file the session touched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TouchedFile {
    /// Repository-relative path, `/` separators.
    pub path: String,
    /// Git status if the file shows up in git, `None` if only an edit tool call
    /// recorded it.
    #[serde(default)]
    pub status: Option<FileStatus>,
    #[serde(default)]
    pub additions: u32,
    #[serde(default)]
    pub deletions: u32,
}

/// What [`HandoffBrief::last_plan`] was taken from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanSource {
    /// A plan tool call (Claude: `ExitPlanMode`).
    Plan,
    /// A todo tool call (Claude: `TodoWrite`).
    Todos,
    /// The last assistant message.
    LastMessage,
    None,
}

/// What a backend adapter can do (spec "Capability matrix"). A feature that needs a
/// missing capability is shown as unavailable with `notes`, never skipped silently.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BackendCapabilities {
    pub resume: bool,
    pub interrupt: bool,
    /// Messages can be sent while a turn runs (queued or steered).
    pub send_while_running: bool,
    /// Permission requests are routed to the core.
    pub permission_routing: bool,
    /// Rules can be compiled into backend flags (in addition to core-side checks).
    pub permission_rules: bool,
    /// Subagent messages are reported, tagged with the call that started them.
    pub subagents: bool,
    pub usage: bool,
    pub cost: bool,
    /// A per-session model can be chosen.
    pub model_selection: bool,
    /// A per-session reasoning effort can be chosen ([`BackendInfo::efforts`]).
    #[serde(default)]
    pub effort_selection: bool,
    /// An advisor tool model can be chosen ([`BackendInfo::advisor_models`]).
    #[serde(default)]
    pub advisor_selection: bool,
    /// Extra text can be appended to the system prompt.
    pub system_prompt: bool,
    /// Plan/todo tool calls are reported (used by the handoff brief).
    pub plans: bool,
    #[serde(default)]
    pub notes: Vec<String>,
}

/// An installed backend adapter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BackendInfo {
    pub id: BackendId,
    pub name: String,
    /// The backend's executable was found.
    pub available: bool,
    #[serde(default)]
    pub version: Option<String>,
    pub capabilities: BackendCapabilities,
    /// Model aliases the backend accepts, e.g. `haiku`, `sonnet`, `opus`.
    #[serde(default)]
    pub models: Vec<String>,
    /// Effort levels the backend accepts, lowest first (empty without
    /// `effort_selection`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<Effort>,
    /// Model aliases the advisor tool accepts (empty without `advisor_selection`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advisor_models: Vec<String>,
    /// Installed but unable to run a session right now (e.g. Claude Code is not logged
    /// in): what the user should do. Absent when it is ready or the core cannot tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}
