//! Request methods (client → core).
//!
//! Each method is a marker type implementing [`Method`]. A typed client calls
//! `client.call::<methods::CardCreate>(params)`; the core dispatches on
//! [`Method::NAME`]. Missing or `null` params are treated as `{}`.

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agreement::{CompiledAgreement, PermissionRule, Preset, WorkingAgreement};
use crate::audit::{
    ApplyOutcome, CheckInfo, CheckResult, FileChange, Hint, InitOutcome, Proposal,
    ProposalContent, ProposalFile, Signal, SkillInfo, SkillScope,
};
use crate::board::{Card, CardState};
use crate::diff::Diff;
use crate::event::Event;
use crate::gateway::{
    GatewayCallParams, GatewayCallResult, GatewayDescribeParams, GatewayFindParams,
    GatewayFindResult, GatewayServedParams, LibraryPlugin, PanelContent, PanelInfo, PluginInfo,
    ToolDescription,
};
use crate::ids::*;
use crate::inbox::{InboxAction, InboxItem};
use crate::mcp::{
    McpApproveParams, McpListResult, McpRef, McpSaveParams, McpSecret, McpSecretRef,
    McpSecretSetParams, McpSecretStatusParams, McpSecretStatusResult, McpServerInfo,
    McpSetEnabledParams,
};
use crate::permission::{Behavior, PermissionRequest};
use crate::project::{MergeStyle, Project, ProjectSettings};
use crate::question::QuestionRequest;
use crate::review::{Changeset, QueueEntry, ReviewComment, ReviewGuideState};
use crate::session::{BackendInfo, Effort, HandoffBrief, LimitAction, Session, Usage, WorkspaceKind};

/// Ties a method name to its params and result types.
pub trait Method {
    const NAME: &'static str;
    type Params: Serialize + DeserializeOwned + Send + 'static;
    type Result: Serialize + DeserializeOwned + Send + 'static;
}

/// `{}`: params of methods that take none, result of methods that return nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

macro_rules! methods {
    ($( $(#[$doc:meta])* $ty:ident = $name:literal ($params:ty) -> $result:ty; )*) => {
        $(
            $(#[$doc])*
            #[derive(Clone, Copy, Debug)]
            pub struct $ty;
            impl Method for $ty {
                const NAME: &'static str = $name;
                type Params = $params;
                type Result = $result;
            }
        )*
        /// Every method name, for `driverctl methods` and for dispatch tables.
        pub const ALL: &[&str] = &[$($name),*];
    };
}

methods! {
    /// Version handshake. Call first on every connection.
    Initialize = "initialize" (InitializeParams) -> InitializeResult;
    /// Stop all sessions (processes are killed, state is kept) and exit the core.
    Shutdown = "shutdown" (Empty) -> Empty;
    /// Start receiving notifications on this connection. Calling it again replaces
    /// the filter.
    Subscribe = "subscribe" (SubscribeParams) -> SubscribeResult;
    Unsubscribe = "unsubscribe" (Empty) -> Empty;
    /// Installed backend adapters and their capabilities.
    BackendList = "backend.list" (Empty) -> BackendListResult;

    /// Open a folder as a project. Creates `.driver/` and `.driver/project.toml` when
    /// missing. Fails with `NotAGitRepo` (data: `NotAGitRepoData`) outside a git repo.
    ProjectOpen = "project.open" (ProjectOpenParams) -> Project;
    /// `git init` the folder, then open it.
    ProjectInitGit = "project.init_git" (ProjectOpenParams) -> Project;
    /// Projects known to this machine, open or not.
    ProjectList = "project.list" (Empty) -> ProjectListResult;
    ProjectGet = "project.get" (ProjectRef) -> Project;
    /// Rewrite `.driver/project.toml` (and apply the commit rule).
    ProjectUpdateSettings = "project.update_settings" (ProjectUpdateSettingsParams) -> Project;
    /// Stop the project's sessions and close it. State stays on disk.
    ProjectClose = "project.close" (ProjectRef) -> Empty;
    /// Everything a client shows for a project in one round trip: project (with
    /// settings), cards, sessions, review queue, open inbox items, pending permission
    /// requests and the event-log position. With `path` it opens the project first
    /// (like `project.open`). Also the way to resynchronize after `lagged`.
    ProjectSnapshot = "project.snapshot" (ProjectSnapshotParams) -> ProjectSnapshotResult;

    CardList = "card.list" (CardListParams) -> CardListResult;
    CardGet = "card.get" (CardRef) -> Card;
    CardCreate = "card.create" (CardCreateParams) -> Card;
    /// Change title, description or acceptance notes.
    CardUpdate = "card.update" (CardUpdateParams) -> Card;
    /// Move to another column and/or position. Clients act for the user, so `done` is
    /// allowed here. Without `index` the card goes to the end of the column (a no-op
    /// when it is already in that column).
    CardMove = "card.move" (CardMoveParams) -> Card;
    CardDelete = "card.delete" (CardRef) -> Empty;

    /// The agreement and its compilation for the project's default preset.
    AgreementGet = "agreement.get" (ProjectRef) -> AgreementView;
    /// Replace the agreement. Applies to sessions started afterwards.
    AgreementSet = "agreement.set" (AgreementSetParams) -> AgreementView;
    /// Compile the agreement for a preset and/or card without starting a session.
    AgreementCompile = "agreement.compile" (AgreementCompileParams) -> CompiledAgreement;

    /// Start a session on a card or free-standing. Moves the card to `in_progress`;
    /// an Implementer gets its own worktree and branch. The card text (and `prompt`)
    /// is sent as the first message. The params object may also carry the fields of
    /// [`crate::gateway::SessionStartExtra`] (`cards: "create"` for reverse mode,
    /// `tool_scope`).
    SessionStart = "session.start" (SessionStartParams) -> Session;
    SessionList = "session.list" (SessionListParams) -> SessionListResult;
    SessionGet = "session.get" (SessionRef) -> Session;
    /// Send a message, optionally with images. Resumes the backend when no process is
    /// live.
    SessionSend = "session.send" (SessionSendParams) -> Session;
    /// Where an image blob ([`crate::ImageRef`]) is stored, for a client on the same
    /// machine. `NotFound` when no blob has that hash.
    BlobPath = "blob.path" (BlobPathParams) -> BlobPathResult;
    /// End the running turn; the session stays resumable.
    SessionInterrupt = "session.interrupt" (SessionRef) -> Session;
    /// End the session: kill the backend, mark it finished. A worktree with work in it
    /// stays until its changeset is merged or discarded.
    SessionStop = "session.stop" (SessionStopParams) -> Session;
    /// Restart the backend of a failed, interrupted or not-live session via the
    /// backend's resume, optionally sending `text`.
    SessionResume = "session.resume" (SessionResumeParams) -> Session;
    /// Interrupt and hand the workspace to the user. Returns the handoff brief.
    SessionTakeOver = "session.take_over" (SessionRef) -> HandoffBrief;
    /// Resume after a takeover; the agent is told what the user changed (from git).
    SessionHandBack = "session.hand_back" (SessionHandBackParams) -> Session;
    /// The handoff brief without taking over.
    SessionBrief = "session.brief" (SessionRef) -> HandoffBrief;
    /// Recorded events of one session, for replay by a late client.
    SessionTranscript = "session.transcript" (SessionTranscriptParams) -> EventPage;
    /// Change the model, effort and/or advisor model of a session. They apply from the next message:
    /// an idle backend process is restarted through the backend's resume before it;
    /// a running turn finishes with the old values.
    SessionSetOptions = "session.set_options" (SessionSetOptionsParams) -> Session;

    /// Quick chat: the project's active chat (`chat: null` while it is empty).
    QuickGet = "quick.get" (ProjectRef) -> QuickGetResult;
    /// Send a message to the active quick chat, creating it (and starting the backend)
    /// on the first message. `model`/`effort`/`advisor_model` set the chat's options (absent:
    /// unchanged; for a new chat the project's defaults).
    QuickSend = "quick.send" (QuickSendParams) -> Session;
    /// Archive the active chat (its process is shut down) and start an empty one.
    QuickNew = "quick.new" (ProjectRef) -> Empty;
    /// The active chat and the archived ones, newest first.
    QuickList = "quick.list" (ProjectRef) -> QuickListResult;
    /// Make an archived chat the active one again (the current one is archived).
    QuickOpen = "quick.open" (QuickOpenParams) -> Session;

    /// Permission requests, pending ones by default.
    PermissionList = "permission.list" (PermissionListParams) -> PermissionListResult;
    /// Decide a pending request. Unblocks the agent.
    PermissionAnswer = "permission.answer" (PermissionAnswerParams) -> PermissionRequest;

    /// Questions the agent asked (`AskUserQuestion`, plan approval), pending ones by
    /// default.
    QuestionList = "question.list" (QuestionListParams) -> QuestionListResult;
    /// User only. Answer a pending question, or skip it (`skip: true`: the agent is
    /// told the user declined to answer). Unblocks the agent.
    QuestionAnswer = "question.answer" (QuestionAnswerParams) -> QuestionRequest;

    /// Used by `driver-core mcp-bridge`: a backend asks for permission. Blocks until
    /// decided by a rule or by the user.
    BridgePermission = "bridge.permission" (BridgePermissionParams) -> BridgePermissionResult;
    /// Used by `driver-core mcp-bridge`: the backend withdrew a request.
    BridgeCancel = "bridge.cancel" (BridgeCancelParams) -> Empty;
    /// Used by `driver-core mcp-bridge`: `driver find`. Tools the session can see,
    /// best match first.
    BridgeGatewayFind = "bridge.gateway.find" (GatewayFindParams) -> GatewayFindResult;
    /// Used by `driver-core mcp-bridge`: `driver describe`. Full schema of one tool.
    BridgeGatewayDescribe = "bridge.gateway.describe" (GatewayDescribeParams) -> ToolDescription;
    /// Used by `driver-core mcp-bridge`: `driver call`. The core checks the call
    /// against the session's preset and runs it. Tool failures come back as
    /// `is_error: true`, not as an RPC error.
    BridgeGatewayCall = "bridge.gateway.call" (GatewayCallParams) -> GatewayCallResult;
    /// Used by `driver-core mcp-bridge`: it served its tool list (records the standing
    /// cost of the `driver` tool).
    BridgeGatewayServed = "bridge.gateway.served" (GatewayServedParams) -> Empty;

    /// Plugins of an open project, in folder-name order.
    PluginList = "plugin.list" (ProjectRef) -> PluginListResult;
    PluginGet = "plugin.get" (PluginRef) -> PluginInfo;
    /// User only (never reachable from the gateway). Approve the plugin's server
    /// command and capabilities as they are now and start it. Also re-enables a
    /// disabled plugin and restarts a failed one. Resolves its activation inbox item.
    PluginActivate = "plugin.activate" (PluginActivateParams) -> PluginInfo;
    /// Stop the server and keep it off until `plugin.activate`.
    PluginDisable = "plugin.disable" (PluginRef) -> PluginInfo;
    /// Restart an active or failed plugin's server (resets the crash backoff).
    PluginRestart = "plugin.restart" (PluginRef) -> PluginInfo;
    /// Stop the server, forget the approval and move the folder out of the checkout
    /// to `<appdata>/projects/<id>/removed-plugins/<name>-<time>/`.
    PluginRemove = "plugin.remove" (PluginRef) -> Empty;
    /// The personal library (`<appdata>/library/plugins/`). With `project_id`, each
    /// entry says whether the project has it and whether the library copy is newer.
    PluginLibraryList = "plugin.library.list" (PluginLibraryListParams) -> PluginLibraryListResult;
    /// Copy the project's plugin into the library (replacing a library copy).
    PluginLibraryPromote = "plugin.library.promote" (PluginRef) -> LibraryPlugin;
    /// Copy a library plugin into the project's `.driver/plugins/<name>/`. Fails with
    /// `InvalidState` when the project already has one (use `plugin.library.update`).
    /// The copy is detected like any new plugin: pending until activated.
    PluginLibraryAdd = "plugin.library.add" (PluginRef) -> PluginInfo;
    /// Replace the project's copy with the library's. A running plugin restarts; a
    /// changed command or capabilities make it pending.
    PluginLibraryUpdate = "plugin.library.update" (PluginRef) -> PluginInfo;
    /// One file of a plugin folder, for the code viewer of an activation request.
    /// Fails with `PluginChanged` when the file no longer matches the hash the user is
    /// looking at (`hash`, else the pending request's, else `plugin.get`'s).
    PluginFileGet = "plugin.file" (PluginFileParams) -> PluginFileResult;

    /// Panels of the project's plugins (`available` for active ones).
    PanelList = "panel.list" (ProjectRef) -> PanelListResult;
    /// A panel's HTML through the plugin's `resources/read`, with the CSP to enforce.
    PanelFetch = "panel.fetch" (PanelFetchParams) -> PanelContent;
    /// Proxy a panel's `tools/call` to its own plugin. Only tools whose visibility
    /// includes `app`. Returns the server's MCP `CallToolResult` unchanged.
    PanelCallTool = "panel.call_tool" (PanelCallToolParams) -> Value;
    /// Proxy a panel's `resources/read` to its own plugin. Returns the server's MCP
    /// `ReadResourceResult` unchanged.
    PanelReadResource = "panel.read_resource" (PanelReadResourceParams) -> Value;
    /// A panel offers text for a session (MCP Apps `ui/message`). Recorded and sent
    /// to clients as a `session.draft` notification; never sent to the agent.
    PanelMessage = "panel.message" (PanelMessageParams) -> Empty;

    /// Changesets waiting for review (and, with `include_final`, merged/discarded).
    ReviewQueue = "review.queue" (ReviewQueueParams) -> ReviewQueueResult;
    ReviewGet = "review.get" (ChangesetRef) -> Changeset;
    /// Diff of the changeset against its merge base.
    ReviewDiff = "review.diff" (ChangesetRef) -> Diff;
    /// The changeset's stored review guide, whether it is stale, being written or failed.
    ReviewGuideGet = "review.guide" (ChangesetRef) -> ReviewGuideState;
    /// Start writing (or rewriting) the review guide. Replies at once with `writing: true`;
    /// `review.guide_done` follows.
    ReviewWriteGuide = "review.write_guide" (ChangesetRef) -> ReviewGuideState;
    /// Request changes: the comments go to the same session as its next message.
    ReviewComments = "review.comment" (ReviewCommentParams) -> Changeset;
    /// Replace a file's content in the changeset; recorded as the user's own commit.
    /// Bumps `revision`.
    ReviewEdit = "review.edit" (ReviewEditParams) -> Changeset;
    /// Replace a range of lines (new side of the diff) in the changeset; recorded as
    /// the user's own commit. Fails with `StaleEdit` when the file no longer has
    /// `expected_old_lines` there. Bumps `revision`.
    ReviewEditLines = "review.edit_lines" (ReviewEditLinesParams) -> Changeset;
    /// Approve and merge into the base branch in the user's checkout. Removes the
    /// worktree and branch, finishes the session, moves the card to `done`, and
    /// re-tests the rest of the queue.
    ReviewApprove = "review.approve" (ReviewApproveParams) -> Changeset;
    /// Discard. The commits stay under a hidden ref for 7 days; worktree and branch
    /// are removed; the card goes back to `ready`.
    ReviewDiscard = "review.discard" (ReviewDiscardParams) -> Changeset;
    /// Resume the changeset's session and ask it to rebase onto the base branch.
    ReviewRequestUpdate = "review.request_update" (ReviewRequestUpdateParams) -> Session;
    /// For a changeset that no longer merges cleanly: re-test it, then resume its
    /// session (as `session.resume` with a message) asking it to merge the base branch
    /// in, resolve the conflicting files keeping both sides' intent, run the project's
    /// checks or tests and end its turn, so a new revision lands in review.
    ReviewResolveConflicts = "review.resolve_conflicts" (ReviewResolveConflictsParams) -> Session;

    InboxList = "inbox.list" (InboxListParams) -> InboxListResult;
    InboxResolve = "inbox.resolve" (InboxResolveParams) -> InboxItem;

    /// Raw event log query.
    EventsQuery = "events.query" (EventsQueryParams) -> EventPage;

    // --- audit loop (all user-only; agents reach none of these) ---

    /// Proposals of a project, newest first. Pending only unless `include_decided`.
    ProposalList = "proposal.list" (ProposalListParams) -> ProposalListResult;
    ProposalGet = "proposal.get" (ProposalRef) -> Proposal;
    /// Accept (optionally with edited `content`) or reject a pending proposal. Accept
    /// writes the change (backups of overwritten files are kept in app data), then
    /// re-renders the guideline block in `CLAUDE.md` and re-places skills under
    /// `.claude/skills/`. Errors: `ProposalInvalid` (edited content fails
    /// validation), `ProposalStale` (the target changed since), `InvalidState` (not
    /// pending). Sends `proposal.updated` and resolves the proposal's inbox item.
    ProposalDecide = "proposal.decide" (ProposalDecideParams) -> ProposalDecideResult;
    /// Computes audit signals from the event log without raising anything.
    AuditSignals = "audit.signals" (ProjectRef) -> AuditSignalsResult;
    /// Runs the hint check now (regardless of `hint_every_sessions`) and raises new
    /// hints as inbox items. Also raises model-free proposals (unused skills, rules a
    /// check enforces).
    AuditCheck = "audit.check" (ProjectRef) -> AuditCheckResult;
    /// Starts an audit session: read-only (Advisor-like, no file writes), tool scope
    /// `audit`. With `reference_repo`: an extraction session over that repository's
    /// instruction files instead of the event log.
    AuditStart = "audit.start" (AuditStartParams) -> Session;
    /// Lets an audit or init session paused at its token limit continue (the limit is
    /// extended) and resumes it. `session.stop` ends it instead.
    AuditContinue = "audit.continue" (SessionRef) -> Session;
    /// Project checks (`.driver/checks/`) with their latest result on the checkout.
    CheckList = "check.list" (ProjectRef) -> CheckListResult;
    /// Runs the project checks now: on a changeset's worktree (stored on the changeset,
    /// `checks.updated`) or, without `changeset_id`, on the user's checkout.
    CheckRun = "check.run" (CheckRunParams) -> CheckRunResult;
    /// Guideline files (`.driver/guidelines/`) and the block rendered from them.
    GuidelineList = "guideline.list" (ProjectRef) -> GuidelineListResult;
    /// `.driver/manual.md`, if it exists.
    ManualGet = "manual.get" (ProjectRef) -> ManualGetResult;
    /// Creates `.driver/manual.md` from the template (build commands, layout, checks)
    /// when it does not exist; returns it either way. Agents change it only through
    /// proposals.
    ManualEnsure = "manual.ensure" (ProjectRef) -> ManualInfo;
    /// Project skills (`.driver/skills/`) and library skills, with usage, cost and
    /// pending proposals.
    SkillList = "skill.list" (ProjectRef) -> SkillListResult;
    /// The files of one skill folder with their text, `SKILL.md` first.
    SkillGet = "skill.get" (SkillGetParams) -> SkillGetResult;
    /// Copies a project skill into the library.
    SkillPromote = "skill.promote" (SkillRef) -> SkillChangeResult;
    /// Copies a library skill into the project. `AlreadyExists` if the project has one.
    SkillLibraryAdd = "skill.library.add" (SkillRef) -> SkillChangeResult;
    /// Replaces the project copy with the library copy.
    SkillLibraryUpdate = "skill.library.update" (SkillRef) -> SkillChangeResult;
    /// Writes a project skill (the user's own edit): `content` is `SKILL.md`, `files`
    /// replace the other files of the folder when given. Re-places skills.
    SkillSave = "skill.save" (SkillSaveParams) -> SkillChangeResult;
    /// Deletes a project skill folder (and its placed copy under `.claude/skills/`).
    SkillRemove = "skill.remove" (SkillRef) -> SkillChangeResult;
    /// What an import of the Claude Code CLI history would read; no model call.
    InitPreview = "init.preview" (InitPreviewParams) -> InitPreviewResult;
    /// Starts the init session (tool scope `init`, read-only) over the CLI history
    /// minus `exclude`. Nothing is created until `init.apply`.
    InitStart = "init.start" (InitStartParams) -> Session;
    InitStatus = "init.status" (ProjectRef) -> InitStatusInfo;
    /// The validated outcome of the last init session, once it submitted.
    InitOutcomeGet = "init.outcome" (ProjectRef) -> InitOutcomeResult;
    /// Creates the chosen cards (indices into `outcome.cards` and
    /// `outcome.plugin_suggestions`). Skill proposals of the outcome are ordinary
    /// proposals (inbox, `proposal.decide`).
    InitApply = "init.apply" (InitApplyParams) -> InitApplyResult;

    /// `/btw`: a side question about a session. The core forks the session's backend
    /// conversation read-only (it never changes the session or its transcript) and
    /// answers with `btw.done`. Works while the session is idle or mid-turn.
    SessionBtw = "session.btw" (SessionBtwParams) -> SessionBtwResult;
    /// What happens at the reset of the usage limit that stopped the session's last
    /// turn (`session.usage_limit`): `resume` arms a timer that resumes the session at
    /// `fire_at`, `snooze` one that only says it can continue, `off` disarms it.
    /// `invalid_state` when no usage limit stopped the session.
    SessionLimitAction = "session.limit_action" (SessionLimitActionParams) -> Session;
    /// "Edit from here": put an implementer worktree's files back to the state before
    /// user message `seq` (the previous turn's checkpoint, or the base commit for the
    /// first message) and, where the backend can, resume the conversation at that turn.
    /// Returns the message text as a draft. `invalid_state` for shared checkouts (Pair,
    /// Advisor), a busy or finished session, background tasks, a settled changeset or
    /// a missing checkpoint.
    SessionEditFrom = "session.edit_from" (SessionEditFromParams) -> SessionEditFromResult;
    /// Where context tokens went, per project or per session: shares by source, tool
    /// rows, tools described but never called, the result budget, backend totals.
    /// Computed from the event log on request.
    UsageSummaryGet = "usage.summary" (UsageSummaryParams) -> UsageSummary;
    /// The account's plan limits as the backend reports them (share used of the current
    /// session window and of the week, and when each resets). Answered from a cache a few
    /// minutes old at most unless `refresh`; asking the backend takes a few seconds.
    UsageLimitsGet = "usage.limits" (UsageLimitsParams) -> UsageLimits;
    /// Start the project manager (user only): an advisor session in the checkout,
    /// without a card, `tool_scope: manage`, one open per project (`invalid_state`
    /// otherwise). Model and effort from `[manager]`, else the project's defaults.
    /// Stop it with `session.stop`; the sessions it started keep running.
    ManagerStart = "manager.start" (ManagerStartParams) -> Session;
    /// The project manager's instructions (`.driver/manager.md`) and its open session.
    ManagerGet = "manager.get" (ProjectRef) -> ManagerInfo;
    /// Replace `.driver/manager.md` (user only; empty text deletes the file). An open
    /// manager reads it at its next start or resume.
    ManagerSave = "manager.save" (ManagerSaveParams) -> ManagerInfo;
    /// External MCP servers (user only). Global and project servers as seen from the
    /// project, with state, tools and cost.
    McpList = "mcp.list" (ProjectRef) -> McpListResult;
    /// Add or replace a server definition in `scope`. Saved by the user = approved.
    McpSave = "mcp.save" (McpSaveParams) -> McpServerInfo;
    /// Delete a definition (`scope`, default: the project's, else the global one) and
    /// stop its server. Resolves a pending approval.
    McpRemove = "mcp.remove" (McpRef) -> Empty;
    /// Switch a server on or off in this project (a global one only here).
    McpSetEnabled = "mcp.set_enabled" (McpSetEnabledParams) -> McpServerInfo;
    /// Approve an agent-added server. Resolves its inbox item.
    McpApprove = "mcp.approve" (McpApproveParams) -> McpServerInfo;
    /// (Re)connect now and refresh the tool list: the "test" button.
    McpReconnect = "mcp.reconnect" (McpRef) -> McpServerInfo;
    /// Store a secret in the OS keychain. Write-only: no method returns a value.
    McpSecretSet = "mcp.secret_set" (McpSecretSetParams) -> McpSecret;
    McpSecretDelete = "mcp.secret_delete" (McpSecretRef) -> McpSecret;
    /// Which of these secrets are set.
    McpSecretStatus = "mcp.secret_status" (McpSecretStatusParams) -> McpSecretStatusResult;
}

// ---------------------------------------------------------------------------
// core

/// `initialize` params. The credentials are optional extra fields of the same object,
/// described by [`InitializeAuth`] (kept out of this struct so existing struct literals
/// stay valid).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InitializeParams {
    pub protocol_version: u32,
    pub client_name: String,
    #[serde(default)]
    pub client_version: Option<String>,
}

/// Optional credential fields of the `initialize` params object, next to the fields of
/// [`InitializeParams`]:
///
/// * `token`: the content of `<data_dir>/core.token` ([`crate::transport::TOKEN_FILE`]).
///   Makes the connection a user client (role [`CallerRole::User`]).
/// * `bridge_secret`: the per-session secret the core passes to its `mcp-bridge` in
///   [`crate::transport::BRIDGE_SECRET_ENV`]. Makes the connection a bridge (role
///   [`CallerRole::Bridge`]) that may call only `bridge.*` for that session.
///
/// A wrong or missing credential does not fail `initialize` (the result still carries
/// `data_dir`, so a client can find the token file); every later call except
/// `initialize` then fails with `Forbidden`. `initialize` may be sent again on the same
/// connection with a credential; the role is replaced.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeAuth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_secret: Option<String>,
}

/// What a connection may do, decided by the credential sent in `initialize`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerRole {
    /// No valid credential: only `initialize` is allowed.
    #[default]
    Unauthenticated,
    /// Valid caller token: every method except `bridge.*`.
    User,
    /// Valid bridge secret: only `bridge.*` for its own session.
    Bridge,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InitializeResult {
    pub protocol_version: u32,
    /// `driver-core` crate version.
    pub core_version: String,
    pub pid: u32,
    /// App-data root (`<data_dir>/agentic-driver`).
    pub data_dir: String,
    /// Socket name the core listens on.
    pub socket: String,
    pub backends: Vec<BackendInfo>,
    /// The role this connection has after this call.
    #[serde(default)]
    pub role: CallerRole,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SubscribeParams {
    /// Only these projects; `None` = all.
    #[serde(default)]
    pub project_ids: Option<Vec<ProjectId>>,
    /// Also send `event` notifications (high volume). Object notifications
    /// (`session.updated`, `card.updated`, ...) are always sent.
    #[serde(default)]
    pub events: bool,
    /// Restrict `event` notifications to these sessions; `None` = all.
    #[serde(default)]
    pub session_ids: Option<Vec<SessionId>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SubscribeResult {
    /// Last event seq per open project at subscription time.
    pub last_seq: BTreeMap<ProjectId, i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BackendListResult {
    pub backends: Vec<BackendInfo>,
}

// ---------------------------------------------------------------------------
// project

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectOpenParams {
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectRef {
    pub project_id: ProjectId,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectListResult {
    pub projects: Vec<Project>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectUpdateSettingsParams {
    pub project_id: ProjectId,
    pub settings: ProjectSettings,
}

/// Exactly one of `project_id` and `path`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectSnapshotParams {
    /// An open project.
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    /// A folder: opened like `project.open` first (same errors, e.g. `NotAGitRepo`).
    #[serde(default)]
    pub path: Option<String>,
    /// Also finished/failed sessions and merged/discarded changesets.
    #[serde(default)]
    pub include_final: bool,
}

/// Result of `project.snapshot`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectSnapshotResult {
    /// Includes `settings`.
    pub project: Project,
    /// Sorted like `card.list`.
    pub cards: Vec<Card>,
    /// Like `session.list` for the project (non-final unless `include_final`).
    pub sessions: Vec<Session>,
    /// Like `review.queue`.
    pub queue: Vec<QueueEntry>,
    /// Open inbox items.
    pub inbox: Vec<InboxItem>,
    /// Pending permission requests.
    pub permissions: Vec<PermissionRequest>,
    /// Pending questions.
    #[serde(default)]
    pub questions: Vec<QuestionRequest>,
    /// Highest event seq in the project's log when the snapshot was taken. Events of
    /// the snapshot's objects up to here are reflected; fetch transcripts with
    /// `after_seq` and de-duplicate `event` notifications by `seq`.
    pub last_seq: i64,
}

// ---------------------------------------------------------------------------
// board

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardListParams {
    pub project_id: ProjectId,
    /// Only cards in this column.
    #[serde(default)]
    pub state: Option<CardState>,
    /// Only the children of this card (its plan), in dependency order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<CardId>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CardListResult {
    pub cards: Vec<Card>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardRef {
    pub project_id: ProjectId,
    pub card_id: CardId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardCreateParams {
    pub project_id: ProjectId,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub acceptance: String,
    /// Initial column; default `backlog`. `done` is not allowed.
    #[serde(default)]
    pub state: Option<CardState>,
    /// Cards this one depends on (see [`Card::depends_on`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<CardId>,
    /// The card this one is part of (see [`Card::parent`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<CardId>,
    /// See [`Card::model`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// See [`Card::effort`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardUpdateParams {
    pub project_id: ProjectId,
    pub card_id: CardId,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub acceptance: Option<String>,
    /// Replaces the card's dependencies (`[]` clears them). Self-dependencies,
    /// unknown cards and cycles are refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<Vec<CardId>>,
    /// Sets the card's parent; `null` clears it. Unknown cards, the card itself and
    /// its descendants are refused.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
    pub parent: Option<Option<CardId>>,
    /// `null` clears it.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
    pub model: Option<Option<String>>,
    /// `null` clears it.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
    pub effort: Option<Option<Effort>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardMoveParams {
    pub project_id: ProjectId,
    pub card_id: CardId,
    pub state: CardState,
    /// 0-based position within the target column, counted without the moved card
    /// (so the index the card ends up at). Larger than the column: the end. `None`:
    /// the end of the column when the column changes, unchanged otherwise.
    #[serde(default)]
    pub index: Option<u32>,
}

// ---------------------------------------------------------------------------
// agreement

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgreementView {
    pub project_id: ProjectId,
    pub agreement: WorkingAgreement,
    /// Compiled for `agreement.preset`, no card.
    pub compiled: CompiledAgreement,
    /// Path of `agreement.toml`.
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgreementSetParams {
    pub project_id: ProjectId,
    pub agreement: WorkingAgreement,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgreementCompileParams {
    pub project_id: ProjectId,
    #[serde(default)]
    pub preset: Option<Preset>,
    #[serde(default)]
    pub card_id: Option<CardId>,
    /// Defaults to the preset's workspace kind.
    #[serde(default)]
    pub workspace: Option<WorkspaceKind>,
}

// ---------------------------------------------------------------------------
// sessions

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionStartParams {
    pub project_id: ProjectId,
    #[serde(default)]
    pub card_id: Option<CardId>,
    /// Default: the project's `default_backend`.
    #[serde(default)]
    pub backend: Option<BackendId>,
    /// Default: the card's override in the agreement, then the project's
    /// `settings.default_preset`.
    #[serde(default)]
    pub preset: Option<Preset>,
    /// Default: the project's `default_model`, then the backend's default.
    #[serde(default)]
    pub model: Option<String>,
    /// Default: the project's `default_effort`, then the backend's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Model of the backend's advisor tool (Claude Code: `--advisor`), which the agent
    /// consults at key moments. Default: the project's `default_advisor_model`, then none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_model: Option<String>,
    /// Extra text after the card text; required for a free-standing session.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Reviewer only: review this changeset (runs read-only in its worktree) instead
    /// of the user's uncommitted changes.
    #[serde(default)]
    pub review_changeset: Option<ChangesetId>,
    /// A goal for the backend to keep working toward (Claude Code: `/goal <goal>`, sent
    /// after the first turn). The shell offers the card's acceptance notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionListParams {
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub card_id: Option<CardId>,
    /// Include finished and failed sessions.
    #[serde(default)]
    pub include_final: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionListResult {
    pub sessions: Vec<Session>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionRef {
    pub session_id: SessionId,
}

/// `session.stop`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionStopParams {
    pub session_id: SessionId,
    /// Where the session's cards go when it finishes without work for review:
    /// `ready` (default), `backlog` or `done`. Ignored when the stop queues work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_to: Option<CardState>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSendParams {
    pub session_id: SessionId,
    /// May be empty when `images` is not.
    #[serde(default)]
    pub text: String,
    /// Images sent with the message (at most [`crate::MAX_IMAGES_PER_MESSAGE`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageInput>,
}

/// An image sent with a message: png, jpeg, gif or webp, at most
/// [`crate::MAX_IMAGE_BYTES`] decoded. Anything else is refused with `InvalidParams`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageInput {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub media_type: String,
    /// The bytes, standard base64.
    pub data: String,
}

/// `blob.path`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobPathParams {
    /// [`crate::ImageRef::sha256`].
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobPathResult {
    /// Absolute path of the stored file.
    pub path: String,
    pub media_type: String,
    pub size: u64,
}

/// Fields of [`SessionSetOptionsParams`]: absent leaves the value unchanged, `null`
/// goes back to the backend's default.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSetOptionsParams {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
    pub model: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
    pub effort: Option<Option<Effort>>,
    /// `null`: no advisor.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
    pub advisor_model: Option<Option<String>>,
}

/// `Option<Option<T>>` on the wire: absent = `None`, `null` = `Some(None)`.
pub mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T: Serialize, S: Serializer>(v: &Option<Option<T>>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(inner) => inner.serialize(s),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
        Option::<T>::deserialize(d).map(Some)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuickGetResult {
    /// `None` while the active chat is empty (no message sent yet).
    #[serde(default)]
    pub chat: Option<Session>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuickSendParams {
    pub project_id: ProjectId,
    /// May be empty when `images` is not.
    #[serde(default)]
    pub text: String,
    /// As in [`SessionSendParams::images`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// `Some("")` turns the advisor off; absent leaves it unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_model: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QuickListResult {
    #[serde(default)]
    pub active: Option<Session>,
    /// Archived chats, newest first.
    #[serde(default)]
    pub archived: Vec<Session>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuickOpenParams {
    pub project_id: ProjectId,
    pub session_id: SessionId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionResumeParams {
    pub session_id: SessionId,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionHandBackParams {
    pub session_id: SessionId,
    /// Added to the generated description of the user's changes.
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionTranscriptParams {
    pub session_id: SessionId,
    /// Return events with `seq > after_seq`; default 0 (from the start).
    #[serde(default)]
    pub after_seq: Option<i64>,
    /// Default 1000, max 10000.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// A page of events.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EventPage {
    pub events: Vec<Event>,
    /// Highest seq in the project's log at query time.
    pub last_seq: i64,
    /// More events match after this page.
    pub more: bool,
}

// ---------------------------------------------------------------------------
// permissions

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PermissionListParams {
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub session_id: Option<SessionId>,
    /// Include decided and cancelled requests.
    #[serde(default)]
    pub include_resolved: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PermissionListResult {
    pub requests: Vec<PermissionRequest>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PermissionAnswerParams {
    pub request_id: PermissionRequestId,
    pub behavior: Behavior,
    /// Deny: reason told to the agent.
    #[serde(default)]
    pub message: Option<String>,
    /// Allow: add a rule so the same call is not asked again in this session.
    #[serde(default)]
    pub always_allow: bool,
    /// The rule to add with `always_allow`; default: the request's first suggestion.
    #[serde(default)]
    pub rule: Option<PermissionRule>,
    /// Allow with a changed tool input.
    #[serde(default)]
    pub updated_input: Option<Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QuestionListParams {
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub session_id: Option<SessionId>,
    /// Include answered, skipped and cancelled questions.
    #[serde(default)]
    pub include_resolved: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QuestionListResult {
    pub questions: Vec<QuestionRequest>,
}

/// Answer a pending question. Without `skip`, `answers` has one entry per question,
/// in order; each picks existing option labels (at most one unless the question is
/// `multi_select`) and/or gives free text in `other`, and none may be empty. For a
/// plan, pick `Approve` or `Keep planning` (free text: feedback for the agent).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuestionAnswerParams {
    pub request_id: QuestionRequestId,
    #[serde(default)]
    pub answers: Vec<crate::question::QuestionAnswer>,
    /// Decline to answer; the agent is told so (with `message`, if given).
    #[serde(default)]
    pub skip: bool,
    /// With `skip`: a note for the agent.
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BridgePermissionParams {
    pub session_id: SessionId,
    pub tool_name: String,
    pub input: Value,
    #[serde(default)]
    pub tool_use_id: Option<String>,
}

/// What the bridge returns to the backend's permission-prompt tool.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BridgePermissionResult {
    pub behavior: Behavior,
    #[serde(default)]
    pub message: Option<String>,
    /// Allow: the input to run with (the original unless the user changed it).
    #[serde(default)]
    pub updated_input: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BridgeCancelParams {
    pub session_id: SessionId,
    #[serde(default)]
    pub tool_use_id: Option<String>,
}

// ---------------------------------------------------------------------------
// review

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewQueueParams {
    pub project_id: ProjectId,
    #[serde(default)]
    pub include_final: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReviewQueueResult {
    pub entries: Vec<QueueEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChangesetRef {
    pub changeset_id: ChangesetId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewCommentParams {
    pub changeset_id: ChangesetId,
    pub comments: Vec<ReviewComment>,
    /// General remark sent before the comments.
    #[serde(default)]
    pub summary: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewEditParams {
    pub changeset_id: ChangesetId,
    /// Repository-relative path.
    pub path: String,
    /// New full content of the file.
    pub content: String,
    #[serde(default)]
    pub message: Option<String>,
}

/// A line-level edit on the new side of a changeset's diff.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewEditLinesParams {
    pub changeset_id: ChangesetId,
    /// Repository-relative path of an existing file.
    pub path: String,
    /// First replaced line, 1-based, as `new_line` in `review.diff`.
    pub start_line: u32,
    /// Last replaced line, inclusive. `start_line - 1` replaces nothing and inserts
    /// `new_lines` before `start_line` (`start_line` = line count + 1 appends).
    pub end_line: u32,
    /// The lines currently at `start_line..=end_line`, without line terminators, as
    /// the client saw them. A mismatch fails with `StaleEdit` and changes nothing.
    pub expected_old_lines: Vec<String>,
    /// Replacement lines without terminators; empty deletes the range. The file's
    /// line ending and final-newline state are kept.
    pub new_lines: Vec<String>,
    /// Commit message; default `Edit <path> in review`.
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewApproveParams {
    pub changeset_id: ChangesetId,
    /// Default: the project's merge style.
    #[serde(default)]
    pub merge_style: Option<MergeStyle>,
    /// Commit message; default: the card or session title.
    #[serde(default)]
    pub message: Option<String>,
    /// When uncommitted edits in the user's checkout block the merge
    /// (`dirty_overlap`): stash those paths, merge, and restore them. If restoring
    /// conflicts, the stash is kept and an inbox notice says so.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stash_overlap: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewDiscardParams {
    pub changeset_id: ChangesetId,
    #[serde(default)]
    pub reason: Option<String>,
    /// Where the changeset's cards go: `ready` (default), `backlog` or `done`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_to: Option<CardState>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewRequestUpdateParams {
    pub changeset_id: ChangesetId,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewResolveConflictsParams {
    pub changeset_id: ChangesetId,
    /// Appended to the prepared message as a note from the user.
    #[serde(default)]
    pub note: Option<String>,
}

// ---------------------------------------------------------------------------
// inbox, events

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InboxListParams {
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub include_resolved: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InboxListResult {
    pub items: Vec<InboxItem>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InboxResolveParams {
    pub item_id: InboxItemId,
    pub action: InboxAction,
}

// ---------------------------------------------------------------------------
// plugins, library, panels

/// A plugin of a project (or, for the library methods, the library entry of that
/// name).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRef {
    pub project_id: ProjectId,
    /// Folder name under `.driver/plugins/`.
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginListResult {
    pub plugins: Vec<PluginInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginActivateParams {
    pub project_id: ProjectId,
    pub name: String,
    /// The `fingerprint` the user reviewed (from the inbox item or `plugin.get`).
    /// When set and the folder changed since, fails with `PluginChanged`.
    #[serde(default)]
    pub fingerprint: Option<String>,
}

/// `plugin.file`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginFileParams {
    pub project_id: ProjectId,
    /// Plugin folder name.
    pub name: String,
    /// Relative to the plugin folder, `/` separators (as in `PluginFile.path`).
    pub path: String,
    /// The `PluginFile.hash` the user is shown. Default: the one in the plugin's
    /// pending activation request, else the current listing.
    #[serde(default)]
    pub hash: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginFileResult {
    pub path: String,
    /// FNV-1a 64, 16 hex digits; equals the requested hash.
    pub hash: String,
    pub size: u64,
    /// The content; lossy UTF-8 when `binary`.
    pub text: String,
    /// Not valid UTF-8.
    #[serde(default)]
    pub binary: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLibraryListParams {
    #[serde(default)]
    pub project_id: Option<ProjectId>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginLibraryListResult {
    pub plugins: Vec<LibraryPlugin>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PanelListResult {
    pub panels: Vec<PanelInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelFetchParams {
    pub project_id: ProjectId,
    pub plugin: String,
    /// `ui://...`, as in `panel.list`.
    pub uri: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PanelCallToolParams {
    pub project_id: ProjectId,
    pub plugin: String,
    /// The server's own tool name (not the gateway id).
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
    /// The session the panel is shown for, if any (attribution only).
    #[serde(default)]
    pub session_id: Option<SessionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelReadResourceParams {
    pub project_id: ProjectId,
    pub plugin: String,
    pub uri: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelMessageParams {
    pub project_id: ProjectId,
    pub plugin: String,
    /// Panel id, if known.
    #[serde(default)]
    pub panel: Option<String>,
    /// The session the draft is for; `None` = whichever session the user has open.
    #[serde(default)]
    pub session_id: Option<SessionId>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventsQueryParams {
    pub project_id: ProjectId,
    #[serde(default)]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub limit: Option<u32>,
    /// Only these `type` tags, e.g. `["turn_ended", "tool_call"]`.
    #[serde(default)]
    pub kinds: Option<Vec<String>>,
}

// ---------------------------------------------------------------------------
// audit loop: proposals, hints, audit sessions

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProposalListParams {
    pub project_id: ProjectId,
    /// Also accepted and rejected ones.
    #[serde(default)]
    pub include_decided: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProposalListResult {
    pub proposals: Vec<Proposal>,
    /// Proposal files that could not be read.
    #[serde(default)]
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalRef {
    pub project_id: ProjectId,
    pub proposal_id: String,
}

/// The user's verdict on a proposal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalVerdict {
    Accept,
    Reject,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProposalDecideParams {
    pub project_id: ProjectId,
    pub proposal_id: String,
    pub decision: ProposalVerdict,
    /// Accept only: the user's edited version instead of the proposed content
    /// (state `edited_accepted`). Validated like the original.
    #[serde(default)]
    pub content: Option<ProposalContent>,
    /// Reject only: why (kept with the proposal).
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProposalDecideResult {
    pub proposal: Proposal,
    /// Accept: what was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ApplyOutcome>,
    /// Accept: the commit of the written files (setting `commit_accepted_proposals`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<ProposalCommit>,
    /// Accept: why the written files were not committed, when the setting is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_skipped: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProposalCommit {
    pub commit: String,
    pub branch: String,
    /// Repository-relative paths in the commit.
    pub files: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AuditSignalsResult {
    pub signals: Vec<Signal>,
    /// Finished work sessions in the log (audit and init sessions excluded).
    #[serde(default)]
    pub sessions: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AuditCheckResult {
    /// Hints raised by this check (each also an inbox item of kind `hint`).
    pub hints: Vec<Hint>,
    /// Model-free proposals raised by this check.
    #[serde(default)]
    pub proposals: Vec<Proposal>,
    /// Signals computed.
    #[serde(default)]
    pub signals: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditStartParams {
    pub project_id: ProjectId,
    /// Absolute path of a reference repository to extract instructions from.
    #[serde(default)]
    pub reference_repo: Option<String>,
    /// Label the agent cites the reference repository by; default: its folder name.
    #[serde(default)]
    pub reference_label: Option<String>,
    /// The hint the audit starts from (resolves its inbox item).
    #[serde(default)]
    pub hint_id: Option<String>,
    #[serde(default)]
    pub backend: Option<BackendId>,
    #[serde(default)]
    pub model: Option<String>,
}

// ---------------------------------------------------------------------------
// audit loop: checks, guidelines, manual

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckEntry {
    pub info: CheckInfo,
    /// The script text (empty when unreadable).
    #[serde(default)]
    pub script: String,
    /// Latest result on the user's checkout (`check.run` without a changeset).
    #[serde(default)]
    pub last: Option<CheckResult>,
    /// When `last` ran.
    #[serde(default)]
    pub last_run: Option<crate::Timestamp>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CheckListResult {
    pub checks: Vec<CheckEntry>,
    /// Problems with `.driver/checks/` (unknown files, bad `checks.toml`).
    #[serde(default)]
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckRunParams {
    pub project_id: ProjectId,
    #[serde(default)]
    pub changeset_id: Option<ChangesetId>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CheckRunResult {
    pub results: Vec<CheckResult>,
    #[serde(default)]
    pub changeset_id: Option<ChangesetId>,
    /// The changeset revision checked.
    #[serde(default)]
    pub revision: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GuidelineInfo {
    pub name: String,
    /// Repository-relative path.
    pub path: String,
    pub text: String,
    /// Estimated tokens this guideline adds to every session's context.
    pub standing_tokens: u64,
    /// This guideline as it appears in the rendered block.
    pub rendered: String,
    #[serde(default)]
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GuidelineListResult {
    pub guidelines: Vec<GuidelineInfo>,
    /// The whole block written into `CLAUDE.md`.
    pub rendered: String,
    /// Estimated tokens of the whole block.
    pub standing_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManualInfo {
    /// Repository-relative path (`.driver/manual.md`).
    pub path: String,
    pub text: String,
    pub standing_tokens: u64,
    /// `manual.ensure` created it just now.
    #[serde(default)]
    pub created: bool,
    /// Still the unedited template.
    #[serde(default)]
    pub template: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ManualGetResult {
    #[serde(default)]
    pub manual: Option<ManualInfo>,
}

// ---------------------------------------------------------------------------
// audit loop: skills

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRef {
    pub project_id: ProjectId,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SkillListResult {
    pub skills: Vec<SkillInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillGetParams {
    pub project_id: ProjectId,
    pub name: String,
    /// Default `project`.
    #[serde(default)]
    pub scope: Option<SkillScope>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillGetResult {
    pub name: String,
    pub scope: SkillScope,
    /// Folder-relative paths with their text, `SKILL.md` first. Binary or oversized
    /// files have empty text.
    pub files: Vec<ProposalFile>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillSaveParams {
    pub project_id: ProjectId,
    pub name: String,
    /// `SKILL.md` text (front matter with `name` and `description`, then the body).
    pub content: String,
    /// Other files of the folder (folder-relative paths). When given they replace
    /// all other files; when omitted the other files are kept.
    #[serde(default)]
    pub files: Option<Vec<ProposalFile>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillChangeResult {
    pub name: String,
    #[serde(default)]
    pub changes: Vec<FileChange>,
}

// ---------------------------------------------------------------------------
// init mode

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InitPreviewParams {
    pub project_id: ProjectId,
    /// More checkouts of the same project (worktrees elsewhere) whose history counts.
    #[serde(default)]
    pub extra_roots: Vec<String>,
}

/// One Claude Code CLI session found for the project.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CliSessionInfo {
    /// Claude Code's session id (the transcript's file stem).
    pub id: String,
    pub path: String,
    pub bytes: u64,
    #[serde(default)]
    pub modified: Option<String>,
    #[serde(default)]
    pub started: Option<String>,
    #[serde(default)]
    pub ended: Option<String>,
    #[serde(default)]
    pub first_prompt: Option<String>,
    /// User prompts in the session.
    #[serde(default)]
    pub messages: u32,
    /// Files the session edited (repository-relative where possible).
    #[serde(default)]
    pub files_touched: Vec<String>,
    /// An earlier init run already imported this file at its current size.
    #[serde(default)]
    pub imported: bool,
    /// How it was attributed: `exact`, `prefix`, `extra_root`.
    #[serde(default)]
    pub match_kind: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InitPreviewResult {
    /// `<claude config>/projects`.
    pub source_dir: String,
    /// Oldest first.
    pub sessions: Vec<CliSessionInfo>,
    /// Transcripts in candidate folders that were not attributed, with the reason.
    #[serde(default)]
    pub skipped: Vec<String>,
    /// Dates of the first and last session.
    #[serde(default)]
    pub first: Option<String>,
    #[serde(default)]
    pub last: Option<String>,
    #[serde(default)]
    pub status: InitStatusInfo,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InitStartParams {
    pub project_id: ProjectId,
    /// CLI session ids to leave out.
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub extra_roots: Vec<String>,
    #[serde(default)]
    pub backend: Option<BackendId>,
    #[serde(default)]
    pub model: Option<String>,
}

/// Where a project's init stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitState {
    /// Never run.
    #[default]
    NotStarted,
    /// An init session is working.
    Running,
    /// The session submitted; the outcome waits for `init.apply`.
    OutcomeReady,
    /// Applied, or the last session ended without submitting.
    Done,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InitStatusInfo {
    pub state: InitState,
    #[serde(default)]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
    /// Completed runs.
    #[serde(default)]
    pub runs: u32,
    /// CLI transcripts imported so far.
    #[serde(default)]
    pub imported_files: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InitOutcomeResult {
    #[serde(default)]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub outcome: Option<InitOutcome>,
    /// `init.apply` already ran for this outcome.
    #[serde(default)]
    pub applied: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InitApplyParams {
    pub project_id: ProjectId,
    /// Indices into `outcome.cards`.
    #[serde(default)]
    pub cards: Vec<u32>,
    /// Indices into `outcome.plugin_suggestions` (each becomes a card).
    #[serde(default)]
    pub plugin_suggestions: Vec<u32>,
    /// The user's edits of suggested cards, by index into `outcome.cards` (the index
    /// must also be in `cards`). Applied before the card is created.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<InitCardEdit>,
    /// Cards the user added in the review, created in the same call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<InitExtraCard>,
}

/// An edit of one suggested card in `init.apply`; `None` keeps the suggestion.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InitCardEdit {
    /// Index into `outcome.cards`.
    pub index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<String>,
    /// Column; not `done` (new cards cannot start there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<CardState>,
}

/// A card the user added in the init review.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InitExtraCard {
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub acceptance: String,
    /// Default `backlog`; not `done`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<CardState>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InitApplyResult {
    pub cards: Vec<Card>,
}

// ---------------------------------------------------------------------------
// /btw side questions

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionBtwParams {
    pub session_id: SessionId,
    pub question: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionLimitActionParams {
    pub session_id: SessionId,
    pub action: LimitAction,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionEditFromParams {
    pub session_id: SessionId,
    /// `seq` of the session's `user_message` event.
    pub seq: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionEditFromResult {
    pub session: Session,
    /// The message's text, for the composer.
    pub draft: String,
    /// The checkpoint restored; `None`: the base commit.
    #[serde(default)]
    pub turn: Option<u32>,
    pub conversation_rewound: bool,
    /// Why the conversation was not rewound, when it was not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionBtwResult {
    /// Matches `btw.done`.
    pub btw_id: String,
}

// usage

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageSummaryParams {
    pub project_id: ProjectId,
    /// One session; `None`: the whole project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
}

/// Kind of a [`UsageShare`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageShareKind {
    /// The guideline block of `CLAUDE.md`, once per session.
    Instructions,
    /// Skill descriptions, once per session (the project's current skills).
    Skills,
    /// What the gateway always lists: its tools' schemas and server instructions,
    /// once per session.
    Gateway,
    /// Tool definitions served by `find` and `describe`.
    Definitions,
    /// Tool results; `source` names where they came from.
    Results,
}

/// Estimated tokens that entered agents' context from one source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageShare {
    pub kind: UsageShareKind,
    /// For `results`: `builtin`, `plugin:<name>` or `mcp:<server>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub est_tokens: u64,
}

/// One gateway tool in scope (described or called at least once).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageToolRow {
    pub tool: String,
    pub source: String,
    pub calls: u32,
    pub errors: u32,
    /// Times its definition was served (`describe`).
    pub definitions: u32,
    /// Estimated tokens of the arguments of all calls.
    pub est_input_tokens: u64,
    /// Estimated tokens of all results (as shown to the agent, after spilling).
    pub est_output_tokens: u64,
    /// Results spilled to a file.
    pub spilled: u32,
    /// Estimated tokens of the largest result shown.
    pub largest_result_tokens: u64,
}

/// The result budget and what it kept out of context.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageBudget {
    /// The project's limit (`0`: never spill).
    pub max_tool_result_tokens: u32,
    pub spilled: u32,
    /// Bytes of spilled results that stayed in their files.
    pub bytes_kept_out: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    /// Sessions in scope (with a `session_started` event).
    pub sessions: u32,
    /// Largest first; sources with no tokens left out.
    pub shares: Vec<UsageShare>,
    /// By estimated tokens (results plus definitions), largest first.
    pub tools: Vec<UsageToolRow>,
    /// Tools whose definition was served but that were never called in scope.
    pub never_called: Vec<String>,
    pub budget: UsageBudget,
    /// Sum of `turn_ended` usage in scope (backend numbers, not estimates).
    pub totals: Usage,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageLimitsParams {
    /// `None`: Claude Code when it is installed, else the first backend that reports limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<BackendId>,
    /// Ask the backend now instead of answering from the cache.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refresh: bool,
}

/// One plan limit: a window of usage that resets.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PlanLimit {
    /// The backend's name for it: `session` (the rolling five hours), `weekly_all`,
    /// `weekly_scoped` (one model), or another.
    pub kind: String,
    /// For people: "Current session", "This week", "This week, <model>".
    pub label: String,
    /// Share used, 0 to 100.
    pub percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<crate::Timestamp>,
    /// The backend's word for it (`normal`, `warning`, …), when it gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageLimits {
    pub backend: BackendId,
    /// The backend reported limits. `false` with `reason`: logged in with an API key, a
    /// provider without plan limits, an older version, or the request failed.
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The plan's name as the backend gives it (e.g. `pro`, `max`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub limits: Vec<PlanLimit>,
    /// When the backend was asked.
    pub fetched_at: crate::Timestamp,
}

// ---------------------------------------------------------------------------
// project manager

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManagerStartParams {
    pub project_id: ProjectId,
    /// Its first message; `None`: look at the board, start what can start (as
    /// `dispatch` allows) and report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManagerInfo {
    /// Contents of `.driver/manager.md`; empty when there is none.
    pub instructions: String,
    /// Absolute path of that file.
    pub path: String,
    /// The open project manager, if one runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<Session>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManagerSaveParams {
    pub project_id: ProjectId,
    pub instructions: String,
}
