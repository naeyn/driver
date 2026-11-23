//! Inbox (spec: permission requests, questions, leftovers, failed sessions, plugin
//! activation, proposals, audit hints, token gates and init outcomes).

use serde::{Deserialize, Serialize};

use crate::audit::{Hint, Proposal, TokenGateStatus};
use crate::gateway::PluginRequest;
use crate::mcp::McpServerRequest;
use crate::ids::{CardId, ChangesetId, InboxItemId, PermissionRequestId, ProjectId, SessionId};
use crate::question::QuestionRequest;
use crate::Timestamp;

/// What an inbox item is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxKind {
    /// Answer with `permission.answer`; resolves itself when the request is decided
    /// or cancelled.
    PermissionRequest,
    /// Worktree, branch or ref found on disk with work that exists nowhere else.
    Leftover,
    /// A session failed.
    SessionFailed,
    /// A queued changeset no longer merges cleanly.
    NeedsUpdate,
    /// Something the user should know, e.g. `agreement.toml` was changed outside the
    /// app and reverted.
    Notice,
    /// A plugin waits for activation (new, or its server command or capabilities
    /// changed). `plugin` carries manifest, capabilities and code files. Answer with
    /// `plugin.activate` (resolves the item) or `inbox.resolve dismiss` (the plugin
    /// stays pending).
    PluginActivation,
    /// The audit noticed something worth an audit session. `hint` carries the trigger
    /// and the evidence. Actions: `start_audit` (starts an audit session on the hint),
    /// `dismiss` (not raised again until new evidence turns up).
    Hint,
    /// A proposed change to a skill, guideline, check, the manual guide or the
    /// working agreement, with evidence and context cost (`proposal`). Actions:
    /// `accept`, `reject`; or `proposal.decide` (also takes edited content). The item
    /// resolves itself when the proposal is decided.
    Proposal,
    /// An audit or init session reached its token limit and paused (`token_gate`).
    /// Actions: `continue` (`audit.continue`), `stop` (`session.stop`).
    TokenGate,
    /// An init session's validated outcome waits for the user (`init.outcome`,
    /// `init.apply`). Resolves itself on `init.apply`.
    InitOutcome,
    /// The agent asked the user something (`question`: the questions, or the plan to
    /// approve). Answer with `question.answer`; `inbox.resolve dismiss` skips it (the
    /// agent is told the user declined to answer). Resolves itself when the question
    /// is answered, skipped or withdrawn.
    Question,
    /// An agent added an external MCP server (`mcp`: the definition and its
    /// fingerprint). Actions: `accept` (like `mcp.approve`), `reject` (removes the
    /// definition). Resolves itself when the server is approved or removed.
    McpApproval,
}

/// Actions `inbox.resolve` accepts. Each item lists the ones that apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxAction {
    /// Mark as read; nothing else happens.
    Dismiss,
    /// Leftover: keep it on disk and stop reporting it.
    Keep,
    /// Leftover: delete worktree/branch/ref. Explicit, never silent.
    Delete,
    /// Leftover: commit what is there and put it in the review queue.
    OpenAsReview,
    /// Failed or needs-update session: resume it.
    Resume,
    /// Hint: start an audit session on it (like `audit.start` with `hint_id`).
    StartAudit,
    /// Proposal: accept and apply it as proposed.
    Accept,
    /// Proposal: reject it (not raised again without new evidence).
    Reject,
    /// Token gate: extend the limit and let the session continue.
    Continue,
    /// Token gate: end the session.
    Stop,
}

/// Open or done.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxState {
    Open,
    Resolved,
}

/// Details of a leftover.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Leftover {
    /// Worktree directory, if one exists.
    #[serde(default)]
    pub worktree: Option<String>,
    /// Branch, e.g. `driver/<session-id>`.
    #[serde(default)]
    pub branch: Option<String>,
    /// Uncommitted changes in the worktree.
    pub dirty: bool,
    /// Commits not contained in the base branch.
    pub unmerged_commits: u32,
}

/// One inbox item.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InboxItem {
    pub id: InboxItemId,
    pub project_id: ProjectId,
    pub kind: InboxKind,
    pub title: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub card_id: Option<CardId>,
    #[serde(default)]
    pub changeset_id: Option<ChangesetId>,
    #[serde(default)]
    pub permission_request_id: Option<PermissionRequestId>,
    #[serde(default)]
    pub leftover: Option<Leftover>,
    /// Kind `plugin_activation`: what to approve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<PluginRequest>,
    /// Kind `hint`: the hint with its evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<Hint>,
    /// Kind `proposal`: the proposal (as raised; `proposal.get` has the current state).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<Proposal>,
    /// Kind `token_gate`: where the session stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_gate: Option<TokenGateStatus>,
    /// Kind `question`: the question as asked (`question.list` has the current state).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<QuestionRequest>,
    /// Kind `mcp_approval`: the server definition to approve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpServerRequest>,
    pub actions: Vec<InboxAction>,
    pub state: InboxState,
    #[serde(default)]
    pub resolution: Option<String>,
    pub created: Timestamp,
    #[serde(default)]
    pub resolved: Option<Timestamp>,
}
