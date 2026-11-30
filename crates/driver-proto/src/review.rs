//! Changesets and review outcomes (spec "Review", "The review queue").

use serde::{Deserialize, Serialize};

use crate::audit::{CheckResult, CheckStatus};
use crate::diff::{DiffStats, HunkRef};
use crate::ids::{BackendId, CardId, ChangesetId, ProjectId, SessionId};
use crate::project::MergeStyle;
use crate::Timestamp;

/// Lifecycle of a changeset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangesetState {
    /// Waiting in the review queue.
    Queued,
    /// The user commented; the session is working on the comments. Re-queued when
    /// its next turn ends.
    ChangesRequested,
    /// Approved and merged. Final.
    Merged,
    /// Discarded; the commits are kept under `discarded_ref` until `expires`. Final.
    Discarded,
}

impl ChangesetState {
    pub fn as_str(self) -> &'static str {
        match self {
            ChangesetState::Queued => "queued",
            ChangesetState::ChangesRequested => "changes_requested",
            ChangesetState::Merged => "merged",
            ChangesetState::Discarded => "discarded",
        }
    }
    pub fn is_final(self) -> bool {
        matches!(self, ChangesetState::Merged | ChangesetState::Discarded)
    }
}

/// Whether the changeset still merges cleanly into its base branch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mergeability {
    #[default]
    Unknown,
    Clean,
    Conflicts,
}

/// What a session changed in its worktree, measured against its base branch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Changeset {
    pub id: ChangesetId,
    pub project_id: ProjectId,
    /// `None` for a leftover worktree opened as a review.
    #[serde(default)]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub card_id: Option<CardId>,
    /// Card title or session title.
    pub title: String,
    pub backend: BackendId,
    pub state: ChangesetState,
    /// Branch holding the work, e.g. `driver/<session-id>`.
    pub branch: String,
    /// Branch it merges into.
    pub base_branch: String,
    /// Merge base with `base_branch` at the last update.
    pub base_commit: String,
    /// Tip of `branch` at the last update.
    pub head_commit: String,
    /// Worktree path; `None` once removed.
    #[serde(default)]
    pub worktree: Option<String>,
    pub stats: DiffStats,
    pub mergeable: Mergeability,
    /// The base branch moved and the changeset no longer merges cleanly; the session
    /// should bring its branch up to date (`review.resolve_conflicts`,
    /// `review.request_update`).
    #[serde(default)]
    pub needs_update: bool,
    /// Files that conflicted with `base_branch` at the last merge test, repository
    /// relative with `/` separators. Empty when it merges cleanly, when it was never
    /// tested, or when git could not name them. `review.resolve_conflicts` lists them
    /// to the session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
    /// Starts at 1 and only grows. Bumped whenever the branch tip (and so the
    /// `review.diff` result) changes: an agent turn that changed files, a user edit
    /// (`review.edit`, `review.edit_lines`), an update onto the moved base branch; also
    /// when the changeset re-enters the queue after review comments. Every bump comes
    /// with `changeset.updated`; a review view refetches `review.diff` when it sees a
    /// higher revision. Changes that do not touch the diff (`mergeable`,
    /// `needs_update`, `state`) send `changeset.updated` without a bump.
    pub revision: u32,
    /// Review history, oldest first.
    #[serde(default)]
    pub reviews: Vec<Review>,
    #[serde(default)]
    pub merged_commit: Option<String>,
    /// Hidden ref keeping a discarded changeset, e.g. `refs/driver/discarded/<id>`.
    #[serde(default)]
    pub discarded_ref: Option<String>,
    /// When a discarded changeset is pruned.
    #[serde(default)]
    pub expires: Option<Timestamp>,
    pub created: Timestamp,
    pub updated: Timestamp,
    /// Results of the project's checks (`.driver/checks/`) on `checks_revision`.
    /// `None`: not run yet; empty: the project has no checks. The checks run when the
    /// changeset enters review and on each new revision (`checks.updated`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_checks: Option<Vec<CheckResult>>,
    /// The revision `audit_checks` belong to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_revision: Option<u32>,
    /// The checks are running right now.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checks_running: bool,
    /// The sentence of the agent's last message saying it did not test or verify the
    /// work (e.g. "I couldn't run the tests here."). Set from each completed turn that
    /// produced or kept this revision; `None` when the message said nothing of the kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub untested: Option<String>,
}

impl Changeset {
    /// Names of checks that failed, timed out or could not run on the latest checked
    /// revision. Failing checks block only a waived (unreviewed) merge; a manual
    /// `review.approve` is never blocked by them.
    pub fn failing_checks(&self) -> Vec<String> {
        self.audit_checks
            .iter()
            .flatten()
            .filter(|c| check_blocks(c.status))
            .map(|c| c.name.clone())
            .collect()
    }
}

/// Whether a check result counts as failing (blocks a waived merge).
pub fn check_blocks(status: CheckStatus) -> bool {
    matches!(
        status,
        CheckStatus::Failed | CheckStatus::TimedOut | CheckStatus::Error
    )
}

/// The user's verdict on one revision of a changeset (spec "Review").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewOutcome {
    Approved,
    ChangesRequested,
    Discarded,
    /// Merged without review under a waiver (M2+).
    Waived,
}

/// One recorded review.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Review {
    pub outcome: ReviewOutcome,
    pub revision: u32,
    pub at: Timestamp,
    #[serde(default)]
    pub comments: Vec<ReviewComment>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub merge_style: Option<MergeStyle>,
}

/// A comment on a hunk or line of a changeset.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewComment {
    /// File path (repository-relative).
    pub path: String,
    /// Hunk index within the file, as returned by `review.diff`.
    #[serde(default)]
    pub hunk: Option<u32>,
    /// Line number in the new file (or in the old one for removed lines with
    /// `old_side`).
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub old_side: bool,
    pub body: String,
}

impl ReviewComment {
    pub fn hunk_ref(&self) -> Option<HunkRef> {
        self.hunk.map(|h| HunkRef {
            path: self.path.clone(),
            hunk: h,
        })
    }
}

/// Row of the review queue.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueueEntry {
    pub changeset: Changeset,
    #[serde(default)]
    pub card_title: Option<String>,
    /// State of the changeset's session, if any.
    #[serde(default)]
    pub session_state: Option<crate::session::SessionState>,
    /// Names of the project checks failing on the changeset's latest checked
    /// revision (see `changeset.audit_checks` for all results).
    #[serde(default)]
    pub checks: Vec<String>,
    /// The commit message `review.approve` uses when it gets none: the card title and
    /// a summary of its description. Clients show it for editing before a merge.
    #[serde(default)]
    pub merge_message: Option<String>,
}

/// `data` of the git refusal errors (`WorktreeDirty`, `MergeConflicts`, `DirtyOverlap`,
/// `OperationInProgress`, `ConcurrentUpdate`, `CheckoutBlocked`, `NothingToMerge`,
/// `UnmergedWork`, `NotMergeable`, `StaleEdit`). All refusals happen before anything
/// was changed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitRefusal {
    /// The review engine's error kind in snake_case, e.g. `conflicts`, `dirty_overlap`,
    /// `stale_edit`.
    pub kind: String,
    /// Human-readable sentence (same as the error's `message`).
    #[serde(default)]
    pub message: String,
    /// Files involved (conflicting, overlapping or uncommitted), repository-relative.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// Working tree involved (the user's checkout or a session worktree).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Extra detail, e.g. git's stderr or the operation in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

// ---------------------------------------------------------------------- review guide

/// What a stop of a review guide asks the reviewer to weigh.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attention {
    /// Could break something: data loss, security, concurrency, error handling.
    Risk,
    /// Changes an interface others depend on: API, protocol, file format, config.
    Contract,
    /// A design choice with a cost the reviewer should agree to.
    Tradeoff,
    /// Changes what users see or how the product behaves.
    Product,
    /// Affects keyboard use, screen readers, contrast or other accessibility.
    Accessibility,
    /// Nothing in particular.
    #[default]
    None,
}

impl Attention {
    pub const ALL: [Attention; 6] = [
        Attention::Risk,
        Attention::Contract,
        Attention::Tradeoff,
        Attention::Product,
        Attention::Accessibility,
        Attention::None,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            Attention::Risk => "risk",
            Attention::Contract => "contract",
            Attention::Tradeoff => "tradeoff",
            Attention::Product => "product",
            Attention::Accessibility => "accessibility",
            Attention::None => "none",
        }
    }
}

/// A note on one line of an excerpt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideLineNote {
    /// Line number in the new version of the file (the old version for a deleted file).
    pub line: u32,
    pub note: String,
}

/// Lines of one changed file a stop points at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideExcerpt {
    /// A path of the changeset's diff (`FileDiff::path`).
    pub path: String,
    /// First and last line, inclusive, in the new version of the file (the old version
    /// for a deleted file).
    pub start_line: u32,
    pub end_line: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<GuideLineNote>,
}

/// One stop of a review guide's tour.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideStop {
    pub title: String,
    /// What changed here and why it matters (markdown).
    pub summary: String,
    #[serde(default)]
    pub attention: Attention,
    /// Renames, formatting, generated code and other changes that need no thought; they
    /// come last.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mechanical: bool,
    #[serde(default)]
    pub excerpts: Vec<GuideExcerpt>,
}

/// A read-only tour through a changeset, written by the backend on demand
/// (`review.write_guide`): stops in reading order, mechanical changes last, and the
/// questions the reviewer should still ask.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewGuide {
    pub changeset_id: ChangesetId,
    /// The changeset's `revision` and `head_commit` the guide was written for.
    pub revision: u32,
    pub head_commit: String,
    pub created_at: Timestamp,
    pub stops: Vec<GuideStop>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub cost_usd: f64,
}

/// `review.guide`: the stored guide of a changeset and its state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReviewGuideState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guide: Option<ReviewGuide>,
    /// The changeset changed since the guide was written (another revision or head).
    #[serde(default)]
    pub stale: bool,
    /// A guide is being written now; `review.guide_done` follows.
    #[serde(default)]
    pub writing: bool,
    /// Why the last attempt failed; cleared by the next one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
