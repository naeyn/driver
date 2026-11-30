//! `driver-git`: the review engine of Agentic Driver.
//!
//! A synchronous library over the `git` command line (no libgit2). Call it from blocking
//! tasks. Everything hangs off [`Repo`], opened at the user's checkout:
//!
//! * inspection: [`Repo::current_branch`], [`Repo::head`], [`Repo::status`],
//!   [`Repo::default_target_branch`];
//! * implementer worktrees on `driver/<session-id>` branches:
//!   [`Repo::create_worktree`], [`Repo::capture_worktree`], [`Repo::remove_session`];
//! * changesets and diffs: [`Repo::changeset`], [`Repo::session_changeset`], [`Repo::diff`];
//! * inline edits: [`Repo::commit_user_edits`];
//! * mergeability and merge: [`Repo::check_mergeable`], [`Repo::merge`];
//! * discard and retention: [`Repo::discard`], [`Repo::restore_discarded`],
//!   [`Repo::prune_discarded`];
//! * pair-mode snapshots: [`Repo::snapshot`], [`Repo::restore_snapshot`];
//! * crash recovery: [`Repo::scan_leftovers`].
//!
//! Every git process runs non-interactively (`GIT_TERMINAL_PROMPT=0`, no editor or
//! pager), with `LC_ALL=C`, literal pathspecs, hooks disabled, commit signing disabled,
//! and without a console window on Windows. Output is parsed from `-z`/porcelain formats.

mod checkpoint;
mod diff;
mod discard;
mod edit;
mod error;
mod exclude;
mod leftover;
mod merge;
mod propagate;
mod repo;
mod runner;
mod snapshot;
mod types;
mod util;
mod worktree;

pub use diff::{Diff, DiffLine, DiffOptions, DiffSide, FileDiff, FileStatus, Hunk, LineKind};
pub use error::{Error, ErrorKind, Result};
pub use propagate::{BranchUpdate, PathCommit};
pub use repo::{Repo, MIN_GIT_VERSION};
pub use runner::GitOptions;
pub use types::*;
pub use util::{
    session_branch, session_id_of_branch, validate_session_id, CHECKPOINT_NS, DISCARDED_NS,
    DRIVER_EXCLUDE_PATTERN, SESSION_BRANCH_PREFIX, SESSION_REF_PREFIX, SNAPSHOT_NS,
};

#[cfg(test)]
mod send_sync {
    fn assert_send_sync<T: Send + Sync>() {}
    #[test]
    fn repo_is_send_sync() {
        assert_send_sync::<super::Repo>();
        assert_send_sync::<super::Error>();
    }
}
