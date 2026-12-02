//! Append-only event log entries (spec "Event"). Everything a session does is an
//! event; a client that connects late replays a session with `session.transcript`
//! and then follows `event` notifications, deduplicating by `seq`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agreement::Preset;
use crate::audit::{CheckStatus, HintTrigger, ProposalAction, ProposalOrigin, ProposalState, ProposalTarget};
use crate::board::CardState;
use crate::diff::DiffStats;
use crate::gateway::{PluginState, ToolOp, ToolScope};
use crate::ids::{
    BackendId, CardId, ChangesetId, PermissionRequestId, ProjectId, QuestionRequestId, SessionId,
};
use crate::permission::PermissionDecision;
use crate::question::{Question, QuestionAnswer, QuestionKind, QuestionState};
use crate::review::{ChangesetState, Review};
use crate::session::{Effort, LimitAction, SessionState, Usage, Workspace};
use crate::Timestamp;

/// Media types an image may have (sent with a message or found in a tool result).
pub const IMAGE_MEDIA_TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];
/// Largest image accepted, in bytes (decoded).
pub const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
/// Most images one message may carry.
pub const MAX_IMAGES_PER_MESSAGE: usize = 8;

/// An image stored by the core as a blob: `<data_dir>/blobs/<sha256>.<ext>`, written once
/// per content. Events carry this reference, never the bytes; `blob.path` gives the file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRef {
    /// SHA-256 of the bytes, lowercase hex.
    pub sha256: String,
    /// One of [`IMAGE_MEDIA_TYPES`].
    pub media_type: String,
    /// Size in bytes.
    pub size: u64,
}

impl ImageRef {
    /// File name inside the blob directory: `<sha256>.<ext>`.
    pub fn file_name(&self) -> String {
        format!("{}.{}", self.sha256, image_ext(&self.media_type).unwrap_or("bin"))
    }
}

/// File extension of an accepted image media type.
pub fn image_ext(media_type: &str) -> Option<&'static str> {
    match media_type {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

/// One event.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Position in the project's log; strictly increasing, gap-free per project.
    pub seq: i64,
    pub project_id: ProjectId,
    #[serde(default)]
    pub session_id: Option<SessionId>,
    pub at: Timestamp,
    pub data: EventData,
}

/// Why a user message was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageOrigin {
    /// Typed by the user (`session.send`, or the prompt of `session.start`).
    User,
    /// First message built from the card.
    Card,
    /// Review comments sent back to the agent.
    ReviewComments,
    /// Hand back after a manual takeover.
    HandBack,
    /// Request to rebase onto the moved base branch.
    UpdateRequest,
    /// Sent by the core itself (e.g. continue after a rate-limit reset, or what changed
    /// in an orchestrator's plan).
    Core,
    /// Sent by the orchestrator or project manager session that started this one
    /// (`plan.start`'s or `manage.start`'s prompt, `plan.send`, `manage.send`).
    Orchestrator,
}

/// How a turn ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Interrupted,
    Error,
}

/// An MCP server as the backend reported it at init.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpServerStatus {
    pub name: String,
    pub status: String,
}

/// Payload of an event, tagged by `type`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventData {
    SessionStarted {
        backend: BackendId,
        preset: Preset,
        #[serde(default)]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<Effort>,
        /// Claude Code's advisor tool model (`--advisor`); absent: no advisor.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        advisor_model: Option<String>,
        #[serde(default)]
        card_id: Option<CardId>,
        workspace: Workspace,
        /// Which gateway tools the session sees. Audit and init sessions are not
        /// mined for audit signals and not counted for session-count hints; quick
        /// chats are mined for signals but not counted for session-count hints.
        #[serde(default, skip_serializing_if = "ToolScope::is_work")]
        tool_scope: ToolScope,
        /// The orchestrator that started this session (`plan.start`): usage of this
        /// session also counts under it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_session: Option<SessionId>,
    },
    SessionStateChanged {
        from: SessionState,
        to: SessionState,
        #[serde(default)]
        reason: Option<String>,
    },
    /// A backend process was started (or resumed).
    BackendStarted {
        #[serde(default)]
        pid: Option<u32>,
        resumed: bool,
        /// The command line, for transparency (no secrets are passed on it).
        #[serde(default)]
        args: Vec<String>,
    },
    BackendExited {
        #[serde(default)]
        code: Option<i32>,
        #[serde(default)]
        error: Option<String>,
    },
    /// The backend's session init (Claude: `system/init`).
    BackendInit {
        backend_session_id: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        tools: Vec<String>,
        #[serde(default)]
        mcp_servers: Vec<McpServerStatus>,
        #[serde(default)]
        permission_mode: Option<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        version: Option<String>,
        /// Skills the backend lists to the model (Claude: `skills` of `system/init`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skills: Vec<String>,
    },
    UserMessage {
        text: String,
        origin: MessageOrigin,
        /// Images sent with the message, stored once as blobs (see [`ImageRef`]).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageRef>,
    },
    AssistantText {
        text: String,
        /// Set for subagent output: the tool call that started the subagent.
        #[serde(default)]
        parent_tool_use_id: Option<String>,
    },
    Thinking {
        text: String,
        #[serde(default)]
        parent_tool_use_id: Option<String>,
    },
    ToolCall {
        tool_use_id: String,
        name: String,
        input: Value,
        #[serde(default)]
        parent_tool_use_id: Option<String>,
    },
    ToolResult {
        tool_use_id: String,
        /// Text content, truncated to 16 KiB.
        content: String,
        is_error: bool,
        #[serde(default)]
        parent_tool_use_id: Option<String>,
        /// Backend-side permission decision, e.g. `accept/config`.
        #[serde(default)]
        permission: Option<String>,
        /// Images in the result (a screenshot, a Read of a picture), stored as blobs.
        /// `content` keeps an `[image]` line for each.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageRef>,
    },
    /// A subagent or background task started.
    TaskStarted {
        task_id: String,
        #[serde(default)]
        tool_use_id: Option<String>,
        description: String,
        #[serde(default)]
        kind: Option<String>,
        background: bool,
    },
    TaskFinished {
        task_id: String,
        status: String,
        #[serde(default)]
        summary: Option<String>,
    },
    TurnEnded {
        outcome: TurnOutcome,
        /// Final text of the turn.
        #[serde(default)]
        result: Option<String>,
        /// Usage of this turn; `cost_usd` is this turn's share.
        usage: Usage,
        #[serde(default)]
        duration_ms: Option<u64>,
        #[serde(default)]
        stop_reason: Option<String>,
        /// Backend detail, e.g. `completed`, `aborted_streaming`, `api_error`.
        #[serde(default)]
        terminal_reason: Option<String>,
        /// Tool calls denied during the turn.
        #[serde(default)]
        denials: u32,
        /// Background tasks still running; the backend continues on its own.
        #[serde(default)]
        background_pending: u32,
        #[serde(default)]
        error: Option<String>,
        /// The turn was cut off before the backend reported its final usage
        /// (`terminal_reason` = `cut_off`): `usage` is what the stream reported up to
        /// the cut and `cost_usd` is 0 when the backend reports cost only at the end.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        partial: bool,
        /// The backend started this turn itself because a background task (subagent,
        /// background command) finished while the session was idle: no user message
        /// asked for it. Its usage and cost are its own.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        wakeup: bool,
    },
    RateLimit {
        status: String,
        #[serde(default)]
        resets_at: Option<Timestamp>,
        #[serde(default)]
        limit_type: Option<String>,
        #[serde(default)]
        utilization: Option<f64>,
    },
    PermissionRequested {
        request_id: PermissionRequestId,
        tool_name: String,
        summary: String,
    },
    PermissionDecided {
        request_id: PermissionRequestId,
        tool_name: String,
        summary: String,
        decision: PermissionDecision,
    },
    PermissionCancelled {
        request_id: PermissionRequestId,
    },
    /// The agent asked the user something (`AskUserQuestion`) or presented a plan for
    /// approval (`ExitPlanMode`). Never decided by a rule: it waits for the user.
    QuestionAsked {
        request_id: QuestionRequestId,
        kind: QuestionKind,
        tool_name: String,
        questions: Vec<Question>,
        /// Kind `plan`: the plan.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<String>,
    },
    /// A question was answered, skipped or withdrawn.
    QuestionResolved {
        request_id: QuestionRequestId,
        kind: QuestionKind,
        state: QuestionState,
        /// One per question, in order (state `answered`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        answers: Vec<QuestionAnswer>,
        /// Skipped: the user's note; cancelled: why.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// The backend's own classifier refused a tool call (classifier option, Claude Code
    /// auto mode). The refusal never reached the core as a permission request; the
    /// matching `tool_result` carries the backend's message.
    ClassifierDenied {
        tool_use_id: String,
        tool_name: String,
        /// Command, path or url of the call, as in permission requests.
        summary: String,
        /// The classifier's reason, e.g. `Undermining Oversight`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The session asked for the classifier option, but this backend process runs
    /// without it; asks go to the inbox as usual.
    ClassifierInactive {
        reason: String,
    },
    ChangesetUpdated {
        changeset_id: ChangesetId,
        state: ChangesetState,
        revision: u32,
        head_commit: String,
        stats: DiffStats,
        needs_update: bool,
    },
    ReviewRecorded {
        changeset_id: ChangesetId,
        review: Review,
    },
    CardCreated {
        card_id: CardId,
        title: String,
    },
    CardUpdated {
        card_id: CardId,
    },
    CardMoved {
        card_id: CardId,
        from: CardState,
        to: CardState,
        #[serde(default)]
        reason: Option<String>,
    },
    CardDeleted {
        card_id: CardId,
    },
    TakenOver {
        /// Tree id of the workspace at takeover, used to compute the hand-back diff.
        snapshot: String,
    },
    HandedBack {
        /// What the user changed, as sent to the agent.
        summary: String,
        /// Repository-relative paths the user changed during the takeover.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<String>,
    },
    AgreementChanged {
        preset: Preset,
    },
    /// Non-fatal problem worth recording.
    Error {
        message: String,
    },
    /// Context cost through the gateway: a definition served or a call made. Token
    /// numbers are estimates (about four characters per token).
    ToolUsage {
        op: ToolOp,
        /// `driver` for `standing`; the query for `find`; the tool id for `describe`
        /// and `call` (e.g. `plugin.hello.time`); the resource uri for `panel_read`.
        tool: String,
        /// `gateway` (the `driver` tool and `find`), `builtin`, `plugin:<name>` or
        /// `mcp:<server>`.
        source: String,
        /// Arguments (calls).
        #[serde(default)]
        input_bytes: u64,
        #[serde(default)]
        est_input_tokens: u32,
        /// What entered the context: the definition(s) served or the result returned
        /// (after spilling: the summary).
        #[serde(default)]
        output_bytes: u64,
        #[serde(default)]
        est_output_tokens: u32,
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        duration_ms: Option<u64>,
        /// The full result went to this file (it was over the project's limit).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spilled: Option<String>,
        /// Size of the full result before spilling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        full_bytes: Option<u64>,
    },
    /// A panel offered text for the session. Shown as a draft; never sent by itself.
    DraftOffered {
        plugin: String,
        #[serde(default)]
        panel: Option<String>,
        text: String,
    },
    /// A plugin changed state (detected, activated, restarted, failed, ...).
    PluginChanged {
        name: String,
        state: PluginState,
        #[serde(default)]
        detail: Option<String>,
    },
    /// The user rewrote part of a changeset in review (`review.edit`: whole file,
    /// no lines; `review.edit_lines`: the replaced new-side range).
    ReviewEdited {
        changeset_id: ChangesetId,
        /// Repository-relative path.
        path: String,
        #[serde(default)]
        start_line: Option<u32>,
        #[serde(default)]
        end_line: Option<u32>,
        /// The changeset revision the edit produced.
        revision: u32,
    },
    /// One project check (`.driver/checks/`) ran. Without `changeset_id`: on the
    /// user's checkout (`check.run`).
    CheckRun {
        #[serde(default)]
        changeset_id: Option<ChangesetId>,
        #[serde(default)]
        revision: Option<u32>,
        /// Check file name.
        check: String,
        /// Display name.
        #[serde(default)]
        name: String,
        #[serde(default)]
        rule: Option<String>,
        status: CheckStatus,
        #[serde(default)]
        exit_code: Option<i32>,
        #[serde(default)]
        duration_ms: u64,
        /// Last output lines (short).
        #[serde(default)]
        message: String,
    },
    /// Generated instructions were (re)written, e.g. the guideline block in
    /// `CLAUDE.md`. Token numbers are estimates.
    InstructionsRendered {
        /// File written, e.g. `CLAUDE.md`.
        target: String,
        est_tokens: u64,
        /// The file's content changed.
        #[serde(default)]
        changed: bool,
    },
    /// A proposal was stored (pending).
    ProposalCreated {
        proposal_id: String,
        title: String,
        target: ProposalTarget,
        action: ProposalAction,
        origin: ProposalOrigin,
    },
    /// The user accepted (possibly edited) or rejected a proposal.
    ProposalDecided {
        proposal_id: String,
        state: ProposalState,
        #[serde(default)]
        note: Option<String>,
    },
    /// An accepted proposal was written to the project.
    ProposalApplied {
        proposal_id: String,
        /// Repository-relative paths written or removed.
        #[serde(default)]
        files: Vec<String>,
    },
    /// An audit hint was put in the inbox.
    HintRaised {
        hint_id: String,
        trigger: HintTrigger,
        title: String,
    },
    /// The files an accepted proposal wrote were committed on the checkout's branch
    /// (setting `commit_accepted_proposals`).
    ProposalCommitted {
        proposal_id: String,
        commit: String,
        branch: String,
        /// Repository-relative paths in the commit.
        #[serde(default)]
        files: Vec<String>,
    },
    /// The core merged the target branch into this session's branch (an accepted
    /// proposal was committed there). Session-scoped.
    BranchUpdated {
        /// The branch merged in.
        target: String,
        /// The session branch's new tip.
        commit: String,
        /// Why, for the transcript line.
        reason: String,
    },
    /// An armed usage-limit timer fired (`session.limit_reset`). Session-scoped.
    LimitReset {
        action: LimitAction,
        resets_at: Timestamp,
        /// `resumed`, `ready` (snooze), `skipped` or `failed`.
        outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// "Edit from here" (`session.edit_from`) put the session worktree back to the state
    /// before user message `seq`. Session-scoped.
    EditFrom {
        /// The user message edited.
        seq: i64,
        /// The checkpoint restored; `None`: the session's base commit (the first message).
        #[serde(default)]
        turn: Option<u32>,
        files_written: u32,
        files_removed: u32,
        /// The conversation resumes at that turn's last message; `false`: only the
        /// files went back (see `note`).
        conversation_rewound: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// A `/btw` side question was answered (`session.btw`). Session-scoped, but not a
    /// transcript line: it carries only the cost of the forked run.
    SideQuestion {
        btw_id: String,
        #[serde(default)]
        usage: Usage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The project manager reported to the user (`manage.report`). Scoped to the
    /// manager's session; `events.query {kinds: ["manager_report"]}` lists them.
    ManagerReport {
        /// One line.
        summary: String,
        /// Markdown; may be empty.
        #[serde(default)]
        details: String,
        /// The manager asks the user to act; an inbox notice carries it too.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        needs_user: bool,
    },
}

impl EventData {
    /// The `type` tag, e.g. `assistant_text`.
    pub fn kind(&self) -> &'static str {
        match self {
            EventData::SessionStarted { .. } => "session_started",
            EventData::SessionStateChanged { .. } => "session_state_changed",
            EventData::BackendStarted { .. } => "backend_started",
            EventData::BackendExited { .. } => "backend_exited",
            EventData::BackendInit { .. } => "backend_init",
            EventData::UserMessage { .. } => "user_message",
            EventData::AssistantText { .. } => "assistant_text",
            EventData::Thinking { .. } => "thinking",
            EventData::ToolCall { .. } => "tool_call",
            EventData::ToolResult { .. } => "tool_result",
            EventData::TaskStarted { .. } => "task_started",
            EventData::TaskFinished { .. } => "task_finished",
            EventData::TurnEnded { .. } => "turn_ended",
            EventData::RateLimit { .. } => "rate_limit",
            EventData::PermissionRequested { .. } => "permission_requested",
            EventData::PermissionDecided { .. } => "permission_decided",
            EventData::PermissionCancelled { .. } => "permission_cancelled",
            EventData::QuestionAsked { .. } => "question_asked",
            EventData::QuestionResolved { .. } => "question_resolved",
            EventData::ClassifierDenied { .. } => "classifier_denied",
            EventData::ClassifierInactive { .. } => "classifier_inactive",
            EventData::ChangesetUpdated { .. } => "changeset_updated",
            EventData::ReviewRecorded { .. } => "review_recorded",
            EventData::CardCreated { .. } => "card_created",
            EventData::CardUpdated { .. } => "card_updated",
            EventData::CardMoved { .. } => "card_moved",
            EventData::CardDeleted { .. } => "card_deleted",
            EventData::TakenOver { .. } => "taken_over",
            EventData::HandedBack { .. } => "handed_back",
            EventData::AgreementChanged { .. } => "agreement_changed",
            EventData::Error { .. } => "error",
            EventData::ToolUsage { .. } => "tool_usage",
            EventData::DraftOffered { .. } => "draft_offered",
            EventData::PluginChanged { .. } => "plugin_changed",
            EventData::ReviewEdited { .. } => "review_edited",
            EventData::CheckRun { .. } => "check_run",
            EventData::InstructionsRendered { .. } => "instructions_rendered",
            EventData::ProposalCreated { .. } => "proposal_created",
            EventData::ProposalDecided { .. } => "proposal_decided",
            EventData::ProposalApplied { .. } => "proposal_applied",
            EventData::HintRaised { .. } => "hint_raised",
            EventData::ProposalCommitted { .. } => "proposal_committed",
            EventData::BranchUpdated { .. } => "branch_updated",
            EventData::SideQuestion { .. } => "side_question",
            EventData::ManagerReport { .. } => "manager_report",
            EventData::LimitReset { .. } => "limit_reset",
            EventData::EditFrom { .. } => "edit_from",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Events written before images existed still read; an event without images writes
    /// no `images` key; one with images round-trips.
    #[test]
    fn images_are_optional_on_messages_and_results() {
        let old: EventData =
            serde_json::from_str(r#"{"type":"user_message","text":"hi","origin":"user"}"#).unwrap();
        let EventData::UserMessage { images, .. } = &old else { panic!("{old:?}") };
        assert!(images.is_empty());
        assert!(!serde_json::to_string(&old).unwrap().contains("images"));
        let old: EventData = serde_json::from_str(
            r#"{"type":"tool_result","tool_use_id":"t","content":"ok","is_error":false}"#,
        )
        .unwrap();
        assert!(matches!(old, EventData::ToolResult { ref images, .. } if images.is_empty()));

        let r = ImageRef {
            sha256: "ab".repeat(32),
            media_type: "image/jpeg".into(),
            size: 3,
        };
        assert_eq!(r.file_name(), format!("{}.jpg", "ab".repeat(32)));
        let new = EventData::UserMessage {
            text: String::new(),
            origin: MessageOrigin::User,
            images: vec![r],
        };
        let back: EventData = serde_json::from_str(&serde_json::to_string(&new).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), serde_json::to_value(&new).unwrap());
    }
}
