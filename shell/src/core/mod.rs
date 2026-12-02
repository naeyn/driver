//! The shell's boundary to `driver-core`.
//!
//! Everything the UI asks of the core goes through [`CoreClient`]; everything the core tells the
//! UI arrives as a [`CoreEvent`] on the channel from [`CoreClient::subscribe`]. The shell holds no
//! state of its own beyond a mirror of what the core sent (see `store.rs`).
//!
//! Two implementations: [`real::RealCore`] speaks JSON-RPC to `driver-core` over the local
//! socket (the default), [`mock::MockCore`] is an in-process fake for UI work (`--mock`).

pub mod convert;
pub mod fixtures;
pub mod fixtures_audit;
pub mod fixtures_mcp;
pub mod fixtures_plugins;
pub mod mock;
pub mod real;
pub mod types;

use std::path::PathBuf;

use driver_proto::agreement::WorkingAgreement;
use driver_proto::methods::AgreementView;
use futures::future::BoxFuture;
pub use types::*;

use crate::model::diff::FileDiff;

pub type CoreResult<T> = BoxFuture<'static, anyhow::Result<T>>;

/// An error the core returned for a request. Carried inside `anyhow::Error`; `store::call`
/// downcasts it to show git refusals as a dialog instead of a toast.
#[derive(Clone, Debug)]
pub struct CoreError {
    pub code: i64,
    pub message: String,
    pub refusal: Option<GitRefusal>,
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CoreError {}

/// `CoreError::code` of `project.open` on a folder that is not a git repository
/// (`project.init_git` can fix it).
pub const NOT_A_GIT_REPO: i64 = 1010;

/// A changeset diff, already in the shell's row model.
#[derive(Clone, Debug, Default)]
pub struct ChangesetDiff {
    pub files: Vec<FileDiff>,
}

pub trait CoreClient: Send + Sync + 'static {
    /// Event stream (JSON-RPC notifications). Each call returns a new subscriber.
    fn subscribe(&self) -> smol::channel::Receiver<CoreEvent>;
    /// Current connection state (later changes arrive as `CoreEvent::Connection`).
    fn connection(&self) -> Connection;

    // Projects
    fn recent_projects(&self) -> CoreResult<Vec<RecentProject>>;
    fn open_project(&self, path: PathBuf) -> CoreResult<ProjectSnapshot>;
    /// `git init` a folder that is not a repository yet, then open it as a project.
    fn init_git(&self, path: PathBuf) -> CoreResult<ProjectSnapshot>;
    fn update_project_settings(&self, settings: ProjectSettings) -> CoreResult<()>;

    /// Installed backends and whether their executable was found.
    fn backends(&self) -> CoreResult<Vec<BackendStatus>>;

    // Board
    fn create_card(&self, draft: CardDraft) -> CoreResult<CardId>;
    fn update_card(&self, id: CardId, draft: CardDraft) -> CoreResult<()>;
    /// Move a card to `column` at position `index` within that column (counted without the
    /// moved card).
    fn move_card(&self, id: CardId, column: Column, index: usize) -> CoreResult<()>;
    fn delete_card(&self, id: CardId) -> CoreResult<()>;

    // Working agreement
    fn agreement(&self) -> CoreResult<AgreementView>;
    fn set_agreement(&self, agreement: WorkingAgreement) -> CoreResult<AgreementView>;

    // Sessions
    fn start_session(&self, request: StartSession) -> CoreResult<SessionId>;
    /// One page of history after `after_seq` (from the start when `None`).
    fn transcript(&self, session: SessionId, after_seq: Option<i64>) -> CoreResult<TranscriptPage>;
    fn send_message(&self, session: SessionId, text: String) -> CoreResult<()>;
    /// [`CoreClient::send_message`] with images (the text may then be empty).
    fn send_message_with(&self, session: SessionId, text: String, images: Vec<Attachment>) -> CoreResult<()> {
        if images.is_empty() {
            return self.send_message(session, text);
        }
        unsupported("images")
    }
    /// Stops the current turn; the session stays resumable.
    fn interrupt(&self, session: SessionId) -> CoreResult<()>;
    /// Ends the session for good (backend process stopped). `card_to`: where its card goes
    /// when nothing is left for review (Ready, Backlog or Done; `None` = Ready).
    fn stop_session(&self, session: SessionId, card_to: Option<Column>) -> CoreResult<()>;
    /// Resumes an idle, interrupted or failed session, optionally with a message.
    fn resume_session(&self, session: SessionId, text: Option<String>) -> CoreResult<()>;
    /// Interrupts the session and returns the handoff brief.
    fn take_over(&self, session: SessionId) -> CoreResult<HandoffBrief>;
    /// Resumes the session; `note` tells the agent what the user changed.
    fn hand_back(&self, session: SessionId, note: String) -> CoreResult<()>;

    // Review
    fn changeset_diff(&self, changeset: ChangesetId) -> CoreResult<ChangesetDiff>;
    /// `review.guide`: the changeset's stored review guide and whether it is stale, being
    /// written or failed.
    fn review_guide(&self, _changeset: ChangesetId) -> CoreResult<ReviewGuideState> {
        unsupported("review.guide")
    }
    /// `review.write_guide`: starts writing the guide; `CoreEvent::ReviewGuideDone` follows.
    fn write_review_guide(&self, _changeset: ChangesetId) -> CoreResult<ReviewGuideState> {
        unsupported("review.write_guide")
    }
    fn request_changes(&self, changeset: ChangesetId, comments: Vec<ReviewComment>, summary: Option<String>) -> CoreResult<()>;
    fn save_user_edit(&self, changeset: ChangesetId, edit: LineEdit) -> CoreResult<()>;
    /// Merges into the base branch. `message` is the squash/merge commit message; `None` lets
    /// the core use its default (card title + description summary). `stash_overlap` stashes
    /// the user's uncommitted edits in the way (a `dirty_overlap` refusal), merges and restores
    /// them.
    fn approve_and_merge(&self, changeset: ChangesetId, style: MergeStyle, message: Option<String>, stash_overlap: bool) -> CoreResult<()>;
    /// `card_to`: where the changeset's card goes (Ready, Backlog or Done; `None` = Ready).
    /// `reason`: why, in the user's words; it makes the discard a correction the audit learns from.
    fn discard(&self, changeset: ChangesetId, card_to: Option<Column>, reason: Option<String>) -> CoreResult<()>;
    /// "Resolve in session" for a changeset that no longer merges cleanly: resumes its session
    /// (starting the process again if needed) with a prepared message naming the base branch
    /// and the conflicting files (`review.resolve_conflicts`). Returns the session.
    fn resolve_conflicts(&self, changeset: ChangesetId, note: Option<String>) -> CoreResult<SessionId>;

    // Inbox
    fn answer_permission(&self, item: InboxId, decision: PermissionDecision, message: Option<String>) -> CoreResult<()>;
    fn resolve_inbox(&self, item: InboxId, action: InboxAction) -> CoreResult<()>;
    /// Answers a question the agent asked (`question.answer`): one answer per question, in
    /// order. `skip` declines to answer instead (the agent is told so, with `message` as the
    /// user's note). `request` is the question's id, not its inbox item's.
    fn answer_question(&self, request: String, answers: Vec<QuestionAnswer>, skip: bool, message: Option<String>) -> CoreResult<()> {
        let _ = (request, answers, skip, message);
        unsupported("question.answer")
    }

    /// Debug hook (palette, only with `DRIVER_SHELL_DEBUG=1`): drop the live connection while
    /// the core stays up, so the reconnect + resync path can be exercised on demand.
    fn debug_drop_connection(&self) {}

    /// Quit Driver completely: asks the core to shut down (`shutdown`; sessions are detached and
    /// resume with the next core) and keeps this client from starting a new one.
    fn stop_core(&self) -> CoreResult<()> {
        Box::pin(async { Ok(()) })
    }

    // Plugins (`plugin.*`) of the open project.
    fn plugins(&self) -> CoreResult<Vec<PluginInfo>>;
    /// Approves the plugin's command and capabilities as the user saw them: `fingerprint` is the
    /// one shown, so a plugin that changed in between is refused instead of approved blind.
    fn plugin_activate(&self, name: String, fingerprint: Option<String>) -> CoreResult<PluginInfo>;
    fn plugin_disable(&self, name: String) -> CoreResult<PluginInfo>;
    fn plugin_restart(&self, name: String) -> CoreResult<PluginInfo>;
    /// Deletes the plugin folder from the project.
    fn plugin_remove(&self, name: String) -> CoreResult<()>;
    fn plugin_library(&self) -> CoreResult<Vec<LibraryPlugin>>;
    fn plugin_promote(&self, name: String) -> CoreResult<LibraryPlugin>;
    fn plugin_library_add(&self, name: String) -> CoreResult<PluginInfo>;
    /// Replaces the project copy with the (newer) library copy; it needs activation again.
    fn plugin_library_update(&self, name: String) -> CoreResult<PluginInfo>;
    /// Text of one file of a plugin for the read-only code viewer (activation requests, the
    /// Plugins view), checked against `file.hash`, the hash in the listing the user is shown: a
    /// file that changed since fails with `PluginChanged` 1072 instead of showing other code.
    /// Project plugins go through the core (`plugin.file`); library copies are read from their
    /// folder (the core has no method for those).
    fn plugin_file(&self, from: PluginFiles, file: driver_proto::gateway::PluginFile) -> CoreResult<String> {
        Box::pin(async move {
            match from {
                PluginFiles::Library(dir) => read_plugin_file(&dir, &file),
                PluginFiles::Project(_) => Err(CoreError { code: -32601, message: "This core does not support plugin.file yet.".into(), refusal: None }.into()),
            }
        })
    }

    // Panels (`panel.*`): MCP Apps views of active plugins.
    fn panel_fetch(&self, plugin: String, uri: String) -> CoreResult<PanelContent>;
    /// `tools/call` from a panel: goes to that plugin's server only; the core refuses tools not
    /// visible to apps.
    fn panel_call_tool(&self, plugin: String, name: String, arguments: serde_json::Value, session_id: Option<SessionId>) -> CoreResult<serde_json::Value>;
    fn panel_read_resource(&self, plugin: String, uri: String) -> CoreResult<serde_json::Value>;
    /// `ui/message` from a panel: becomes a draft (`CoreEvent::SessionDraft`); never sent.
    fn panel_message(&self, plugin: String, panel: Option<String>, session_id: Option<SessionId>, text: String) -> CoreResult<()>;

    // Live session options and quick chat (`session.set_options`, `quick.*`). The defaults
    // answer like a core without them.
    /// `session.set_options`: model, effort and/or advisor model for the session's next turn.
    /// `None` leaves a value as it is, `Some(None)` goes back to the backend's default (no
    /// advisor). An idle backend process restarts through its resume on the next message.
    fn set_session_options(
        &self,
        _session: SessionId,
        _model: Option<Option<String>>,
        _effort: Option<Option<Effort>>,
        _advisor: Option<Option<String>>,
    ) -> CoreResult<()> {
        unsupported("session.set_options")
    }
    /// `session.btw`: a side question about the session, answered by a read-only fork of its
    /// conversation without disturbing it (idle or mid-turn). Returns the `btw_id`; the answer
    /// arrives as `CoreEvent::BtwDone`.
    fn session_btw(&self, _session: SessionId, _question: String) -> CoreResult<String> {
        unsupported("session.btw")
    }
    /// `session.limit_action`: what happens at the reset of the usage limit that stopped the
    /// session (`Resume` resumes it then, `Snooze` only says it can continue, `Off` disarms).
    /// The session comes back through `session.upserted`.
    fn set_limit_action(&self, _session: SessionId, _action: LimitAction) -> CoreResult<()> {
        unsupported("session.limit_action")
    }
    /// `session.edit_from`: "Edit from here" on the user message at project seq `seq`. The
    /// worktree's files go back to the state before it (and the conversation, when the backend
    /// can resume there); the result carries the message's text for the composer. The session
    /// comes back through `session.upserted`.
    fn edit_from(&self, _session: SessionId, _seq: i64) -> CoreResult<EditFrom> {
        unsupported("session.edit_from")
    }
    /// `quick.list`: the active quick chat and the archived ones (newest first). The shell gets
    /// the same from the project snapshot and `session.upserted`; this is for re-reads.
    #[allow(dead_code)]
    fn quick_list(&self) -> CoreResult<QuickChats> {
        Box::pin(async { Ok(QuickChats::default()) })
    }
    /// `quick.send`: a message to the active quick chat, starting it (in the user's checkout)
    /// when it is empty. Returns the chat's session id.
    /// `advisor`: `Some("")` turns the advisor off, `None` leaves it as it is.
    fn quick_send(&self, _text: String, _model: Option<String>, _effort: Option<Effort>, _advisor: Option<String>) -> CoreResult<SessionId> {
        unsupported("quick.send")
    }
    /// [`CoreClient::quick_send`] with images (the text may then be empty).
    fn quick_send_with(
        &self,
        text: String,
        images: Vec<Attachment>,
        model: Option<String>,
        effort: Option<Effort>,
        advisor: Option<String>,
    ) -> CoreResult<SessionId> {
        if images.is_empty() {
            return self.quick_send(text, model, effort, advisor);
        }
        unsupported("images")
    }
    /// `quick.new`: archives the active chat; the next message starts a new one.
    fn quick_new(&self) -> CoreResult<()> {
        unsupported("quick.new")
    }
    /// `quick.open`: makes an archived chat the active one again.
    fn quick_open(&self, _session: SessionId) -> CoreResult<()> {
        unsupported("quick.open")
    }

    // Audit loop (`audit.*`, `proposal.*`, `check.*`). The defaults answer like a core without
    // the audit methods (-32601), so an older core degrades to "not available" instead of failing.
    /// `audit.start`: an audit session (from a hint, over a reference repository, or general).
    fn audit_start(&self, _request: AuditStart) -> CoreResult<SessionId> {
        unsupported("audit.start")
    }
    /// `audit.continue`: an audit or init session paused at its token limit goes on (Stop is
    /// `stop_session`).
    fn audit_continue(&self, _session: SessionId) -> CoreResult<()> {
        unsupported("audit.continue")
    }
    /// `proposal.list`: open proposals (and decided ones with `include_decided`). The shell gets
    /// pending proposals as inbox items; this stays for a history of decided ones.
    #[allow(dead_code)]
    fn proposals(&self, _include_decided: bool) -> CoreResult<Vec<audit::Proposal>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// `proposal.decide`: applies (or rejects) the proposal; nothing changes before this.
    fn decide_proposal(&self, _id: String, _decision: ProposalDecision) -> CoreResult<()> {
        unsupported("proposal.decide")
    }
    /// `check.run`: the project's checks on a changeset (or the user's checkout when `None`).
    /// Progress and results also arrive as `CoreEvent::ChecksUpdated`.
    fn check_run(&self, _target: Option<ChangesetId>) -> CoreResult<Vec<audit::CheckResult>> {
        unsupported("check.run")
    }
    /// `check.list`.
    fn check_list(&self) -> CoreResult<CheckList> {
        Box::pin(async { Ok(CheckList::default()) })
    }

    // Usage (`usage.summary`).
    /// `usage.summary`: where context tokens went, for one session or (`None`) the project.
    fn usage_summary(&self, _session: Option<SessionId>) -> CoreResult<UsageSummary> {
        unsupported("usage.summary")
    }
    /// `usage.limits`: the plan's limits (share used, resets); `refresh` asks the backend
    /// again instead of taking the core's cached answer.
    fn usage_limits(&self, _refresh: bool) -> CoreResult<UsageLimits> {
        unsupported("usage.limits")
    }

    // Skills, guidelines, manual guide (`skill.*`, `guideline.list`, `manual.*`).
    /// `skill.list`: project skills and library skills not in the project.
    fn skill_list(&self) -> CoreResult<Vec<audit::SkillInfo>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// `skill.get`: the skill folder's files (`SKILL.md` first) with their text.
    fn skill_get(&self, _name: String, _scope: Option<audit::SkillScope>) -> CoreResult<Vec<audit::ProposalFile>> {
        unsupported("skill.get")
    }
    /// `skill.promote`: copies a project skill into the user's library.
    fn skill_promote(&self, _name: String) -> CoreResult<()> {
        unsupported("skill.promote")
    }
    /// `skill.library.add`: copies a library skill into the project.
    fn skill_library_add(&self, _name: String) -> CoreResult<()> {
        unsupported("skill.library.add")
    }
    /// `skill.library.update`: replaces the project copy with the library copy (explicit only).
    fn skill_library_update(&self, _name: String) -> CoreResult<()> {
        unsupported("skill.library.update")
    }
    /// `skill.remove`: deletes the project skill folder (the user's own action, confirmed first).
    fn skill_remove(&self, _name: String) -> CoreResult<()> {
        unsupported("skill.remove")
    }
    /// `skill.save`: writes a project skill (`content` is `SKILL.md`); used for a new skill from
    /// the template. Returns the repository-relative paths written.
    fn skill_save(&self, _name: String, _content: String, _files: Option<Vec<audit::ProposalFile>>) -> CoreResult<Vec<String>> {
        unsupported("skill.save")
    }
    /// `guideline.list`.
    fn guideline_list(&self) -> CoreResult<GuidelineSet> {
        Box::pin(async { Ok(GuidelineSet::default()) })
    }
    /// `manual.get`.
    fn manual_get(&self) -> CoreResult<Option<ManualInfo>> {
        Box::pin(async { Ok(None) })
    }
    /// `manual.ensure`: creates `.driver/manual.md` from the template when missing.
    fn manual_ensure(&self) -> CoreResult<ManualInfo> {
        unsupported("manual.ensure")
    }

    // Project manager (`manager.*`).

    /// `manager.start`: starts the project's manager; `prompt` is its first message (`None`:
    /// look at the board and report).
    fn manager_start(&self, _prompt: Option<String>) -> CoreResult<SessionId> {
        unsupported("manager.start")
    }
    /// `manager.get`: its instructions (`.driver/manager.md`) and its open session.
    fn manager_get(&self) -> CoreResult<ManagerInfo> {
        unsupported("manager.get")
    }
    /// `manager.save`: replaces `.driver/manager.md` (empty text deletes it).
    fn manager_save(&self, _instructions: String) -> CoreResult<ManagerInfo> {
        unsupported("manager.save")
    }
    /// Every report of the project's managers so far (`events.query` on `manager_report`),
    /// oldest first.
    fn manager_reports(&self) -> CoreResult<Vec<ManagerReport>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    // Init mode (`init.*`).
    /// `init.preview`: what an import would read (`~/.claude/projects`, read-only); no model.
    fn init_preview(&self, _extra_roots: Vec<String>) -> CoreResult<CliHistoryPreview> {
        unsupported("init.preview")
    }
    /// `init.start`: the import session over the CLI history minus `exclude`.
    fn init_start(&self, _exclude: Vec<String>, _extra_roots: Vec<String>, _run: RunSpec) -> CoreResult<SessionId> {
        unsupported("init.start")
    }
    /// `init.status`.
    fn init_status(&self) -> CoreResult<InitStatusInfo> {
        Box::pin(async { Ok(InitStatusInfo::default()) })
    }
    /// `init.outcome`: the validated results of the last init session (also pushed as
    /// `CoreEvent::InitOutcome`).
    fn init_outcome(&self) -> CoreResult<InitOutcomeState> {
        Box::pin(async { Ok(InitOutcomeState::default()) })
    }
    /// `init.apply`: creates the kept suggestions (with the user's edits), the plugin cards and
    /// the extra cards in one step, or nothing. Called with an empty request it only closes the
    /// outcome. Returns the ids of the created cards, in the core's order.
    fn init_apply(&self, _apply: InitApply) -> CoreResult<Vec<CardId>> {
        unsupported("init.apply")
    }

    // External MCP servers (`mcp.*`) of the open project. Secrets are write-only: the shell
    // sets, deletes and asks "is it set", it never gets a value back. The defaults answer like
    // a core without connections.
    /// `mcp.list`: every server the project sees (its own, the global ones, pending requests).
    fn mcp_servers(&self) -> CoreResult<Vec<McpServerInfo>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// `mcp.save`: adds or replaces a definition by name in `scope` (approved as saved).
    fn mcp_save(&self, _scope: McpScope, _server: McpServerConfig) -> CoreResult<McpServerInfo> {
        unsupported("mcp.save")
    }
    /// `mcp.remove`: deletes the definition (`scope` `None`: the project's, else the global one).
    fn mcp_remove(&self, _name: String, _scope: Option<McpScope>) -> CoreResult<()> {
        unsupported("mcp.remove")
    }
    /// `mcp.set_enabled`: on or off in this project; never approves a pending server.
    fn mcp_set_enabled(&self, _name: String, _enabled: bool) -> CoreResult<McpServerInfo> {
        unsupported("mcp.set_enabled")
    }
    /// `mcp.approve`: approves a pending server as the user saw it (`fingerprint`); a changed
    /// definition fails with `McpChanged` 1074.
    fn mcp_approve(&self, _name: String, _fingerprint: Option<String>) -> CoreResult<McpServerInfo> {
        unsupported("mcp.approve")
    }
    /// `mcp.reconnect`: drops the connection and connects now (a failure shows in the state).
    fn mcp_reconnect(&self, _name: String) -> CoreResult<McpServerInfo> {
        unsupported("mcp.reconnect")
    }
    /// `mcp.secret_set`: the value goes to the keychain; never logged, never returned.
    fn mcp_secret_set(&self, _name: String, _value: String) -> CoreResult<McpSecret> {
        unsupported("mcp.secret_set")
    }
    /// `mcp.secret_delete`.
    fn mcp_secret_delete(&self, _name: String) -> CoreResult<McpSecret> {
        unsupported("mcp.secret_delete")
    }
    /// `mcp.secret_status`: whether each name is set.
    #[allow(dead_code)]
    fn mcp_secret_status(&self, _names: Vec<String>) -> CoreResult<Vec<McpSecret>> {
        unsupported("mcp.secret_status")
    }
}

/// A `CoreResult` error for a feature the connected core does not offer yet.
/// The core's blob folder (`<data dir>/blobs`): set on connect (the mock sets its own).
static BLOB_DIR: parking_lot::RwLock<Option<PathBuf>> = parking_lot::RwLock::new(None);

pub fn set_blob_dir(dir: PathBuf) {
    *BLOB_DIR.write() = Some(dir);
}

/// Where the core keeps image blobs; `None` before the first connection.
pub fn blob_dir() -> Option<PathBuf> {
    BLOB_DIR.read().clone()
}

pub fn unsupported<T: Send + 'static>(method: &'static str) -> CoreResult<T> {
    Box::pin(async move {
        Err(anyhow::Error::new(CoreError {
            code: -32601,
            message: format!("This core does not support {method} yet."),
            refusal: None,
        }))
    })
}

/// Where the code viewer reads a plugin's files from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginFiles {
    /// A plugin of the open project, by name (`.driver/plugins/<name>`).
    Project(String),
    /// A library copy, by its folder.
    Library(String),
}

/// `PluginChanged` (1072): the file is not the one the listing showed.
pub const PLUGIN_CHANGED: i64 = 1072;

/// `McpChanged` (1074): the MCP server definition is not the one the user approved.
pub const MCP_CHANGED: i64 = 1074;

/// Names of the `${secret:NAME}` placeholders in a server's env or header values (sorted, each
/// once): the secrets it needs. Placeholders elsewhere are refused by the core.
pub fn mcp_secret_names(t: &McpTransport) -> Vec<String> {
    let values: Vec<&String> = match t {
        McpTransport::Stdio { env, .. } => env.values().collect(),
        McpTransport::Http { headers, .. } => headers.values().collect(),
    };
    let mut names = std::collections::BTreeSet::new();
    for v in values {
        let mut rest = v.as_str();
        while let Some(at) = rest.find("${secret:") {
            rest = &rest[at + "${secret:".len()..];
            let Some(end) = rest.find('}') else { break };
            if valid_secret_name(&rest[..end]) {
                names.insert(rest[..end].to_string());
            }
            rest = &rest[end + 1..];
        }
    }
    names.into_iter().collect()
}

/// A server name the core accepts: lowercase letters, digits, `-` and `_`, starting with a
/// letter or digit, at most 64 characters.
pub fn valid_mcp_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// A secret name the core accepts: letters, digits, `_`, `-`, `.`, at most 64 characters.
pub fn valid_secret_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Reads `file.path` (relative, `/` separators) below the plugin folder `dir` and checks it
/// against `file.hash` (FNV-1a 64, as the core lists it); refuses anything that leaves the
/// folder, and files over 4 MiB (the core's limit).
pub fn read_plugin_file(dir: &str, file: &driver_proto::gateway::PluginFile) -> anyhow::Result<String> {
    let path = file.path.as_str();
    let rel = std::path::Path::new(path);
    if rel.is_absolute() || rel.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
        anyhow::bail!("{path}: not a file of the plugin");
    }
    let root = std::fs::canonicalize(dir)?;
    let full = std::fs::canonicalize(root.join(rel))?;
    if !full.starts_with(&root) {
        anyhow::bail!("{path}: outside the plugin folder");
    }
    let meta = std::fs::metadata(&full)?;
    if meta.len() > 4 * 1024 * 1024 {
        anyhow::bail!("{path}: {} KiB, too large to show", meta.len() / 1024);
    }
    let bytes = std::fs::read(&full)?;
    let hash = format!("{:016x}", fnv1a(&bytes));
    if hash != file.hash {
        return Err(CoreError { code: PLUGIN_CHANGED, message: format!("{path} changed since it was listed"), refusal: None }.into());
    }
    Ok(file_text(bytes))
}

/// The viewer's text of a file: binary files are not shown.
pub fn file_text(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(e) => format!("(binary file, {} bytes; not shown)", e.as_bytes().len()),
    }
}

/// 64-bit FNV-1a, the core's file hash.
pub fn fnv1a(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod mcp_name_tests {
    use super::*;

    #[test]
    fn secret_placeholders_are_found_in_env_and_header_values() {
        let env = [("A".to_string(), "${secret:TOKEN}".to_string()), ("B".to_string(), "x ${secret:B.2} ${secret:TOKEN} ${secret:bad name}".to_string())];
        let t = McpTransport::Stdio { command: "${secret:NOPE}".into(), args: Vec::new(), env: env.into_iter().collect(), cwd: None };
        assert_eq!(mcp_secret_names(&t), vec!["B.2".to_string(), "TOKEN".to_string()]);
        let h = [("Authorization".to_string(), "Bearer ${secret:GH}".to_string())];
        let t = McpTransport::Http { url: "https://x/${secret:U}".into(), headers: h.into_iter().collect() };
        assert_eq!(mcp_secret_names(&t), vec!["GH".to_string()]);
    }

    #[test]
    fn names_follow_the_core_rules() {
        assert!(valid_mcp_name("github") && valid_mcp_name("pg-2_x"));
        assert!(!valid_mcp_name("GitHub") && !valid_mcp_name("-x") && !valid_mcp_name("") && !valid_mcp_name("a.b"));
        assert!(valid_secret_name("GITHUB_TOKEN") && valid_secret_name("a.b-c"));
        assert!(!valid_secret_name("a b") && !valid_secret_name("") && !valid_secret_name(&"x".repeat(65)));
    }
}

#[cfg(test)]
mod plugin_file_tests {
    use super::*;
    use driver_proto::gateway::PluginFile;

    #[test]
    fn library_files_are_checked_against_the_listed_hash() {
        let dir = std::env::temp_dir().join(format!("driver-shell-pf-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("server")).unwrap();
        std::fs::write(dir.join("server/index.mjs"), "export {}\n").unwrap();
        let d = dir.to_string_lossy().to_string();
        let listed = |hash: String| PluginFile { path: "server/index.mjs".into(), hash, size: 10 };
        let good = format!("{:016x}", fnv1a(b"export {}\n"));
        assert_eq!(read_plugin_file(&d, &listed(good.clone())).unwrap(), "export {}\n");
        let err = read_plugin_file(&d, &listed("0000000000000000".into())).unwrap_err();
        assert_eq!(err.downcast_ref::<CoreError>().map(|e| e.code), Some(PLUGIN_CHANGED));
        let outside = PluginFile { path: "../x".into(), hash: good, size: 1 };
        assert!(read_plugin_file(&d, &outside).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
