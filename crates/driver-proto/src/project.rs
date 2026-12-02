//! Projects: a git checkout plus its `.driver/` folder.

use serde::{Deserialize, Serialize};

use crate::agreement::Preset;
use crate::audit::AuditSettings;
use crate::ids::{BackendId, ProjectId};
use crate::session::{Effort, LimitAction};

/// An open (or known) project.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub id: ProjectId,
    /// Folder name of the checkout.
    pub name: String,
    /// Absolute path of the checkout's top-level directory.
    pub root: String,
    /// Per-project app-data directory (`<appdata>/projects/<id>`). User-only.
    pub data_dir: String,
    /// Settings from `.driver/project.toml`.
    pub settings: ProjectSettings,
    /// Branch currently checked out in the user's checkout; `None` when detached.
    #[serde(default)]
    pub current_branch: Option<String>,
    /// The repository has at least one commit (implementing sessions need one).
    #[serde(default)]
    pub has_commits: bool,
    /// Whether this core has the project open (sessions, review queue live).
    #[serde(default)]
    pub open: bool,
}

/// Contents of `.driver/project.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectSettings {
    /// Backend used when `session.start` names none.
    #[serde(default = "default_backend")]
    pub default_backend: BackendId,
    /// Working-agreement preset used when `session.start` names none and the card
    /// has no override.
    #[serde(default = "default_preset")]
    pub default_preset: Preset,
    /// Model passed to the backend when `session.start` names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// Reasoning effort passed to the backend when `session.start` names none.
    /// `None`: the backend's default (no flag).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<Effort>,
    /// Advisor tool model for new sessions (Claude Code: `--advisor`). `None`: no advisor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_advisor_model: Option<String>,
    /// How approved changesets land on the base branch.
    #[serde(default)]
    pub merge_style: MergeStyle,
    /// Maximum number of sessions with a live backend process. `None` = no cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cap: Option<u32>,
    /// Whether `.driver/` is committed or excluded locally.
    #[serde(default)]
    pub commit_rule: CommitRule,
    /// Sessions also start the MCP servers from the user's own backend configuration
    /// (Claude Code: `~/.claude.json`, `.mcp.json`). `false` starts only Agentic
    /// Driver's own server (Claude Code: `--strict-mcp-config`): faster start and
    /// less context, but the user's tools are missing. Default `true`.
    #[serde(default = "default_true")]
    pub inherit_user_mcp: bool,
    /// Largest gateway tool result (estimated tokens) handed to the agent as is. A
    /// larger result is written to a file and replaced by a short summary and the
    /// path. `None`: [`DEFAULT_MAX_TOOL_RESULT_TOKENS`]; `0`: never spill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_result_tokens: Option<u32>,
    /// Audit loop settings (`[audit]` table): hint cadence, token limit of audit
    /// sessions, check timeouts. Omitted while all are at their defaults.
    #[serde(default, skip_serializing_if = "is_default_audit")]
    pub audit: AuditSettings,
    /// Pair and Implementer work sessions let the backend's own classifier decide what
    /// the working agreement would otherwise ask about (Claude Code: `--permission-mode
    /// auto`). Deny rules, explicit ask rules, edit checks and review are unchanged.
    /// `session.start` can override it per session. Default `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub permission_classifier: bool,
    /// Shell command run in every new session worktree before the agent starts, e.g.
    /// `npm ci --prefer-offline` (`cmd.exe` on Windows, `bash` elsewhere). A failure
    /// does not stop the session; the agent is told. `None`: nothing runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_setup: Option<String>,
    /// Timeout of [`Self::worktree_setup`] in seconds. `None`:
    /// [`DEFAULT_WORKTREE_SETUP_TIMEOUT_SECS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_setup_timeout_secs: Option<u32>,
    /// When the base branch moves and an open changeset newly stops merging cleanly while
    /// its session is idle, the core sends the session the "Resolve in session" request on
    /// its own (`review.resolve_conflicts`). Off: only the inbox item. Default `true`.
    #[serde(default = "default_true")]
    pub auto_resolve_conflicts: bool,
    /// After `proposal.decide` applied an accepted proposal to the checkout, commit exactly
    /// the files it wrote (as the repo user, `Driver: apply proposal "<title>"`) when the
    /// checkout is on the sessions' target branch and none of those files had uncommitted
    /// changes; then bring idle worktree sessions on that branch up to date. Default `true`.
    #[serde(default = "default_true")]
    pub commit_accepted_proposals: bool,
    /// What the core does when a usage limit stops a session's turn: `off` (only offer
    /// it), `resume` (resume the session at the reset), `snooze` (quiet until the reset,
    /// then say so). Default `off`.
    #[serde(default, skip_serializing_if = "is_default_limit_action")]
    pub usage_limit_action: LimitAction,
    /// Keep the computer from going to sleep while one of the project's sessions works or
    /// has a resume armed for the reset of a usage limit (Windows only; released about two
    /// minutes after the last one stops). Default `true`.
    #[serde(default = "default_true")]
    pub keep_awake: bool,
    /// Extra instructions for the review guide (`review.write_guide`), added to the core's
    /// own, e.g. what this project's reviewers care about. `None`: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_guide_instructions: Option<String>,
    /// Shell command run in an Implementer's worktree when its work is settled (its
    /// changeset merged, or its card sent to done), before the worktree is removed, e.g.
    /// `docker compose down`. Same shells as [`Self::worktree_setup`]; at most five
    /// minutes; one at a time across the core. A failure is recorded, nothing else.
    /// `None`: nothing runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle_command: Option<String>,
    /// When the work is settled (see [`Self::settle_command`]), also stop the processes
    /// still running from the worktree (dev servers, watchers). Default `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stop_on_settle: bool,
    /// Most step sessions one orchestrator (`tool_scope: plan`) runs at once: steps
    /// in progress whose session is not finished. `None`: [`DEFAULT_PLAN_PARALLEL`].
    /// They also count against [`Self::session_cap`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_parallel: Option<u32>,
    /// The project manager (`[manager]` table): how it starts sessions, which cards it
    /// may take, its budget. Its own instructions are in `.driver/manager.md`. Omitted
    /// while all are at their defaults.
    #[serde(default, skip_serializing_if = "is_default_manager")]
    pub manager: ManagerSettings,
}

/// Default of [`ProjectSettings::plan_parallel`].
pub const DEFAULT_PLAN_PARALLEL: u32 = 3;

/// The project manager's instructions from the user, appended to its system prompt.
/// User-only, like the rest of `.driver/`.
pub const MANAGER_INSTRUCTIONS_FILE: &str = ".driver/manager.md";

/// How the project manager starts sessions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerDispatch {
    /// It starts sessions on its own (`manage.start` runs at once).
    Auto,
    /// Every `manage.start` asks the user first (a permission request in the inbox).
    #[default]
    Confirm,
    /// It starts nothing: it watches, reports and suggests which card to start.
    Off,
}

/// Which ready cards the project manager may start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerCards {
    /// Every ready card.
    #[default]
    All,
    /// Only cards an agent wrote.
    Agent,
    /// Only cards the user wrote.
    User,
}

/// Where cards the project manager creates go.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerNewCards {
    /// The backlog: the user moves them to ready before anything starts them.
    #[default]
    Backlog,
    /// Ready (or backlog, when it asks for that): it may start them itself.
    Ready,
}

/// Settings of the project manager (`[manager]` in `project.toml`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerSettings {
    /// `auto`, `confirm` (default) or `off`.
    #[serde(default)]
    pub dispatch: ManagerDispatch,
    /// Most sessions it runs at once: started by it, not finished, card in progress
    /// (work in review does not count). They also count against the session cap.
    #[serde(default = "d_manager_parallel")]
    pub parallel: u32,
    /// Which ready cards it may start: `all` (default), `agent` or `user`.
    #[serde(default)]
    pub cards: ManagerCards,
    /// Only cards whose title contains this text (any case), e.g. `[auto]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_filter: Option<String>,
    /// Where the cards it creates go: `backlog` (default) or `ready`.
    #[serde(default)]
    pub new_cards: ManagerNewCards,
    /// It starts nothing while a plan limit of the account (`usage.limits`) is at or
    /// above this share, 1 to 100. `0`: no check. Default 80.
    #[serde(default = "d_manager_budget")]
    pub budget_percent: u8,
    /// Also wake it every this many minutes while it is idle, to look at the board
    /// again. `0` (default): only when something happens.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub check_every_minutes: u32,
    /// The manager's own model and effort (else the project's defaults).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Model and effort of the sessions it starts on cards without their own (else the
    /// project's defaults).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_effort: Option<Effort>,
}

fn d_manager_parallel() -> u32 {
    2
}

fn d_manager_budget() -> u8 {
    80
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Default for ManagerSettings {
    fn default() -> Self {
        ManagerSettings {
            dispatch: ManagerDispatch::default(),
            parallel: d_manager_parallel(),
            cards: ManagerCards::default(),
            card_filter: None,
            new_cards: ManagerNewCards::default(),
            budget_percent: d_manager_budget(),
            check_every_minutes: 0,
            model: None,
            effort: None,
            session_model: None,
            session_effort: None,
        }
    }
}

fn is_default_manager(m: &ManagerSettings) -> bool {
    *m == ManagerSettings::default()
}

fn is_default_limit_action(a: &LimitAction) -> bool {
    *a == LimitAction::Off
}

/// Default of [`ProjectSettings::worktree_setup_timeout_secs`].
pub const DEFAULT_WORKTREE_SETUP_TIMEOUT_SECS: u32 = 600;

fn is_default_audit(a: &AuditSettings) -> bool {
    *a == AuditSettings::default()
}

/// Default of [`ProjectSettings::max_tool_result_tokens`].
pub const DEFAULT_MAX_TOOL_RESULT_TOKENS: u32 = 10_000;

fn default_true() -> bool {
    true
}

fn default_backend() -> BackendId {
    BackendId::claude_code()
}

fn default_preset() -> Preset {
    Preset::Implementer
}

impl Default for ProjectSettings {
    fn default() -> Self {
        ProjectSettings {
            default_backend: default_backend(),
            default_preset: default_preset(),
            default_model: None,
            default_effort: None,
            default_advisor_model: None,
            merge_style: MergeStyle::default(),
            session_cap: None,
            commit_rule: CommitRule::default(),
            inherit_user_mcp: true,
            max_tool_result_tokens: None,
            audit: AuditSettings::default(),
            permission_classifier: false,
            worktree_setup: None,
            worktree_setup_timeout_secs: None,
            auto_resolve_conflicts: true,
            commit_accepted_proposals: true,
            usage_limit_action: LimitAction::Off,
            keep_awake: true,
            review_guide_instructions: None,
            settle_command: None,
            stop_on_settle: false,
            plan_parallel: None,
            manager: ManagerSettings::default(),
        }
    }
}

/// How an approved changeset is merged into the base branch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStyle {
    /// One commit on the base branch with the card title as message (default).
    #[default]
    Squash,
    /// A merge commit that keeps the branch history (`--no-ff`).
    Merge,
}

/// Spec "Commit rule": `.driver/` is committed by default; in a shared repo it is
/// excluded locally through `.git/info/exclude`, never through `.gitignore`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitRule {
    #[default]
    Commit,
    ExcludeLocally,
}

/// `data` of an [`crate::ErrorCode::NotAGitRepo`] error.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NotAGitRepoData {
    /// The folder that was passed in.
    pub path: String,
    /// `project.init_git` would work on this folder.
    pub can_init: bool,
}
