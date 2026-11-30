//! Notifications (core → client). Sent only to connections that called `subscribe`,
//! filtered by its params. Object notifications carry the full, current object so a
//! client can replace its copy without another request.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agreement::WorkingAgreement;
use crate::audit::{CheckResult, InitOutcome, Proposal};
use crate::board::Card;
use crate::event::Event;
use crate::gateway::PluginInfo;
use crate::ids::{CardId, ChangesetId, ProjectId, SessionId};
use crate::methods::{InitStatusInfo, PluginRef};
use crate::inbox::InboxItem;
use crate::mcp::{McpRef, McpServerInfo};
use crate::permission::PermissionRequest;
use crate::project::Project;
use crate::question::QuestionRequest;
use crate::review::Changeset;
use crate::session::{LimitAction, Session, Usage};
use crate::Timestamp;

/// Ties a notification name to its params type.
pub trait NotificationMethod {
    const NAME: &'static str;
    type Params: Serialize + DeserializeOwned + Send + 'static;
}

macro_rules! notifications {
    ($( $(#[$doc:meta])* $ty:ident = $name:literal ($params:ty); )*) => {
        $(
            $(#[$doc])*
            #[derive(Clone, Copy, Debug)]
            pub struct $ty;
            impl NotificationMethod for $ty {
                const NAME: &'static str = $name;
                type Params = $params;
            }
        )*
        /// Every notification name.
        pub const ALL: &[&str] = &[$($name),*];
    };
}

notifications! {
    /// A new event-log entry. Only with `subscribe { events: true }`.
    EventAppended = "event" (EventParams);
    SessionUpdated = "session.updated" (Session);
    CardUpdated = "card.updated" (CardParams);
    CardDeleted = "card.deleted" (CardDeletedParams);
    ChangesetUpdated = "changeset.updated" (Changeset);
    /// A request waits for the user.
    PermissionRequested = "permission.requested" (PermissionRequest);
    /// A request was decided or cancelled.
    PermissionResolved = "permission.resolved" (PermissionRequest);
    /// The agent asked the user a question (or presented a plan); it waits.
    QuestionRequested = "question.requested" (QuestionRequest);
    /// A question was answered, skipped or withdrawn.
    QuestionResolved = "question.resolved" (QuestionRequest);
    InboxUpdated = "inbox.updated" (InboxItem);
    ProjectUpdated = "project.updated" (Project);
    AgreementUpdated = "agreement.updated" (AgreementParams);
    /// The core is exiting; the connection closes next. Reconnect (starting a core if
    /// none answers), `initialize`, `subscribe`, then `project.snapshot` per open
    /// project and `session.transcript { after_seq }` for open transcripts.
    CoreShutdown = "core.shutdown" (ShutdownParams);
    /// This connection fell behind and `missed` notifications were dropped. Call
    /// `project.snapshot` for each shown project (replace local copies) and
    /// `session.transcript { after_seq: <last seq seen> }` for open transcripts.
    Lagged = "lagged" (LaggedParams);
    /// A plugin was detected or changed state, tools or files.
    PluginUpdated = "plugin.updated" (PluginInfo);
    /// A plugin's folder is gone (deleted, or `plugin.remove`).
    PluginRemoved = "plugin.removed" (PluginRef);
    /// The plugin's code changed and its server restarted: fetch open panels again
    /// (`panel.fetch`).
    PanelReload = "panel.reload" (PluginRef);
    /// The agent called a plugin tool through the gateway. Panels of that plugin
    /// (the one showing `resource_uri` first) receive it as MCP Apps
    /// `ui/notifications/tool-input` + `tool-result`.
    PanelToolResult = "panel.tool_result" (PanelToolResultParams);
    /// A panel offered text for a session (`panel.message`). Put it into the session's
    /// message field as a draft; it is never sent on its own.
    SessionDraft = "session.draft" (SessionDraftParams);
    /// A proposal was created, decided or applied (full current object).
    ProposalUpdated = "proposal.updated" (ProposalUpdatedParams);
    /// Project checks started or finished on a changeset (or, without
    /// `changeset_id`, on the user's checkout).
    ChecksUpdated = "checks.updated" (ChecksUpdatedParams);
    /// Project or library skills changed (proposal applied, `skill.*`).
    SkillUpdated = "skill.updated" (SkillUpdatedParams);
    /// Skills, guidelines, checks, the manual guide or the rendered `CLAUDE.md` block
    /// changed: views showing them refetch.
    InstructionsUpdated = "instructions.updated" (InstructionsUpdatedParams);
    /// The project's init state changed; with `outcome` once the init session
    /// submitted (waits for `init.apply`).
    InitUpdated = "init.updated" (InitUpdatedParams);
    /// The answer to a `/btw` side question (`session.btw`), or why there is none.
    BtwDone = "btw.done" (BtwDoneParams);
    /// An armed usage-limit timer fired (`session.limit_action`): the session was
    /// resumed, or (snooze) it can continue now, or it was skipped and why.
    SessionLimitReset = "session.limit_reset" (SessionLimitResetParams);
    /// A review guide was written (`review.write_guide`), or why not.
    ReviewGuideDone = "review.guide_done" (ReviewGuideDoneParams);
    /// An external MCP server of the project changed state, tools, cost or definition.
    McpUpdated = "mcp.updated" (McpServerInfo);
    /// A server definition is gone for this project (`mcp.remove`, rejected request).
    McpRemoved = "mcp.removed" (McpRef);
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProposalUpdatedParams {
    pub project_id: ProjectId,
    pub proposal: Proposal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChecksUpdatedParams {
    pub project_id: ProjectId,
    #[serde(default)]
    pub changeset_id: Option<ChangesetId>,
    /// Changeset revision the results belong to.
    #[serde(default)]
    pub revision: Option<u32>,
    /// `true` when the run started, `false` with the results when it finished.
    pub running: bool,
    #[serde(default)]
    pub results: Option<Vec<CheckResult>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillUpdatedParams {
    pub project_id: ProjectId,
    /// Skills that changed (empty: refetch all).
    #[serde(default)]
    pub names: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InstructionsUpdatedParams {
    pub project_id: ProjectId,
    /// Repository-relative paths written, e.g. `CLAUDE.md`, `.driver/skills/x/SKILL.md`.
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InitUpdatedParams {
    pub project_id: ProjectId,
    pub status: InitStatusInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<InitOutcome>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PanelToolResultParams {
    pub project_id: ProjectId,
    pub plugin: String,
    /// The server's own tool name.
    pub tool: String,
    /// The tool's `_meta.ui.resourceUri`, if it declares one.
    #[serde(default)]
    pub resource_uri: Option<String>,
    #[serde(default)]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub arguments: Value,
    /// The server's MCP `CallToolResult` (before spilling).
    pub result: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionDraftParams {
    pub project_id: ProjectId,
    #[serde(default)]
    pub session_id: Option<SessionId>,
    pub plugin: String,
    #[serde(default)]
    pub panel: Option<String>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventParams {
    pub event: Event,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardParams {
    pub project_id: ProjectId,
    pub card: Card,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardDeletedParams {
    pub project_id: ProjectId,
    pub card_id: CardId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgreementParams {
    pub project_id: ProjectId,
    pub agreement: WorkingAgreement,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShutdownParams {
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LaggedParams {
    pub missed: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionLimitResetParams {
    pub project_id: ProjectId,
    pub session_id: SessionId,
    pub action: LimitAction,
    pub resets_at: Timestamp,
    /// `resumed`, `ready` (snooze), `skipped` or `failed`.
    pub outcome: String,
    /// Why it was skipped or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewGuideDoneParams {
    pub project_id: ProjectId,
    pub changeset_id: ChangesetId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BtwDoneParams {
    pub project_id: ProjectId,
    pub session_id: SessionId,
    pub btw_id: String,
    /// The answer (markdown); empty on error.
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
