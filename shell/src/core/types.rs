//! Plain view-model types exchanged across the `CoreClient` boundary.
//!
//! These mirror what the shell needs to render. `core::real` maps the `driver-proto` wire types
//! onto them (see `core/convert.rs`); the mock builds them directly. Types the shell only
//! displays as they come (the working agreement) are used from `driver_proto` unchanged.

use std::path::PathBuf;

/// Plugin and panel types the shell shows as they come (plugins view, inbox, panel host).
pub use driver_proto::gateway::{
    LibraryPlugin, PanelContent, PanelCsp, PluginCapabilities, PluginInfo, PluginManifest, PluginRequest, PluginState, PluginTool, ToolScope,
};
/// Audit, proposal, skill, check and init types, shown as they come. Used qualified
/// (`audit::CheckResult`) since a few names clash with the review's own check summary.
pub use driver_proto::audit;
/// Questions the agent asks the user (`AskUserQuestion`, plan approval), shown as they come.
pub use driver_proto::question::{Question, QuestionAnswer, QuestionKind, QuestionOption, QuestionRequest, QuestionState};
/// Reasoning effort (`--effort`), shown as it comes.
pub use driver_proto::Effort;
/// Usage-limit stops and what happens at their reset, shown as they come.
pub use driver_proto::{LimitAction, UsageLimitStop};
pub use driver_proto::session::SessionGoal;
/// Review guides (`review.guide`), shown as they come.
pub use driver_proto::{Attention, GuideExcerpt, GuideLineNote, GuideStop, ReviewGuide, ReviewGuideState};
/// External MCP servers (Connections view, inbox), shown as they come. Never carry a secret
/// value: only `${secret:NAME}` placeholders and whether each name is set.
pub use driver_proto::{McpScope, McpSecret, McpServerConfig, McpServerInfo, McpServerRequest, McpState, McpToolInfo, McpTransport};

pub type CardId = String;
pub type SessionId = String;
pub type ChangesetId = String;
pub type InboxId = String;

// ---------------------------------------------------------------------------------------------
// Project

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentProject {
    pub name: String,
    pub path: PathBuf,
    /// Human readable, already formatted by the core ("2 hours ago").
    pub last_opened: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Backend {
    ClaudeCode,
}

impl Backend {
    pub const ALL: [Backend; 1] = [Backend::ClaudeCode];
    pub fn label(self) -> &'static str {
        match self {
            Backend::ClaudeCode => "Claude Code",
        }
    }
}

/// What `backend.list` says about one installed backend.
#[derive(Clone, Debug, PartialEq)]
pub struct BackendStatus {
    pub backend: Backend,
    /// The backend's executable was found.
    pub available: bool,
    pub version: Option<String>,
    /// Installed but unable to run a session now (Claude Code not logged in), as the core
    /// words it.
    pub not_ready: Option<String>,
    /// Effort levels the backend accepts, lowest first (empty: no effort choice).
    pub efforts: Vec<Effort>,
}

impl BackendStatus {
    /// What to tell the user when the backend cannot run, with what to do about it.
    pub fn problem(&self) -> Option<String> {
        if self.available {
            return self.not_ready.clone();
        }
        Some(match self.backend {
            Backend::ClaudeCode => "Claude Code (`claude`) was not found. Install Claude Code and check that `claude --version` works in a terminal, then log in once by running `claude` and typing /login. If it is installed somewhere unusual, set DRIVER_CLAUDE_BIN to its full path. Restart Agentic Driver afterwards.".to_string(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Preset {
    Advisor,
    Reviewer,
    Pair,
    Implementer,
}

impl Preset {
    pub const ALL: [Preset; 4] = [Preset::Advisor, Preset::Reviewer, Preset::Pair, Preset::Implementer];
    pub fn label(self) -> &'static str {
        match self {
            Preset::Advisor => "Advisor",
            Preset::Reviewer => "Reviewer",
            Preset::Pair => "Pair",
            Preset::Implementer => "Implementer",
        }
    }
    pub fn blurb(self) -> &'static str {
        match self {
            Preset::Advisor => "Answers, explains and suggests. Read-only on your checkout.",
            Preset::Reviewer => "Reviews your changes and comments on your diff. Read-only.",
            Preset::Pair => "Small edits in your checkout; you approve every edit before it is written.",
            Preset::Implementer => "Works the card start to finish in its own worktree; you review the changeset.",
        }
    }
    /// The preset may change files (Pair, Implementer). Advisor and Reviewer are read-only, so
    /// Take over does not apply to them.
    pub fn edits(self) -> bool {
        matches!(self, Preset::Pair | Preset::Implementer)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MergeStyle {
    Squash,
    MergeCommit,
}

impl MergeStyle {
    pub const ALL: [MergeStyle; 2] = [MergeStyle::Squash, MergeStyle::MergeCommit];
    pub fn label(self) -> &'static str {
        match self {
            MergeStyle::Squash => "Squash",
            MergeStyle::MergeCommit => "Merge commit",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectSettings {
    pub default_backend: Backend,
    pub default_preset: Preset,
    pub default_model: String,
    /// Effort for new sessions; `None`: the backend's own default (no flag).
    pub default_effort: Option<Effort>,
    /// Advisor tool model for new sessions (`--advisor`); `None`: no advisor.
    pub default_advisor_model: Option<String>,
    pub merge_style: MergeStyle,
    /// Sessions also start the user's own (global) MCP servers. Off: only Agentic Driver's own
    /// server (`--strict-mcp-config`).
    pub inherit_user_mcp: bool,
    /// Keep `.driver/` out of this repository's commits with a local exclude
    /// (`.git/info/exclude`). Off: `.driver/` is meant to be committed by the user.
    pub keep_driver_local: bool,
    /// Most sessions of this project that may run at once; `None`: the core's default.
    pub session_cap: Option<u32>,
    /// Tool results larger than this (estimated tokens) are spilled to a file and summarized;
    /// `None`: the core's default (`DEFAULT_MAX_TOOL_RESULT_TOKENS`).
    pub max_tool_result_tokens: Option<u32>,
    /// Audit loop: hint cadence, unused-skill threshold, token limit of audit/init sessions.
    pub audit: AuditSettings,
    /// Pair and Implementer sessions let Claude Code's classifier (auto mode) decide what would
    /// otherwise be asked; deny rules still apply and review is unchanged.
    pub permission_classifier: bool,
    /// Shell command run in every new session worktree before the agent starts (installs,
    /// generated files); `None`: nothing runs.
    pub worktree_setup: Option<String>,
    /// A changeset that newly conflicts after a merge goes back to its idle session on its own.
    pub auto_resolve_conflicts: bool,
    /// An accepted audit proposal is committed on the checkout's branch and merged into the
    /// worktree sessions based on it.
    pub commit_accepted_proposals: bool,
    /// What happens when a usage limit stops a session's turn: only offered, resumed at the
    /// reset, or quiet until the reset.
    pub usage_limit_action: LimitAction,
    /// The computer does not go to sleep while sessions work (or wait to resume at a reset).
    pub keep_awake: bool,
    /// Most step sessions an orchestrator runs at once; `None`: the core's default
    /// (`DEFAULT_PLAN_PARALLEL`).
    pub plan_parallel: Option<u32>,
    /// The project manager (`[manager]`): how it starts sessions, which cards, its budget.
    pub manager: ManagerSettings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectInfo {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    /// Branch merges land on (the branch checked out in the user's checkout).
    pub base_branch: String,
    pub settings: ProjectSettings,
    /// The repository has at least one commit (Implementer sessions need one).
    pub has_commits: bool,
}

/// Everything the shell renders for an open project. Sent once on open; afterwards the shell
/// applies `CoreEvent`s on top.
#[derive(Clone, Debug, Default)]
pub struct ProjectSnapshot {
    pub project: Option<ProjectInfo>,
    pub cards: Vec<Card>,
    pub sessions: Vec<Session>,
    pub changesets: Vec<Changeset>,
    pub inbox: Vec<InboxItem>,
    /// The project's quick chats (not part of `sessions`).
    pub quick: QuickChats,
}

/// The quick chats of a project (`quick.list`): the active one (absent while it is empty, before
/// its first message) and the archived ones, newest first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QuickChats {
    pub active: Option<Session>,
    pub archived: Vec<Session>,
}

impl QuickChats {
    /// Applies an update of one chat: archived chats move to the history (kept newest first),
    /// the others become the active chat.
    pub fn upsert(&mut self, s: Session) {
        if s.archived || s.state == SessionState::Finished {
            if self.active.as_ref().is_some_and(|a| a.id == s.id) {
                self.active = None;
            }
            self.archived.retain(|a| a.id != s.id);
            if s.state != SessionState::Finished {
                let at = self.archived.iter().position(|a| a.created_at < s.created_at).unwrap_or(self.archived.len());
                self.archived.insert(at, s);
            }
        } else {
            self.archived.retain(|a| a.id != s.id);
            // A newer active chat replaces the current one (the core archives it first).
            self.active = Some(s);
        }
    }

    pub fn find(&self, id: &str) -> Option<&Session> {
        self.active.iter().chain(self.archived.iter()).find(|s| s.id == id)
    }
}

// ---------------------------------------------------------------------------------------------
// Board

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Column {
    Backlog,
    Ready,
    InProgress,
    Review,
    Done,
}

impl Column {
    pub const ALL: [Column; 5] = [Column::Backlog, Column::Ready, Column::InProgress, Column::Review, Column::Done];
    pub fn label(self) -> &'static str {
        match self {
            Column::Backlog => "Backlog",
            Column::Ready => "Ready",
            Column::InProgress => "In progress",
            Column::Review => "Review",
            Column::Done => "Done",
        }
    }
    pub fn index(self) -> usize {
        Column::ALL.iter().position(|c| *c == self).unwrap_or(0)
    }
    pub fn from_index(ix: usize) -> Option<Column> {
        Column::ALL.get(ix).copied()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub id: CardId,
    pub title: String,
    pub description_md: String,
    pub acceptance_md: String,
    pub column: Column,
    /// Position within the column (ascending).
    pub rank: i64,
    /// The card was written by an agent (proposal), not by the user.
    pub agent_authored: bool,
    /// Most recent session started from this card.
    pub session_id: Option<SessionId>,
    /// The session that wrote this card (reverse mode, history import). Shown as a link.
    pub created_by_session: Option<SessionId>,
    /// The earlier card this one follows up (an agent named it when creating the card).
    pub follows: Option<CardId>,
    /// Cards that must be done before this one. Only this is stored; "blocks" and "blocked by"
    /// are derived (`model::board`).
    pub depends_on: Vec<CardId>,
    /// The card this one is a step of; a card's plan is its children.
    pub parent: Option<CardId>,
    /// Model and effort for sessions started on this card without their own.
    pub model: Option<String>,
    pub effort: Option<Effort>,
}

/// Fields the user edits in the card editor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CardDraft {
    pub title: String,
    pub description_md: String,
    pub acceptance_md: String,
    pub column: Option<Column>,
    /// `None`: unchanged (edit) or none (create).
    pub depends_on: Option<Vec<CardId>>,
    /// `None`: unchanged (edit) or none (create); `Some(None)` clears.
    pub parent: Option<Option<CardId>>,
    pub model: Option<Option<String>>,
    pub effort: Option<Option<Effort>>,
}

// ---------------------------------------------------------------------------------------------
// Sessions

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SessionState {
    Starting,
    Running,
    /// Blocked on a permission request in the inbox.
    WaitingPermission,
    /// The agent asked the user a question (or for plan approval) and waits for the answer.
    WaitingAnswer,
    /// Turn finished, waiting for the user's next message.
    Idle,
    /// The user stopped the current turn; the session can be resumed with a message.
    Interrupted,
    /// Interrupted by the user (Take over); the user is working by hand.
    TakenOver,
    /// Changeset produced and waiting in review.
    InReview,
    Finished,
    Failed,
}

impl SessionState {
    pub fn label(self) -> &'static str {
        match self {
            SessionState::Starting => "Starting",
            SessionState::Running => "Running",
            SessionState::WaitingPermission => "Needs permission",
            SessionState::WaitingAnswer => "Needs answer",
            SessionState::Idle => "Idle",
            SessionState::Interrupted => "Interrupted",
            SessionState::TakenOver => "Taken over",
            SessionState::InReview => "In review",
            SessionState::Finished => "Finished",
            SessionState::Failed => "Failed",
        }
    }
    pub fn is_active(self) -> bool {
        matches!(
            self,
            SessionState::Starting | SessionState::Running | SessionState::WaitingPermission | SessionState::WaitingAnswer
        )
    }
    /// Finished or failed: no backend process, nothing more will happen on its own.
    pub fn is_final(self) -> bool {
        matches!(self, SessionState::Finished | SessionState::Failed)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_usd: f64,
    pub duration_ms: u64,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cost_usd += other.cost_usd;
        self.duration_ms += other.duration_ms;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub id: SessionId,
    pub card_id: Option<CardId>,
    pub title: String,
    pub backend: Backend,
    pub preset: Preset,
    /// The model as shown: what the backend reported, else the chosen one, else "default".
    pub model: String,
    /// The model the user chose (an alias such as "haiku"); `None`: the backend's default.
    pub model_choice: Option<String>,
    /// Effort the session runs with; `None`: the backend's default.
    pub effort: Option<Effort>,
    /// Model of Claude Code's advisor tool (`--advisor`); `None`: no advisor.
    pub advisor_model: Option<String>,
    pub state: SessionState,
    /// Directory the agent works in: a worktree for Implementer, the checkout otherwise.
    pub workspace: PathBuf,
    pub branch: Option<String>,
    pub started: String,
    /// Creation time as the core sent it (RFC 3339), for ordering.
    pub created_at: String,
    pub usage: Usage,
    /// Open permission request blocking this session, if any.
    pub pending_permission: Option<InboxId>,
    /// Last error (failed sessions).
    pub error: Option<String>,
    /// Changeset produced by this session (Implementer).
    pub changeset_id: Option<ChangesetId>,
    /// Stop or Take over was accepted and the core is still ending the backend process (and,
    /// for stop, queueing the work). Messages, resume, take over and hand back are refused
    /// until a later update clears it.
    pub stopping: bool,
    /// A backend process is running for the session right now (an idle session with a live
    /// process just waits for the next message; Resume is for one without).
    pub live: bool,
    /// Which gateway tools the session can find (audit and init sessions see their own set;
    /// `Plan`: an orchestrator of its card's plan).
    pub tool_scope: ToolScope,
    /// The orchestrator that started this step session (`plan.start`).
    pub parent_session: Option<SessionId>,
    /// Reverse mode: the session creates its own cards from the prompt.
    pub reverse: bool,
    /// Token budget of an audit or import session; `pause` set: it waits for Continue / Stop.
    pub token_gate: Option<audit::TokenGateStatus>,
    /// Claude Code's classifier decides what would otherwise be asked (Pair / Implementer).
    pub permission_classifier: bool,
    /// A quick chat that is not the project's active one.
    pub archived: bool,
    /// The last turn was stopped by the usage limit, and what happens at its reset.
    pub usage_limit: Option<UsageLimitStop>,
    /// The backend's goal (Claude Code `/goal`): what it keeps working toward.
    pub goal: Option<SessionGoal>,
}

impl Session {
    pub fn is_quick(&self) -> bool {
        self.tool_scope == ToolScope::Quick
    }

    /// An orchestrator: it runs its card's plan by starting step sessions.
    pub fn is_orchestrator(&self) -> bool {
        self.tool_scope == ToolScope::Plan
    }

    /// The project's manager: an advisor in the checkout that starts and watches sessions.
    pub fn is_manager(&self) -> bool {
        self.tool_scope == ToolScope::Manage
    }

    /// What the session lists call it: its preset, "Orchestrator" (an advisor that runs a plan)
    /// or "Project manager".
    pub fn role_label(&self) -> &'static str {
        if self.is_orchestrator() {
            "Orchestrator"
        } else if self.is_manager() {
            "Project manager"
        } else {
            self.preset.label()
        }
    }

    /// "Edit from here" is offered on its user messages: an implementer in its own worktree
    /// (it has a branch) that waits for the next message. The core checks again (and refuses
    /// while background tasks run or once the changeset was merged or discarded).
    pub fn can_edit_from(&self) -> bool {
        self.preset == Preset::Implementer
            && self.branch.is_some()
            && !self.is_quick()
            && matches!(self.state, SessionState::Idle | SessionState::Interrupted)
            && !self.stopping
    }

    /// Counted as running (status bar, Sessions header): a backend process is alive or a turn is
    /// in progress. The core keeps the two in agreement (an interrupted session has no process).
    pub fn is_running(&self) -> bool {
        self.live || self.state.is_active()
    }
}

/// What `session.edit_from` did: the edited message's text for the composer, whether the
/// conversation was rewound too, and why not.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EditFrom {
    pub draft: String,
    pub conversation_rewound: bool,
    pub note: Option<String>,
}

#[derive(Clone, Debug)]
pub struct StartSession {
    pub card_id: Option<CardId>,
    pub backend: Backend,
    pub preset: Preset,
    pub model: String,
    /// `None`: the project's default effort.
    pub effort: Option<Effort>,
    /// Advisor tool model; `None`: no advisor (sent explicitly, so the project default does
    /// not apply: the form starts from it).
    pub advisor_model: Option<String>,
    pub extra_prompt: Option<String>,
    /// Reverse mode (`cards: "create"`): no card yet; the session writes its own.
    pub create_cards: bool,
    /// Per-session choice for the classifier option; `None`: the project setting.
    pub permission_classifier: Option<bool>,
    /// A goal the agent keeps working toward (`/goal`, sent after the first turn); the form
    /// offers the card's acceptance notes.
    pub goal: Option<String>,
    /// Start an orchestrator of the card's plan (`tool_scope: plan`, always Advisor).
    pub orchestrate: bool,
}


/// A page of transcript history. `seq` is the core's per-project event sequence number: it
/// grows strictly but is not dense per session. Fetch the next page with `after_seq = last_seq`
/// while `more` is set.
#[derive(Clone, Debug, Default)]
pub struct TranscriptPage {
    pub events: Vec<(i64, TranscriptEvent)>,
    /// When each core event of the page happened, by seq (one entry per core event).
    pub meta: Vec<(i64, EventMeta)>,
    pub last_seq: i64,
    pub more: bool,
}

/// When a core event happened and what it means for the Trails view: transcript events carry
/// no time, and lifecycle events only arrive as system lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EventMeta {
    /// Unix time in milliseconds.
    pub at_ms: i64,
    pub signal: Option<Signal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    /// A permission request or a question waits on the user.
    Waiting,
    /// It was decided (by the user, a rule or the backend), answered or withdrawn.
    Answered,
    Changeset { additions: u32, deletions: u32 },
    Check { passed: bool },
    /// End of a turn; `completed` is false when it was interrupted or failed.
    TurnEnded { completed: bool, output_tokens: u64 },
    Error,
}

/// One event in a session transcript. Live updates arrive as `CoreEvent::Transcript`; history is
/// fetched with `CoreClient::transcript`. Every event may carry `parent`, the tool-call id of the
/// subagent call that produced it, so subagent activity nests under the call that started it.
#[derive(Clone, Debug, PartialEq)]
pub enum TranscriptEvent {
    UserMessage { id: String, text: String },
    /// Appends `delta` to assistant text block `id` (created on first delta).
    AssistantText { id: String, parent: Option<String>, delta: String },
    /// Appends `delta` to thinking block `id`.
    Thinking { id: String, parent: Option<String>, delta: String },
    ToolCallStarted { call_id: String, parent: Option<String>, name: String, input: String },
    ToolCallFinished { call_id: String, result: String, is_error: bool },
    /// End of an assistant turn with its usage.
    TurnEnded { usage: Usage },
    /// Lifecycle notes: interrupted, taken over, handed back, permission asked/answered.
    System { text: String },
    /// The skills the backend listed to the agent at start (not shown; the `/` picker uses it).
    Skills { names: Vec<String> },
    /// The backend started a task: every Bash command, a subagent, or a command moved to the
    /// background. `label` is one clipped line. The models decide what is worth showing.
    TaskStarted { task_id: String, label: String, background: bool, subagent: bool },
    TaskFinished { task_id: String, status: String },
    /// Images of the user message `target` (its `id`) or of the tool call `target` (its
    /// `call_id`); follows that event.
    Images { target: String, images: Vec<ImageFile> },
}

/// An image the core stored (`blobs/<sha256>.<ext>` in its data folder).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageFile {
    pub path: PathBuf,
    pub media_type: String,
}

/// An image attached to a message before it is sent (pasted or dropped).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// Assembled by the core from recorded data on Take over (no model call).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HandoffBrief {
    pub task: String,
    pub workspace: PathBuf,
    pub files_touched: Vec<String>,
    pub last_plan: Option<String>,
    pub failing_checks: Vec<String>,
    pub open_permissions: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// Review

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mergeable {
    Clean,
    /// The base moved; the session must rebase before merge.
    NeedsUpdate,
    /// Merging would conflict; the session must update the branch.
    Conflicts,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckStatus {
    Passed,
    Failed,
    Running,
    NotRun,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckResult {
    pub name: String,
    pub status: CheckStatus,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Changeset {
    pub id: ChangesetId,
    pub card_id: Option<CardId>,
    pub session_id: Option<SessionId>,
    pub title: String,
    pub backend: Backend,
    pub branch: String,
    pub files_changed: u32,
    pub additions: u32,
    pub deletions: u32,
    pub checks: Vec<CheckResult>,
    pub mergeable: Mergeable,
    /// Files that conflicted with the base branch at the core's last merge test (empty when it
    /// merges cleanly or git did not name them). "Resolve in session" sends them to the agent.
    pub conflicts: Vec<String>,
    pub created: String,
    /// Bumped by the core whenever the diff changes (agent commit, rebase, user edit). A review
    /// that shows an older revision refetches the diff.
    pub revision: u32,
    /// Changes were requested; the session is working on them.
    pub changes_requested: bool,
    /// Results of the project's checks (`.driver/checks`) on this changeset's latest revision;
    /// `None`: not run yet. Empty: the project has no checks.
    pub audit_checks: Option<Vec<audit::CheckResult>>,
    /// The checks are running right now.
    pub checks_running: bool,
    /// The revision `audit_checks` belong to (older than `revision`: a rerun is due).
    pub checks_revision: Option<u32>,
    /// The agent's own sentence saying it did not test or verify the work.
    pub untested: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewComment {
    pub file: String,
    /// The hunk header the comment refers to, e.g. `@@ -10,7 +10,9 @@`.
    pub hunk_header: String,
    /// Index of the hunk within the file's diff.
    pub hunk: u32,
    /// First new-side line of the hunk (for the agent's orientation).
    pub new_line: u32,
    pub text: String,
}

/// A user edit of one line on the new side of a changeset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineEdit {
    pub file: String,
    pub new_line: u32,
    pub old_text: String,
    pub new_text: String,
}

// ---------------------------------------------------------------------------------------------
// Inbox

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow,
    AllowForSession,
    Deny,
}

/// How an inbox item is resolved. Which ones apply is listed per item (`InboxItem::actions`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxAction {
    Dismiss,
    /// Leftover: keep the worktree and branch as they are.
    Keep,
    /// Leftover: delete the worktree and branch.
    Delete,
    /// Leftover: turn the worktree into a changeset in the review queue.
    OpenAsReview,
    /// Failed session: resume it.
    Resume,
    /// Hint: start an audit session on it.
    StartAudit,
    /// Proposal: accept as proposed.
    Accept,
    /// Proposal: reject.
    Reject,
    /// Token gate: let the session go on past its limit.
    Continue,
    /// Token gate: end the session.
    Stop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionRequest {
    pub session_id: SessionId,
    pub session_title: String,
    pub tool: String,
    /// Tool input, pretty-printed JSON.
    pub input: String,
    /// For edit tools: the change as a unified diff, computed before anything is written.
    pub diff_preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub uncommitted_files: u32,
    pub unmerged_commits: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedSession {
    pub session_id: SessionId,
    pub session_title: String,
    pub error: String,
}

/// Anything else the core files in the inbox (a changeset that needs an update, a notice).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxNotice {
    pub title: String,
    pub detail: String,
    pub session_id: Option<SessionId>,
    pub changeset_id: Option<ChangesetId>,
    pub needs_update: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum InboxKind {
    Permission(PermissionRequest),
    /// The agent asked the user something (`AskUserQuestion`) or waits for plan approval.
    /// Answered, not resolved.
    Question(Box<QuestionRequest>),
    Leftover(Leftover),
    FailedSession(FailedSession),
    Notice(InboxNotice),
    /// A plugin waits for activation (new, or its command or capabilities changed).
    PluginActivation(Box<PluginRequest>),
    /// An agent asked to connect an external MCP server; it waits for the user's approval
    /// (Accept / Reject).
    McpApproval(Box<McpServerRequest>),
    /// The audit noticed something worth an audit session.
    Hint(Box<audit::Hint>),
    /// A proposed change to a skill, guideline, check, the manual guide or the agreement.
    Proposal(Box<audit::Proposal>),
    /// An audit or import session reached its token limit and waits (Continue / Stop).
    TokenGate(TokenGateItem),
    /// An import's results wait for confirmation (the Import view shows them).
    InitOutcome { title: String, detail: String, session_id: Option<SessionId> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct TokenGateItem {
    pub session_id: SessionId,
    pub session_title: String,
    pub status: Option<audit::TokenGateStatus>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InboxItem {
    pub id: InboxId,
    pub created: String,
    pub kind: InboxKind,
    /// Actions the core accepts for this item (empty for permission requests, which are
    /// answered, not resolved).
    pub actions: Vec<InboxAction>,
}

// ---------------------------------------------------------------------------------------------
// Events

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Success,
    Warning,
    Error,
}

/// State of the connection to the core, shown in the status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Connection {
    /// The built-in mock core (`--mock`).
    Mock,
    /// Looking for, starting, or reconnecting to the core.
    Connecting { detail: String },
    Connected { core_version: String, pid: u32, spawned: bool },
    /// No core reachable; retrying.
    Disconnected { reason: String },
}

/// A git operation the core refused before changing anything (merge conflicts, a dirty
/// checkout, a stale edit, ...). Shown as a dialog listing the paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitRefusal {
    pub kind: String,
    pub message: String,
    pub paths: Vec<String>,
    pub worktree: Option<String>,
    pub detail: Option<String>,
}

/// Notifications pushed by the core. The shell keeps no state of its own beyond applying these.
#[derive(Clone, Debug)]
pub enum CoreEvent {
    /// Connection state changed.
    Connection(Connection),
    /// The shell missed notifications (reconnect, or the core reported `lagged`) and reloaded
    /// the project snapshot; views holding their own data (transcripts, diffs) refetch.
    Resynced,
    ProjectOpened(ProjectSnapshot),
    ProjectUpdated(ProjectInfo),
    CardUpserted(Card),
    CardRemoved(CardId),
    SessionUpserted(Session),
    /// A live transcript event. `seq` grows strictly; a view that fetched history up to
    /// `last_seq` skips `seq <= last_seq`.
    Transcript { session_id: SessionId, seq: i64, meta: EventMeta, events: Vec<TranscriptEvent> },
    ChangesetUpserted(Changeset),
    ChangesetRemoved(ChangesetId),
    InboxUpserted(InboxItem),
    InboxRemoved(InboxId),
    AgreementUpdated(driver_proto::agreement::WorkingAgreement),
    Notice { level: NoticeLevel, text: String },
    /// A plugin of the open project was detected or changed.
    PluginUpserted(Box<PluginInfo>),
    PluginRemoved(String),
    /// An external MCP server of the open project changed (`mcp.updated`).
    McpUpserted(Box<McpServerInfo>),
    /// The open project no longer sees this server (`mcp.removed`).
    McpRemoved(String),
    /// The plugin's code changed and its server restarted: open panels fetch their content again.
    PanelReload { plugin: String },
    /// The agent called a plugin tool; that plugin's panels receive input and result.
    PanelToolResult(PanelToolResult),
    /// A panel offered text for a session: it goes into the session's message field, unsent.
    SessionDraft { session_id: Option<SessionId>, plugin: String, panel: Option<String>, text: String },
    /// Skills, guidelines, checks or the manual guide changed (a proposal was applied, a file was
    /// edited, the library changed): views showing them refetch.
    InstructionsChanged,
    /// An import (init) session finished and its results wait for confirmation.
    InitOutcome { session_id: SessionId, outcome: Box<audit::InitOutcome> },
    /// Where the project's init stands changed (`init.updated`).
    InitStatus(InitStatusInfo),
    /// A check run started (`running`) or finished with `results` (`checks.updated`). Without
    /// a changeset it ran on the user's checkout (the Checks view refetches).
    ChecksUpdated { changeset_id: Option<ChangesetId>, revision: Option<u32>, running: bool, results: Option<Vec<audit::CheckResult>> },
    /// A proposal was filed or decided (`proposal.updated`).
    ProposalUpdated(Box<audit::Proposal>),
    /// The answer to a `/btw` side question (`btw.done`).
    BtwDone(BtwAnswer),
    /// A changeset's review guide was written, or why not (`review.guide_done`).
    ReviewGuideDone { changeset_id: ChangesetId, error: Option<String> },
    /// The project manager reported to the user (a `manager_report` event).
    ManagerReport(ManagerReport),
}

/// One report of the project manager (`manage.report`).
#[derive(Clone, Debug, PartialEq)]
pub struct ManagerReport {
    /// Event seq; grows strictly, so it orders reports and tells duplicates apart.
    pub seq: i64,
    pub session_id: SessionId,
    /// When it was reported, ms since the epoch (0 when unknown).
    pub at_ms: i64,
    /// One line.
    pub summary: String,
    /// Markdown; may be empty.
    pub details: String,
    /// The manager asks the user to act.
    pub needs_user: bool,
}

/// `manager.get` / `manager.save`: the manager's instructions (`.driver/manager.md`) and its
/// open session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ManagerInfo {
    /// Contents of the file; empty when there is none.
    pub instructions: String,
    /// Absolute path of the file.
    pub path: String,
    /// The open project manager, if one runs.
    pub session: Option<SessionId>,
}

/// The answer to a `/btw` side question (`session.btw` → `btw.done`). `error`: the question
/// could not be answered (`text` is then empty).
#[derive(Clone, Debug, PartialEq)]
pub struct BtwAnswer {
    pub btw_id: String,
    pub session_id: SessionId,
    pub text: String,
    pub cost_usd: f64,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PanelToolResult {
    pub plugin: String,
    pub tool: String,
    pub resource_uri: Option<String>,
    pub session_id: Option<SessionId>,
    pub arguments: serde_json::Value,
    pub result: serde_json::Value,
}

// ---------------------------------------------------------------------------------------------
// Audit, skills, guidelines, history import

/// How the user decided a proposal.
#[derive(Clone, Debug, PartialEq)]
pub enum ProposalDecision {
    Accept,
    /// Accept with the user's edited content instead of the proposed one.
    AcceptEdited(audit::ProposalContent),
    Reject { note: Option<String> },
}

/// A check script with its latest result on the checkout (`check.list`).
#[derive(Clone, Debug, PartialEq)]
pub struct CheckEntry {
    pub info: audit::CheckInfo,
    /// The script text.
    pub script: String,
    pub last: Option<audit::CheckResult>,
    pub last_run: Option<String>,
}

/// `check.list`: the project's checks and problems with `.driver/checks/`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CheckList {
    pub checks: Vec<CheckEntry>,
    pub problems: Vec<String>,
}

/// A guideline file (`.driver/guidelines/*.md`) and the block it adds to every session.
#[derive(Clone, Debug, PartialEq)]
pub struct GuidelineInfo {
    pub name: String,
    pub path: String,
    pub text: String,
    /// Estimated tokens of the rendered block in every session's context.
    pub standing_tokens: u64,
    /// The block as the agent sees it.
    pub rendered: String,
    pub problems: Vec<String>,
}

/// `guideline.list`: every guideline and the whole block written into `CLAUDE.md`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GuidelineSet {
    pub guidelines: Vec<GuidelineInfo>,
    pub rendered: String,
    pub standing_tokens: u64,
}

/// `.driver/manual.md`: what to tell a user who takes over by hand.
#[derive(Clone, Debug, PartialEq)]
pub struct ManualInfo {
    pub path: String,
    pub text: String,
    pub standing_tokens: u64,
    /// Still the unedited template.
    pub template: bool,
}

/// One Claude Code CLI session found under `~/.claude/projects` for this project.
#[derive(Clone, Debug, PartialEq)]
pub struct CliSessionSummary {
    pub id: String,
    pub first_prompt: String,
    pub started: String,
    pub ended: String,
    pub files_touched: Vec<String>,
    pub messages: u32,
    pub bytes: u64,
    /// An earlier import already read this transcript at its current size.
    pub imported: bool,
}

/// What "Import from Claude Code history" would read; computed without a model (`init.preview`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CliHistoryPreview {
    pub source_dir: String,
    pub sessions: Vec<CliSessionSummary>,
    /// First and last session date ("2026-03-02", "2026-11-16").
    pub first: Option<String>,
    pub last: Option<String>,
    /// Transcripts in candidate folders that were not attributed, with the reason.
    pub skipped: Vec<String>,
    pub status: InitStatusInfo,
}

/// `init.outcome`: the last init session's validated results.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InitOutcomeState {
    pub session_id: Option<SessionId>,
    pub outcome: Option<audit::InitOutcome>,
    /// `init.apply` already ran for it.
    pub applied: bool,
}

/// `init.apply`, one atomic call: the kept suggestions (indices into `outcome.cards`), the user's
/// changes to them, the plugin suggestions to turn into cards, and cards the user added. The core
/// returns the created cards in that order: `cards`, then `plugin_suggestions`, then `extra`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InitApply {
    pub cards: Vec<u32>,
    pub edits: Vec<InitCardEdit>,
    pub plugin_suggestions: Vec<u32>,
    /// Never in Done: new cards cannot start there.
    pub extra: Vec<CardDraft>,
}

impl InitApply {
    pub fn is_empty(&self) -> bool {
        self.cards.is_empty() && self.plugin_suggestions.is_empty() && self.extra.is_empty()
    }
}

/// The fields of `outcome.cards[index]` the user changed; `None` keeps the suggestion (the
/// core then adds the evidence lines to the description).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InitCardEdit {
    pub index: u32,
    pub title: Option<String>,
    pub description: Option<String>,
    pub acceptance: Option<String>,
    /// Backlog or Ready.
    pub column: Option<Column>,
}

/// `audit.start`: an audit from a hint, over a reference repository, or a general one.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditStart {
    pub hint_id: Option<String>,
    /// Absolute path of a reference repository to extract instructions from.
    pub reference_repo: Option<String>,
    pub reference_label: Option<String>,
    pub run: RunSpec,
}

impl AuditStart {
    pub fn general(run: RunSpec) -> Self {
        Self { hint_id: None, reference_repo: None, reference_label: None, run }
    }
}

/// An audit or import run the user starts.
#[derive(Clone, Debug, PartialEq)]
pub struct RunSpec {
    pub backend: Backend,
    pub model: String,
}

/// The sample settings for audits and context limits.
pub use driver_proto::audit::AuditSettings;
pub use driver_proto::project::{DEFAULT_MAX_TOOL_RESULT_TOKENS, DEFAULT_PLAN_PARALLEL};
/// The project manager's settings (`[manager]`), shown and edited as they come.
pub use driver_proto::project::{ManagerCards, ManagerDispatch, ManagerNewCards, ManagerSettings, MANAGER_INSTRUCTIONS_FILE};
pub use driver_proto::methods::{InitState, InitStatusInfo};
/// `usage.summary`: where context tokens went, per project or per session.
pub use driver_proto::methods::{UsageBudget, UsageShare, UsageShareKind, UsageSummary, UsageToolRow};
/// `usage.limits`: the account's plan limits as the backend reports them.
pub use driver_proto::methods::{PlanLimit, UsageLimits};
