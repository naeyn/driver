//! Audit loop and init-mode wire types (spec "Skills, guidelines and the audit loop",
//! "Trust boundary", Workflow 1).
//!
//! Plain serde data shared by the core and the shell. All logic (signals, hints,
//! proposal validation and application, checks, guideline rendering, CLI history
//! import) lives in `crates/driver-audit`. These types are not re-exported at the
//! crate root; use `driver_proto::audit::…`.
//!
//! Token numbers in this module are estimates (about four characters per token);
//! the shell labels them as such.

use serde::{Deserialize, Serialize};

use crate::agreement::{PermissionRule, Preset};
use crate::ids::SessionId;
use crate::Timestamp;

// ---------------------------------------------------------------------------
// evidence

/// Where one piece of evidence points.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum EvidenceSource {
    /// One event of the project's event log.
    Event {
        #[serde(default)]
        session_id: Option<SessionId>,
        seq: i64,
    },
    /// An app session as a whole.
    Session { session_id: SessionId },
    /// An imported Claude Code CLI session (init mode). `line` is the 1-based line in
    /// the transcript file, `uuid` the record's uuid when it has one.
    CliSession {
        cli_session_id: String,
        #[serde(default)]
        line: Option<u64>,
        #[serde(default)]
        uuid: Option<String>,
    },
    /// A file in the project: repository-relative, `/` separators.
    File {
        path: String,
        #[serde(default)]
        line: Option<u32>,
    },
    /// A file in a reference repository (Workflow 1). `repo` is the label the
    /// extraction brief gave the repository.
    ReferenceFile {
        repo: String,
        path: String,
        #[serde(default)]
        line: Option<u32>,
    },
    /// A check in `.driver/checks/` (its file name).
    Check { check: String },
}

/// One piece of evidence with a short human explanation.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Evidence {
    #[serde(flatten)]
    pub source: EvidenceSource,
    /// E.g. "review requested changes on src/a.rs". May be empty.
    #[serde(default)]
    pub note: String,
}

// ---------------------------------------------------------------------------
// signals

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    Correction,
    Repetition,
    UnusedWeight,
    DeadReference,
    Friction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorrectionKind {
    /// A review requested changes.
    ChangesRequested,
    /// A changeset was discarded in review.
    Discarded,
    /// The user denied a permission request.
    PermissionDenied,
    /// The user rewrote lines (review edit or take-over/hand-back).
    UserEdit,
    /// The user interrupted a turn and sent a new instruction.
    InterruptedRedirect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepetitionKind {
    /// The same sequence of (normalised) shell commands.
    Commands,
    /// The user explained the same thing again (similar sentences in prompts).
    Instruction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeightKind {
    Skill,
    McpServer,
    /// A tool definition served (e.g. by the gateway) but never called.
    Tool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceKind {
    /// A path in a code span or prose.
    Path,
    /// A Markdown link target.
    Link,
    /// A command whose target (package, script, make target, …) is gone.
    Command,
    /// A script or file argument of a command.
    Script,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrictionKind {
    /// A check keeps failing (on the same rule).
    CheckFailing,
    /// The user approves the same permission prompt again and again.
    PermissionPrompt,
}

/// Kind-specific data of a signal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SignalDetail {
    Correction {
        correction: CorrectionKind,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        tool: Option<String>,
        /// Comment, denial message or new instruction (trimmed).
        #[serde(default)]
        text: Option<String>,
    },
    Repetition {
        repetition: RepetitionKind,
        /// Normalised commands in order, or the representative sentence(s).
        pattern: Vec<String>,
        sessions: u32,
        occurrences: u32,
        /// Every command of the pattern is already named in a guideline, skill or
        /// the manual guide.
        #[serde(default)]
        documented: bool,
    },
    UnusedWeight {
        weight: WeightKind,
        name: String,
        /// Sessions in which it was loaded.
        sessions_loaded: u32,
        /// Estimated standing cost per session.
        est_tokens: u64,
    },
    DeadReference {
        /// File that names the reference (repository-relative).
        file: String,
        /// 1-based line.
        line: u32,
        reference: String,
        reference_kind: ReferenceKind,
        reason: String,
        /// A likely new location (same file name elsewhere in the repository).
        #[serde(default)]
        suggestion: Option<String>,
    },
    Friction {
        friction: FrictionKind,
        /// Check file name, or `tool: normalised request` for permission prompts.
        name: String,
        #[serde(default)]
        rule: Option<String>,
        failures: u32,
        runs: u32,
    },
}

/// A fact computed from the event log (and the repository) without a model call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Signal {
    /// Stable fingerprint: the same finding computed again has the same id.
    pub id: String,
    pub kind: SignalKind,
    pub summary: String,
    pub detail: SignalDetail,
    pub evidence: Vec<Evidence>,
    /// Distinct app sessions involved.
    #[serde(default)]
    pub sessions: Vec<SessionId>,
    /// Repository paths involved.
    #[serde(default)]
    pub paths: Vec<String>,
}

// ---------------------------------------------------------------------------
// instructions, hints

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionKind {
    Guideline,
    Skill,
    Check,
    ManualGuide,
    WorkingAgreement,
}

/// A guideline (file stem), skill (folder name), check (file name) or the manual guide.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct InstructionRef {
    pub kind: InstructionKind,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HintTrigger {
    /// A correction touched paths that these guidelines/skills/checks cover.
    Correction { covered_by: Vec<InstructionRef> },
    /// A guideline, skill, check or the manual guide names something that is gone.
    DeadReference,
    /// The configured number of sessions was reached since the last such hint.
    SessionCount { sessions: u64 },
}

/// An inbox suggestion to run an audit, with the evidence collected so far.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hint {
    /// Stable key: the same trigger on the same subject has the same id.
    pub id: String,
    pub trigger: HintTrigger,
    pub title: String,
    pub summary: String,
    pub evidence: Vec<Evidence>,
    #[serde(default)]
    pub signal_ids: Vec<String>,
    /// Evidence items not shown in an earlier hint with this id.
    #[serde(default)]
    pub new_evidence: u32,
    pub raised_at: Timestamp,
}

// ---------------------------------------------------------------------------
// proposals

/// What a proposal changes.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProposalTarget {
    /// `.driver/skills/<name>/SKILL.md` (plus optional extra files in that folder).
    Skill { name: String },
    /// `.driver/guidelines/<name>.md`.
    Guideline { name: String },
    /// `.driver/checks/<name>`; the name includes the extension, e.g. `no-todo.ps1`.
    Check { name: String },
    /// `.driver/manual.md`.
    ManualGuide,
    /// The working agreement: never written by `apply`; the core confirms the rules
    /// with the user.
    WorkingAgreement,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalAction {
    Add,
    Edit,
    Remove,
}

/// One exact replacement: `old` must occur exactly once in the current text.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextEdit {
    pub old: String,
    pub new: String,
}

/// An extra file in a skill folder (scripts, references). Path relative to the
/// skill folder, `/` separators.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProposalFile {
    pub path: String,
    pub text: String,
}

/// The new content.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProposalContent {
    /// Removal.
    None,
    /// The complete new text. Checks always carry their full script here.
    Full {
        text: String,
        /// Skills only: further files in the skill folder.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<ProposalFile>,
    },
    /// Exact replacements on the current text (guidelines, skills, manual guide).
    Patch { edits: Vec<TextEdit> },
    /// Working agreement: the rule set the user confirms.
    Agreement {
        #[serde(default)]
        preset: Option<Preset>,
        rules: Vec<PermissionRule>,
        /// The user's sentence the rules came from, if any.
        #[serde(default)]
        instruction: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalState {
    Pending,
    Accepted,
    /// The user edited the content, then accepted (see `Proposal::edited_content`).
    EditedAccepted,
    Rejected,
}

/// Who produced the proposal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProposalOrigin {
    /// An audit session.
    Audit {
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    /// The init session that read the CLI history.
    Init {
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    /// Reference-repository extraction (Workflow 1).
    ReferenceRepos {
        repos: Vec<String>,
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    /// Computed without a model (removal of an unused skill, manual guide template).
    Automatic { reason: String },
    /// A work session (any preset) through the gateway tool `instructions.propose`.
    WorkSession { session_id: SessionId },
}

/// Standing context cost: tokens every session pays for the target (guideline block,
/// skill description), before and after the change. Estimates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCost {
    pub before_tokens: u64,
    pub after_tokens: u64,
    pub delta_tokens: i64,
}

/// What an agent (or the core) submits; validated into a [`Proposal`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProposalDraft {
    pub title: String,
    #[serde(default)]
    pub rationale: String,
    pub target: ProposalTarget,
    pub action: ProposalAction,
    pub content: ProposalContent,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
}

/// A proposed change to the project's instructions. Stored one file per proposal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    pub created: Timestamp,
    pub title: String,
    #[serde(default)]
    pub rationale: String,
    pub target: ProposalTarget,
    pub action: ProposalAction,
    pub content: ProposalContent,
    pub evidence: Vec<Evidence>,
    pub cost: ContextCost,
    pub origin: ProposalOrigin,
    pub state: ProposalState,
    /// Hash of the target's content when the proposal was made (absent: target did
    /// not exist). Used to detect that the target changed underneath.
    #[serde(default)]
    pub base_hash: Option<String>,
    /// Identity for "rejected, do not raise again": target and action.
    pub fingerprint: String,
    /// The user's edited version (state `edited_accepted`).
    #[serde(default)]
    pub edited_content: Option<ProposalContent>,
    #[serde(default)]
    pub decided: Option<Timestamp>,
    #[serde(default)]
    pub decision_note: Option<String>,
    /// Set once `apply` wrote the change.
    #[serde(default)]
    pub applied: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Created,
    Modified,
    Deleted,
}

/// One file `apply` wrote or removed (repository-relative, `/` separators).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub kind: FileChangeKind,
    /// Size after the change (0 when deleted).
    pub bytes: u64,
}

/// Rules a working-agreement proposal asks the user to confirm.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgreementChange {
    #[serde(default)]
    pub preset: Option<Preset>,
    pub rules: Vec<PermissionRule>,
    #[serde(default)]
    pub instruction: Option<String>,
}

/// Result of applying an accepted proposal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApplyOutcome {
    pub proposal_id: String,
    pub changes: Vec<FileChange>,
    /// Working-agreement proposals: nothing is written; the core confirms these.
    #[serde(default)]
    pub agreement: Option<AgreementChange>,
}

// ---------------------------------------------------------------------------
// checks

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// Exit code 0.
    Passed,
    /// Non-zero exit code.
    Failed,
    /// Killed (with its process tree) at the timeout.
    TimedOut,
    /// Could not run: no interpreter, spawn failure, bad configuration.
    Error,
    /// `applies_to` matched none of the changed files.
    Skipped,
}

/// The result of one check run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckResult {
    /// Display name (from `checks.toml`, else the file name).
    pub name: String,
    /// File name in `.driver/checks/`.
    pub file: String,
    #[serde(default)]
    pub rule: Option<String>,
    pub status: CheckStatus,
    #[serde(default)]
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    /// The last non-empty output lines (stderr preferred), at most a few hundred bytes.
    pub message: String,
    /// Tail of stdout, capped.
    #[serde(default)]
    pub stdout_tail: String,
    /// Tail of stderr, capped.
    #[serde(default)]
    pub stderr_tail: String,
    /// Output was longer than the cap; only the tail is kept.
    #[serde(default)]
    pub truncated: bool,
}

/// A discovered check.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckInfo {
    pub name: String,
    pub file: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub rule: Option<String>,
    /// Interpreter family: `powershell`, `bash`, `python`, `node`, `cmd`.
    #[serde(default)]
    pub interpreter: Option<String>,
    pub timeout_secs: u32,
    #[serde(default)]
    pub applies_to: Vec<String>,
    /// Configuration problems; a check with problems still runs when it can.
    #[serde(default)]
    pub problems: Vec<String>,
}

// ---------------------------------------------------------------------------
// settings

fn d_hint_every() -> u32 {
    10
}
fn d_skill_unused() -> u32 {
    30
}
fn d_unused_signal() -> u32 {
    10
}
fn d_repetition() -> u32 {
    3
}
fn d_friction() -> u32 {
    3
}
fn d_token_limit() -> u64 {
    150_000
}
fn d_check_timeout() -> u32 {
    120
}
fn d_check_parallel() -> u32 {
    4
}
fn d_output_cap() -> u32 {
    64 * 1024
}
fn d_page_tokens() -> u32 {
    4_000
}

/// Per-project audit settings (all optional in `project.toml`; defaults from the spec).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditSettings {
    /// Raise a session-count hint every N finished sessions; 0 disables it.
    #[serde(default = "d_hint_every")]
    pub hint_every_sessions: u32,
    /// Propose removing a skill unused for this many sessions.
    #[serde(default = "d_skill_unused")]
    pub skill_unused_sessions: u32,
    /// Raise an unused-weight signal after this many sessions loaded without use.
    #[serde(default = "d_unused_signal")]
    pub unused_signal_sessions: u32,
    /// Repetition counts from this many distinct sessions.
    #[serde(default = "d_repetition")]
    pub repetition_min_sessions: u32,
    /// Friction counts from this many failures (or approvals).
    #[serde(default = "d_friction")]
    pub friction_min_failures: u32,
    /// An audit session pauses and asks at this many tokens.
    #[serde(default = "d_token_limit")]
    pub audit_token_limit: u64,
    /// Default per-check timeout.
    #[serde(default = "d_check_timeout")]
    pub check_timeout_secs: u32,
    /// Checks run in parallel up to this many at once.
    #[serde(default = "d_check_parallel")]
    pub check_parallelism: u32,
    /// Captured output per stream and check.
    #[serde(default = "d_output_cap")]
    pub check_output_cap_bytes: u32,
    /// Token budget of one event-log excerpt page for audit sessions.
    #[serde(default = "d_page_tokens")]
    pub page_tokens: u32,
}

impl Default for AuditSettings {
    fn default() -> Self {
        AuditSettings {
            hint_every_sessions: d_hint_every(),
            skill_unused_sessions: d_skill_unused(),
            unused_signal_sessions: d_unused_signal(),
            repetition_min_sessions: d_repetition(),
            friction_min_failures: d_friction(),
            audit_token_limit: d_token_limit(),
            check_timeout_secs: d_check_timeout(),
            check_parallelism: d_check_parallel(),
            check_output_cap_bytes: d_output_cap(),
            page_tokens: d_page_tokens(),
        }
    }
}

// ---------------------------------------------------------------------------
// skills view

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillScope {
    /// `.driver/skills/<name>/`.
    Project,
    /// `<appdata>/library/skills/<name>/`.
    Library,
}

/// How a project skill relates to the library copy of the same name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LibraryStatus {
    /// No library copy.
    NotInLibrary,
    /// Only the library has it (library entries).
    OnlyInLibrary,
    /// Identical content.
    Same,
    /// The library changed since the project copied it; the project did not.
    LibraryNewer,
    /// The project changed since it was copied in or promoted; the library did not.
    ProjectNewer,
    /// Both changed.
    Diverged,
    /// Different content and no copy record to tell which side changed.
    Differs,
}

/// Usage of a skill from the event log.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SkillUsage {
    /// Sessions in which the skill was available; `None` when the log does not
    /// record available skills.
    #[serde(default)]
    pub sessions_available: Option<u32>,
    /// Sessions in which it was invoked.
    pub sessions_invoked: u32,
    /// Invocations in total.
    pub invocations: u32,
    #[serde(default)]
    pub last_used: Option<Timestamp>,
    #[serde(default)]
    pub last_used_session: Option<SessionId>,
    /// Sessions started after the last use (all sessions when never used).
    #[serde(default)]
    pub sessions_since_last_use: Option<u32>,
}

/// One row of the skills view.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillInfo {
    pub name: String,
    pub scope: SkillScope,
    /// Folder path (absolute).
    pub path: String,
    #[serde(default)]
    pub description: String,
    /// Tokens every session pays: name and description in the backend's skill listing.
    pub standing_tokens: u64,
    /// Tokens loaded when the skill is invoked: the SKILL.md body.
    pub body_tokens: u64,
    pub body_bytes: u64,
    /// Files in the folder, SKILL.md included.
    pub files: u32,
    #[serde(default)]
    pub usage: SkillUsage,
    /// Ids of pending proposals targeting this skill.
    #[serde(default)]
    pub pending_proposals: Vec<String>,
    #[serde(default)]
    pub problems: Vec<String>,
    pub library: LibraryStatus,
}

// ---------------------------------------------------------------------------
// init mode

/// Card states an init session may suggest. Done is not one of them: finished work
/// is listed as [`DoneCandidate`] and never created as Done.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestedCardState {
    Backlog,
    Ready,
}

/// A card the init session suggests creating.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardSuggestion {
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub acceptance: String,
    pub suggested_state: SuggestedCardState,
    pub evidence: Vec<Evidence>,
}

/// Work that looks finished in the history; shown to the user, never created as Done.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DoneCandidate {
    pub title: String,
    #[serde(default)]
    pub note: String,
    pub evidence: Vec<Evidence>,
}

/// A plugin worth building. Not a proposal: nothing is written; the user can turn
/// it into a card ("Build plugin X") with one action.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginSuggestion {
    /// Suggested plugin folder name.
    pub name: String,
    pub summary: String,
    /// Tools it would provide.
    #[serde(default)]
    pub tools: Vec<String>,
    /// The panel it would show, if any.
    #[serde(default)]
    pub panel: Option<String>,
    /// Estimated benefit in words (e.g. "replaces ~12 manual lookups per week").
    #[serde(default)]
    pub benefit: String,
    pub evidence: Vec<Evidence>,
}

/// An item of the init session's output that failed validation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitRejection {
    pub item: String,
    pub reason: String,
}

/// Validated output of an init session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InitOutcome {
    pub cards: Vec<CardSuggestion>,
    pub done_candidates: Vec<DoneCandidate>,
    pub skill_proposals: Vec<Proposal>,
    pub plugin_suggestions: Vec<PluginSuggestion>,
    #[serde(default)]
    pub rejected: Vec<InitRejection>,
}

// ---------------------------------------------------------------------------
// audit run

/// Where an audit (or init) session stands against its token limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenGateStatus {
    pub used_tokens: u64,
    pub limit_tokens: u64,
    /// The limit is reached: pause and ask before continuing.
    pub pause: bool,
}
