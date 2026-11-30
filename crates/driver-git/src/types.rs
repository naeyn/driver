//! Plain data types returned by the review engine. All of them serialize with serde so
//! the core can pass them through unchanged.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

fn is_false(b: &bool) -> bool {
    !*b
}

/// A full git object id (40 hex chars for SHA-1 repositories, 64 for SHA-256).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Oid(String);

impl Oid {
    /// Accepts a full hexadecimal object id.
    pub fn parse(s: &str) -> Option<Oid> {
        let s = s.trim();
        if (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            Some(Oid(s.to_ascii_lowercase()))
        } else {
            None
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True for the all-zero id git uses for "no object".
    pub fn is_zero(&self) -> bool {
        self.0.bytes().all(|b| b == b'0')
    }

    pub fn short(&self) -> &str {
        &self.0[..self.0.len().min(10)]
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<std::ffi::OsStr> for Oid {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_ref()
    }
}

/// Author/committer identity for commits the engine creates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub name: String,
    pub email: String,
}

impl Identity {
    pub fn new(name: impl Into<String>, email: impl Into<String>) -> Self {
        Identity {
            name: name.into(),
            email: email.into(),
        }
    }

    /// The identity the app uses for its own commits (capturing agent work, snapshots).
    pub fn driver() -> Self {
        Identity::new("Agentic Driver", "driver@localhost")
    }
}

/// Parsed `git version`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    /// The full version string, e.g. `2.51.0.windows.1`.
    pub raw: String,
}

/// One entry of `git status` for a working tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusEntry {
    /// Repository-relative path with `/` separators.
    pub path: String,
    /// Two-letter porcelain code: index then worktree status, e.g. `" M"`, `"A "`,
    /// `"??"` for untracked, `"UU"` for unmerged.
    pub code: String,
}

impl StatusEntry {
    pub fn is_untracked(&self) -> bool {
        self.code == "??"
    }
    pub fn is_staged(&self) -> bool {
        let c = self.code.as_bytes()[0];
        c != b'.' && c != b' ' && c != b'?'
    }
}

/// A worktree registered with the repository (`git worktree list`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    /// Checked-out commit; `None` for an unborn branch.
    pub head: Option<Oid>,
    /// Checked-out branch (short name, e.g. `driver/abc`); `None` when detached. While a
    /// rebase or bisect runs there (HEAD detached), the branch being rebased/bisected.
    pub branch: Option<String>,
    /// Set when the branch is a driver session branch `driver/<session-id>`.
    pub session_id: Option<String>,
    /// The repository's main working tree.
    pub is_main: bool,
    pub locked: bool,
    /// Git considers it stale, typically because the directory is gone.
    pub prunable: bool,
}

/// A local branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchInfo {
    /// Full ref name, e.g. `refs/heads/driver/abc`.
    pub refname: String,
    /// Short name, e.g. `driver/abc`.
    pub name: String,
    pub tip: Oid,
    pub session_id: Option<String>,
}

/// One commit of a changeset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitInfo {
    pub oid: Oid,
    pub parents: Vec<Oid>,
    pub author: Identity,
    /// Author time, unix seconds.
    pub authored_at: i64,
    /// First line of the message.
    pub summary: String,
}

/// What a session changed: its branch measured against the target branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changeset {
    /// The changeset branch (short name).
    pub branch: String,
    pub tip: Oid,
    /// The target branch (short name).
    pub target: String,
    pub target_tip: Oid,
    /// Where the diff starts; `None` only for unrelated histories (diff from empty tree).
    pub merge_base: Option<Oid>,
    /// Commits in `merge_base..tip`, oldest first.
    pub commits: Vec<CommitInfo>,
    pub diff: crate::diff::Diff,
}

/// How a branch relates to its target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AheadBehind {
    pub merge_base: Option<Oid>,
    /// Commits on the branch that the target lacks.
    pub ahead: u32,
    /// Commits on the target that the branch lacks (non-zero means "needs update"
    /// if a rebase is wanted; mergeability is reported by `check_mergeable`).
    pub behind: u32,
}

/// How an approved changeset lands on the target branch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStyle {
    /// One new commit on the target with the caller's message (the default).
    #[default]
    Squash,
    /// A merge commit with two parents (target, branch) and the caller's message.
    MergeCommit,
    /// The branch's commits are replayed one by one on the target (authors and messages
    /// kept), then the target fast-forwards. Refuses histories containing merges.
    Rebase,
    /// Only moves the target if it is an ancestor of the branch.
    FastForwardOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeOptions {
    pub style: MergeStyle,
    /// Commit message for `Squash` and `MergeCommit`; ignored by the other styles.
    pub message: String,
    /// Author of the new commit; defaults to [`Repo::user_identity`](crate::Repo::user_identity).
    #[serde(default)]
    pub author: Option<Identity>,
    /// Committer of new commits; defaults to the same as the author.
    #[serde(default)]
    pub committer: Option<Identity>,
}

impl MergeOptions {
    pub fn squash(message: impl Into<String>) -> Self {
        MergeOptions {
            style: MergeStyle::Squash,
            message: message.into(),
            author: None,
            committer: None,
        }
    }

    pub fn with_style(style: MergeStyle, message: impl Into<String>) -> Self {
        MergeOptions {
            style,
            message: message.into(),
            author: None,
            committer: None,
        }
    }
}

/// Result of [`crate::Repo::stash_restore`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StashRestore {
    /// Applied cleanly and dropped.
    Restored,
    /// Applied with conflicts in these paths (markers in the files); the stash is kept.
    Conflicts { paths: Vec<String> },
    /// Not applied (e.g. an untracked file is in the way); the stash is kept.
    Failed { message: String },
}

/// Result of a successful merge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeOutcome {
    pub style: MergeStyle,
    /// The target branch (short name).
    pub target: String,
    pub old_tip: Oid,
    pub new_tip: Oid,
    /// Commits created by the merge (empty for a fast-forward).
    pub created: Vec<Oid>,
    /// The worktree whose checkout was moved forward because it had the target checked
    /// out; `None` when only the ref was updated.
    pub updated_checkout: Option<PathBuf>,
}

/// Whether a branch would still merge into the target right now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeCheck {
    pub branch_tip: Oid,
    pub target_tip: Oid,
    pub merge_base: Option<Oid>,
    pub ahead: u32,
    pub behind: u32,
    pub outcome: MergeCheckOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MergeCheckOutcome {
    /// Merges without conflicts; `tree` is the tree the merge would produce.
    Clean { tree: Oid },
    /// Conflicts in these paths: the changeset "needs update".
    Conflicts { paths: Vec<String> },
    /// The target already contains everything on the branch.
    AlreadyMerged,
    /// No common history.
    UnrelatedHistories,
}

impl MergeCheckOutcome {
    pub fn is_clean(&self) -> bool {
        matches!(self, MergeCheckOutcome::Clean { .. })
    }
}

/// A discarded changeset kept under `refs/driver/discarded/<session>/<unix-seconds>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscardedChangeset {
    pub session_id: String,
    /// Unix seconds when it was discarded.
    pub discarded_at: i64,
    pub tip: Oid,
    pub refname: String,
}

/// Identifies one checkout snapshot: `refs/driver/snapshots/<session>/<seq>`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SnapshotId {
    pub session_id: String,
    pub seq: u32,
}

impl SnapshotId {
    pub fn new(session_id: impl Into<String>, seq: u32) -> Self {
        SnapshotId {
            session_id: session_id.into(),
            seq,
        }
    }
    pub fn refname(&self) -> String {
        format!(
            "{}{}/{}",
            crate::util::SNAPSHOT_NS,
            self.session_id,
            self.seq
        )
    }
}

/// The state of a session worktree after one turn:
/// `refs/driver/checkpoints/<session>/turn/<n>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub session_id: String,
    pub turn: u32,
    /// The checkpoint commit (its parent is the worktree's HEAD at that time, if any).
    pub commit: Oid,
    pub tree: Oid,
    /// The worktree's HEAD when the checkpoint was taken.
    pub head: Option<Oid>,
    /// Unix seconds.
    pub created_at: i64,
    /// The backend's id of the turn's last message (where its conversation can be
    /// resumed), when known.
    pub resume_at: Option<String>,
}

impl Checkpoint {
    pub fn refname_of(session_id: &str, turn: u32) -> String {
        format!("{}{session_id}/turn/{turn}", crate::util::CHECKPOINT_NS)
    }
    pub fn refname(&self) -> String {
        Self::refname_of(&self.session_id, self.turn)
    }
}

/// A snapshot of the user's working tree (tracked + untracked, ignored files excluded).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: SnapshotId,
    /// The snapshot commit (its parent is the checkout's HEAD at that time, if any).
    pub commit: Oid,
    pub tree: Oid,
    /// The checkout's HEAD when the snapshot was taken.
    pub head: Option<Oid>,
    /// Unix seconds.
    pub created_at: i64,
}

/// What `restore_snapshot` did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreOutcome {
    /// Snapshot of the working tree taken just before restoring, so the restore itself
    /// can be undone.
    pub safety_snapshot: Snapshot,
    /// Paths whose content was written from the snapshot.
    pub written: Vec<String>,
    /// Paths that were deleted because the snapshot did not have them.
    pub removed: Vec<String>,
}

/// One inline edit made by the user during review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FileEdit {
    /// Replace (or create) the whole file. The content is written as given, except that
    /// when the existing file mostly uses CRLF and `content` contains no CRLF, its LFs are
    /// converted to CRLF (so an editor that normalised line endings does not rewrite
    /// every line).
    ReplaceFile {
        path: String,
        content: String,
    },
    /// Replace `old_line_count` lines starting at 1-based `start_line` with `new_lines`
    /// (given without line terminators). `old_line_count == 0` inserts before
    /// `start_line` (`start_line == line count + 1` appends). The file's line ending
    /// and its final-newline state are preserved. If `expected_old_lines` is set, the
    /// replaced lines must equal it (without terminators) or the edit is rejected as stale.
    ReplaceLines {
        path: String,
        start_line: u32,
        old_line_count: u32,
        new_lines: Vec<String>,
        #[serde(default)]
        expected_old_lines: Option<Vec<String>>,
    },
    DeleteFile {
        path: String,
    },
}

impl FileEdit {
    pub fn path(&self) -> &str {
        match self {
            FileEdit::ReplaceFile { path, .. }
            | FileEdit::ReplaceLines { path, .. }
            | FileEdit::DeleteFile { path } => path,
        }
    }
}

/// What `remove_session` deleted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedSession {
    pub worktree: Option<PathBuf>,
    pub branch: Option<String>,
    /// The deleted branch's tip, still in the object store until git gc.
    pub branch_tip: Option<Oid>,
}

/// Result of the crash-recovery scan.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftoverScan {
    /// One entry per session that still has a branch or worktree.
    pub sessions: Vec<SessionLeftover>,
    /// Directories under the given worktrees root that git does not know as worktrees.
    pub orphan_dirs: Vec<PathBuf>,
    /// Retention-managed refs (pruned by age, not by the scan).
    pub discarded: Vec<DiscardedChangeset>,
    pub snapshots: Vec<Snapshot>,
}

/// A session's branch and/or worktree found on disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLeftover {
    pub session_id: String,
    pub branch: Option<LeftoverBranch>,
    pub worktree: Option<LeftoverWorktree>,
    /// Uncommitted or untracked changes in the worktree (or an operation in progress,
    /// or the worktree is not on its session branch).
    pub has_uncommitted_changes: bool,
    /// Branch commits whose changes are not in the target and not kept by a discard ref.
    pub has_unmerged_commits: bool,
    /// Human-readable reasons for the two flags above.
    pub reasons: Vec<String>,
}

impl SessionLeftover {
    /// Nothing here exists only in this branch/worktree: safe to remove automatically.
    pub fn is_harmless(&self) -> bool {
        !self.has_uncommitted_changes && !self.has_unmerged_commits
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftoverBranch {
    pub refname: String,
    pub tip: Oid,
    /// Commits not reachable from the target.
    pub ahead: u32,
    /// The target already contains the branch's changes (ancestor, squash or rebase).
    pub integrated: bool,
    /// The tip is kept by a `refs/driver/discarded/...` ref.
    pub preserved_by_discard: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftoverWorktree {
    pub path: PathBuf,
    pub exists_on_disk: bool,
    /// Branch checked out there (short name), `None` when detached.
    pub branch: Option<String>,
    /// Uncommitted paths (status entries), empty when clean or missing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncommitted: Vec<StatusEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_in_progress: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
}
