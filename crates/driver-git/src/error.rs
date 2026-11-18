use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Everything that can go wrong in the review engine.
///
/// Variants that describe a refusal to protect work (`WorktreeDirty`, `UnmergedWork`,
/// `DirtyOverlap`, `Conflicts`, ...) are raised *before* anything was changed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("could not run git ({program}): {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },

    /// A git command exited unsuccessfully. `stderr` is git's own message.
    #[error("`git {args}` failed (exit code {code:?}) in {cwd}: {stderr}")]
    Git {
        args: String,
        cwd: PathBuf,
        code: Option<i32>,
        stderr: String,
    },

    #[error("git {found} is too old; {required} or newer is required")]
    GitTooOld { found: String, required: String },

    #[error("{path} is not inside a git working tree: {detail}")]
    NotARepository { path: PathBuf, detail: String },

    #[error("HEAD is detached; there is no current branch")]
    DetachedHead,

    #[error("invalid session id {0:?}: use 1-100 ASCII letters, digits, '.', '_' or '-'")]
    InvalidSessionId(String),

    /// A repository-relative path was absolute, escaped the tree, or named `.git`.
    #[error("invalid repository path {0:?}")]
    InvalidPath(String),

    #[error("invalid revision {0:?}")]
    InvalidRevision(String),

    #[error("{0} not found")]
    NotFound(String),

    #[error("branch {0} already exists")]
    BranchExists(String),

    #[error("worktree path {path} cannot be used: {reason}")]
    InvalidWorktreePath { path: PathBuf, reason: String },

    /// The worktree holds uncommitted (or untracked) changes and the operation needs it clean.
    #[error("worktree {path} has uncommitted changes in {} path(s)", paths.len())]
    WorktreeDirty { path: PathBuf, paths: Vec<String> },

    /// A session worktree is no longer on its `driver/<session>` branch.
    #[error("worktree {path} is on {actual}, expected {expected}")]
    UnexpectedHead {
        path: PathBuf,
        expected: String,
        actual: String,
    },

    #[error("a {operation} is in progress in {path}")]
    OperationInProgress { path: PathBuf, operation: String },

    /// Deleting this would lose work; repeat with `force` to delete anyway.
    #[error("{what} holds work that is not merged into {target}; pass force to delete it ({})", details.join("; "))]
    UnmergedWork {
        what: String,
        target: String,
        details: Vec<String>,
    },

    #[error("{branch} does not merge cleanly into {target}: conflicts in {}", paths.join(", "))]
    Conflicts {
        branch: String,
        target: String,
        paths: Vec<String>,
    },

    #[error("nothing to merge: {branch} is already contained in {target}")]
    NothingToMerge { branch: String, target: String },

    #[error("{target} cannot be fast-forwarded to {branch}")]
    NotFastForward { branch: String, target: String },

    #[error("{branch} contains merge commits, which the rebase style cannot replay")]
    MergeCommitsInHistory { branch: String },

    /// The target is checked out in `worktree` and uncommitted changes there touch
    /// paths the merge would rewrite. Nothing was changed.
    #[error("uncommitted changes in {worktree} overlap the merge: {}", paths.join(", "))]
    DirtyOverlap {
        worktree: PathBuf,
        paths: Vec<String>,
    },

    /// Git could not move the checked-out target (e.g. an untracked or ignored file would
    /// be overwritten, or a file is locked by another program on Windows). The target ref
    /// did not move; files git had already written before failing are put back
    /// (best effort, verified by tests), so the checkout is as before.
    #[error("git refused to update the checkout at {worktree}: {stderr}")]
    CheckoutBlocked { worktree: PathBuf, stderr: String },

    /// A ref changed between reading and writing it (someone else committed or moved it).
    #[error("{refname} changed concurrently: {detail}")]
    ConcurrentUpdate { refname: String, detail: String },

    /// An inline edit no longer matches the file on disk.
    #[error("the edit to {path} is stale: {reason}")]
    StaleEdit { path: String, reason: String },

    #[error("could not parse git output: {0}")]
    Parse(String),

    #[error("i/o error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// A serializable classification of [`Error`], for passing across process boundaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Spawn,
    Git,
    GitTooOld,
    NotARepository,
    DetachedHead,
    InvalidSessionId,
    InvalidPath,
    InvalidRevision,
    NotFound,
    BranchExists,
    InvalidWorktreePath,
    WorktreeDirty,
    UnexpectedHead,
    OperationInProgress,
    UnmergedWork,
    Conflicts,
    NothingToMerge,
    NotFastForward,
    MergeCommitsInHistory,
    DirtyOverlap,
    CheckoutBlocked,
    ConcurrentUpdate,
    StaleEdit,
    Parse,
    Io,
}

impl Error {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Error::Spawn { .. } => ErrorKind::Spawn,
            Error::Git { .. } => ErrorKind::Git,
            Error::GitTooOld { .. } => ErrorKind::GitTooOld,
            Error::NotARepository { .. } => ErrorKind::NotARepository,
            Error::DetachedHead => ErrorKind::DetachedHead,
            Error::InvalidSessionId(_) => ErrorKind::InvalidSessionId,
            Error::InvalidPath(_) => ErrorKind::InvalidPath,
            Error::InvalidRevision(_) => ErrorKind::InvalidRevision,
            Error::NotFound(_) => ErrorKind::NotFound,
            Error::BranchExists(_) => ErrorKind::BranchExists,
            Error::InvalidWorktreePath { .. } => ErrorKind::InvalidWorktreePath,
            Error::WorktreeDirty { .. } => ErrorKind::WorktreeDirty,
            Error::UnexpectedHead { .. } => ErrorKind::UnexpectedHead,
            Error::OperationInProgress { .. } => ErrorKind::OperationInProgress,
            Error::UnmergedWork { .. } => ErrorKind::UnmergedWork,
            Error::Conflicts { .. } => ErrorKind::Conflicts,
            Error::NothingToMerge { .. } => ErrorKind::NothingToMerge,
            Error::NotFastForward { .. } => ErrorKind::NotFastForward,
            Error::MergeCommitsInHistory { .. } => ErrorKind::MergeCommitsInHistory,
            Error::DirtyOverlap { .. } => ErrorKind::DirtyOverlap,
            Error::CheckoutBlocked { .. } => ErrorKind::CheckoutBlocked,
            Error::ConcurrentUpdate { .. } => ErrorKind::ConcurrentUpdate,
            Error::StaleEdit { .. } => ErrorKind::StaleEdit,
            Error::Parse(_) => ErrorKind::Parse,
            Error::Io { .. } => ErrorKind::Io,
        }
    }

    /// Git's stderr, when the error came from (or was refused by) a git command.
    pub fn git_stderr(&self) -> Option<&str> {
        match self {
            Error::Git { stderr, .. } | Error::CheckoutBlocked { stderr, .. } => Some(stderr),
            _ => None,
        }
    }

    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }
}
