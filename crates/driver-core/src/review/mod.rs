//! Git boundary and review flow.
//!
//! [`Git`] is a thin wrapper around [`driver_git::Repo`]: it converts driver-git's
//! types to protocol types ([`to_proto_diff`]) and its errors to RPC errors
//! ([`map_git_error`]), so typed refusals (dirty worktree, conflicts, dirty overlap, ...)
//! reach the client as distinct error codes with the affected paths
//! ([`driver_proto::GitRefusal`] in `error.data`).
//!
//! Conventions come from driver-git: the branch of session `S` is `driver/S`, discarded
//! work is kept under `refs/driver/discarded/S/<unix-seconds>`, checkout snapshots
//! under `refs/driver/snapshots/S/<n>`. All methods block; async callers use
//! [`blocking`].
//!
//! The review flow itself (turn end → changeset, comments, approve, discard, re-test)
//! is in [`flow`].

pub mod checkpoint;
pub mod flow;
pub mod guide;
pub mod propagate;

use std::path::{Path, PathBuf};
use std::time::Duration;

use driver_git as dg;
use driver_proto::{diff as pd, ErrorCode, GitRefusal, MergeStyle, Mergeability, WorkspaceKind};

use crate::error::{CoreError, CoreResult};
use crate::util;

pub use driver_git::{session_branch, LeftoverScan, SessionLeftover};

/// Message of the commit that captures an agent's uncommitted work.
pub const CAPTURE_MESSAGE: &str = "Uncommitted agent changes";

/// Run blocking git work off the async runtime.
pub async fn blocking<T, F>(f: F) -> CoreResult<T>
where
    F: FnOnce() -> CoreResult<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f).await?
}

/// A new session worktree.
#[derive(Clone, Debug)]
pub struct NewWorktree {
    pub path: PathBuf,
    pub branch: String,
    pub base_commit: String,
}

/// The changeset of a session branch against its target.
#[derive(Clone, Debug)]
pub struct BranchDiff {
    pub branch: String,
    /// Branch tip.
    pub head: String,
    /// Merge base with the target (the target tip when there is none).
    pub base: String,
    pub target_tip: String,
    pub commits: usize,
    pub diff: pd::Diff,
}

/// Result of a dry-run merge check.
#[derive(Clone, Debug)]
pub struct MergeCheck {
    pub mergeable: Mergeability,
    pub conflicts: Vec<String>,
    pub already_merged: bool,
    /// The target moved on since the branch was cut.
    pub behind: u32,
}

/// What a merge produced.
#[derive(Clone, Debug)]
pub struct Merged {
    pub new_tip: String,
    pub old_tip: String,
    /// The checkout that was updated (the target branch was checked out there).
    pub updated_checkout: Option<String>,
}

/// The user's edits [`Git::merge_stashing`] stashed around a merge.
#[derive(Clone, Debug)]
pub struct Stashed {
    /// The checkout they were in.
    pub worktree: String,
    pub paths: Vec<String>,
    /// The stash commit (kept unless `restore` is `Restored`).
    pub stash: String,
    pub restore: dg::StashRestore,
}

/// The repository of one project.
pub struct Git {
    repo: dg::Repo,
}

impl Git {
    /// Open the repository containing `path`.
    pub fn open(path: &Path) -> CoreResult<Git> {
        Ok(Git {
            repo: dg::Repo::open(path).map_err(map_git_error)?,
        })
    }

    /// Top level of the checkout containing `path`, if any.
    pub fn toplevel(path: &Path) -> Option<PathBuf> {
        dg::Repo::open(path).ok().map(|r| r.root().to_path_buf())
    }

    /// `git init` (used by `project.init_git`).
    pub fn init_repo(path: &Path) -> CoreResult<()> {
        let out = util::std_command("git")
            .arg("init")
            .arg("--quiet")
            .arg(path)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| CoreError::git(format!("could not run git: {e}")))?;
        if !out.status.success() {
            return Err(CoreError::git(format!(
                "git init failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }

    pub fn root(&self) -> PathBuf {
        self.repo.root().to_path_buf()
    }

    pub fn repo(&self) -> &dg::Repo {
        &self.repo
    }

    /// Branch checked out in the user's checkout (also when it has no commits yet).
    pub fn current_branch(&self) -> CoreResult<Option<String>> {
        self.repo.current_branch().map_err(map_git_error)
    }

    pub fn has_commits(&self) -> CoreResult<bool> {
        Ok(self.repo.head().map_err(map_git_error)?.is_some())
    }

    pub fn branch_tip(&self, branch: &str) -> CoreResult<Option<String>> {
        Ok(self
            .repo
            .branch_tip(branch)
            .map_err(map_git_error)?
            .map(|o| o.as_str().to_string()))
    }

    /// Create `driver/<sid>` at `base` checked out in `dir` (outside the repository).
    pub fn create_worktree(&self, sid: &str, base: &str, dir: &Path) -> CoreResult<NewWorktree> {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let info = self
            .repo
            .create_worktree(sid, base, dir)
            .map_err(map_git_error)?;
        let base_commit = match info.head {
            Some(h) => h.as_str().to_string(),
            None => self
                .repo
                .resolve_commit(base)
                .map_err(map_git_error)?
                .as_str()
                .to_string(),
        };
        Ok(NewWorktree {
            path: info.path,
            branch: session_branch(sid),
            base_commit,
        })
    }

    /// Whether the session still has a worktree.
    pub fn has_session_worktree(&self, sid: &str) -> CoreResult<bool> {
        Ok(self
            .repo
            .session_worktree(sid)
            .map_err(map_git_error)?
            .is_some())
    }

    /// Commit the agent's uncommitted work onto its branch. `true` if something was
    /// committed.
    pub fn capture(&self, sid: &str) -> CoreResult<bool> {
        self.capture_with(sid, CAPTURE_MESSAGE)
    }

    /// [`Git::capture`] with a commit message (`<card title> (agent work, session …)`).
    pub fn capture_with(&self, sid: &str, message: &str) -> CoreResult<bool> {
        Ok(self
            .repo
            .capture_worktree(sid, message, &dg::Identity::driver())
            .map_err(map_git_error)?
            .is_some())
    }

    /// Commit the session worktree's uncommitted changes as the user (edits made
    /// during a take-over). `true` if something was committed.
    pub fn capture_as_user(&self, sid: &str, message: &str) -> CoreResult<bool> {
        let me = self.repo.user_identity();
        Ok(self
            .repo
            .capture_worktree(sid, message, &me)
            .map_err(map_git_error)?
            .is_some())
    }

    /// Capture, then the session's changeset against `target`.
    pub fn session_changeset(&self, sid: &str, target: &str) -> CoreResult<BranchDiff> {
        let cs = self
            .repo
            .session_changeset(sid, target, &dg::DiffOptions::default())
            .map_err(map_git_error)?;
        Ok(branch_diff(cs))
    }

    /// The changeset of a branch (without capturing).
    pub fn branch_changeset(&self, branch: &str, target: &str) -> CoreResult<BranchDiff> {
        let cs = self
            .repo
            .changeset(branch, target, &dg::DiffOptions::default())
            .map_err(map_git_error)?;
        Ok(branch_diff(cs))
    }

    /// Diff between two commits (used for merged/discarded changesets whose branch is
    /// gone; the objects stay until git gc).
    pub fn diff_commits(&self, from: &str, to: &str) -> CoreResult<pd::Diff> {
        let a =
            dg::Oid::parse(from).ok_or_else(|| CoreError::not_found(format!("commit {from}")))?;
        let b = dg::Oid::parse(to).ok_or_else(|| CoreError::not_found(format!("commit {to}")))?;
        let d = self
            .repo
            .diff_trees(&a, &b, &dg::DiffOptions::default())
            .map_err(map_git_error)?;
        Ok(to_proto_diff(&d))
    }

    /// Commit a reviewer's inline edit (whole-file replacement) to the session branch
    /// as the user. Captures the agent's uncommitted work first.
    pub fn commit_user_edit(
        &self,
        sid: &str,
        path: &str,
        content: &str,
        message: &str,
    ) -> CoreResult<Option<String>> {
        self.capture(sid)?;
        let identity = self.repo.user_identity();
        let edit = dg::FileEdit::ReplaceFile {
            path: path.to_string(),
            content: content.to_string(),
        };
        let oid = self
            .repo
            .commit_user_edits(sid, &[edit], message, Some(&identity))
            .map_err(map_git_error)?;
        Ok(oid.map(|o| o.as_str().to_string()))
    }

    /// Commit a reviewer's line-level edit to the session branch as the user: replace
    /// `old_count` lines from 1-based `start` (0 inserts) after checking they equal
    /// `expected`. Captures the agent's uncommitted work first.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_user_line_edit(
        &self,
        sid: &str,
        path: &str,
        start: u32,
        old_count: u32,
        expected: Vec<String>,
        new_lines: Vec<String>,
        message: &str,
    ) -> CoreResult<Option<String>> {
        self.capture(sid)?;
        let identity = self.repo.user_identity();
        let edit = dg::FileEdit::ReplaceLines {
            path: path.to_string(),
            start_line: start,
            old_line_count: old_count,
            new_lines,
            expected_old_lines: Some(expected),
        };
        let oid = self
            .repo
            .commit_user_edits(sid, &[edit], message, Some(&identity))
            .map_err(map_git_error)?;
        Ok(oid.map(|o| o.as_str().to_string()))
    }

    /// Dry-run merge of `branch` into `target`; never touches a checkout.
    pub fn check_mergeable(&self, branch: &str, target: &str) -> CoreResult<MergeCheck> {
        let c = self
            .repo
            .check_mergeable(branch, target)
            .map_err(map_git_error)?;
        let (mergeable, conflicts, already) = match c.outcome {
            dg::MergeCheckOutcome::Clean { .. } => (Mergeability::Clean, vec![], false),
            dg::MergeCheckOutcome::Conflicts { paths } => (Mergeability::Conflicts, paths, false),
            dg::MergeCheckOutcome::AlreadyMerged => (Mergeability::Clean, vec![], true),
            dg::MergeCheckOutcome::UnrelatedHistories => (Mergeability::Conflicts, vec![], false),
        };
        Ok(MergeCheck {
            mergeable,
            conflicts,
            already_merged: already,
            behind: c.behind,
        })
    }

    /// Merge `branch` into `target`. Refusals come back as typed RPC errors.
    pub fn merge(
        &self,
        branch: &str,
        target: &str,
        style: MergeStyle,
        message: &str,
    ) -> CoreResult<Merged> {
        Ok(self.merge_stashing(branch, target, style, message, false)?.0)
    }

    /// [`Git::merge`]; with `stash`, uncommitted edits in the target's checkout that
    /// block the merge (`dirty_overlap`) are stashed first and restored after it. A
    /// failed merge restores them before the error comes back.
    pub fn merge_stashing(
        &self,
        branch: &str,
        target: &str,
        style: MergeStyle,
        message: &str,
        stash: bool,
    ) -> CoreResult<(Merged, Option<Stashed>)> {
        let style = match style {
            MergeStyle::Squash => dg::MergeStyle::Squash,
            MergeStyle::Merge => dg::MergeStyle::MergeCommit,
        };
        let mut opts = dg::MergeOptions::with_style(style, message);
        let me = self.repo.user_identity();
        opts.author = Some(me.clone());
        opts.committer = Some(me);
        let merged = |out: dg::MergeOutcome| Merged {
            new_tip: out.new_tip.as_str().to_string(),
            old_tip: out.old_tip.as_str().to_string(),
            updated_checkout: out.updated_checkout.map(|p| util::slash(&p)),
        };
        match self.repo.merge(branch, target, &opts) {
            Ok(out) => Ok((merged(out), None)),
            Err(dg::Error::DirtyOverlap { worktree, paths }) if stash => {
                let note = format!("Agentic Driver: your edits before merging {branch}");
                let Some(oid) = self
                    .repo
                    .stash_paths(&worktree, &paths, &note)
                    .map_err(map_git_error)?
                else {
                    return Err(map_git_error(dg::Error::DirtyOverlap { worktree, paths }));
                };
                tracing::info!(stash = %oid.as_str(), ?paths, "stashed the user's edits to merge {branch}");
                match self.repo.merge(branch, target, &opts) {
                    Ok(out) => {
                        let restore = self
                            .repo
                            .stash_restore(&worktree, &oid)
                            .unwrap_or_else(|e| dg::StashRestore::Failed { message: e.to_string() });
                        Ok((
                            merged(out),
                            Some(Stashed {
                                worktree: util::slash(&worktree),
                                paths,
                                stash: oid.as_str().to_string(),
                                restore,
                            }),
                        ))
                    }
                    Err(e) => {
                        if let Ok(r) = self.repo.stash_restore(&worktree, &oid) {
                            if r != dg::StashRestore::Restored {
                                tracing::warn!(stash = %oid.as_str(), "could not restore the user's edits after a failed merge: {r:?}");
                            }
                        }
                        Err(map_git_error(e))
                    }
                }
            }
            Err(e) => Err(map_git_error(e)),
        }
    }

    /// Keep the session's work under a discard ref and remove worktree and branch.
    /// Returns the ref name. The session's process must be gone (Windows file locks).
    pub fn discard(&self, sid: &str) -> CoreResult<String> {
        Ok(self.repo.discard(sid).map_err(map_git_error)?.refname)
    }

    /// Remove a session's worktree and branch. Without `force`, unmerged work is
    /// refused with `UnmergedWork`.
    pub fn remove_session(&self, sid: &str, target: &str, force: bool) -> CoreResult<()> {
        self.repo
            .remove_session(sid, target, force)
            .map_err(map_git_error)?;
        Ok(())
    }

    /// Snapshot the user's checkout (Pair mode, before an approved edit).
    pub fn snapshot(&self, sid: &str) -> CoreResult<String> {
        let s = self.repo.snapshot(sid).map_err(map_git_error)?;
        Ok(s.id.refname())
    }

    pub fn delete_snapshots(&self, sid: &str) -> CoreResult<usize> {
        self.repo.delete_snapshots(sid).map_err(map_git_error)
    }

    /// Tree of the workspace as it is on disk now (written to the object store, so it
    /// can be diffed later). Used as the take-over marker.
    pub fn workspace_tree(&self, kind: WorkspaceKind, sid: &str) -> CoreResult<String> {
        let side = match kind {
            WorkspaceKind::Worktree => dg::DiffSide::SessionWorktree(sid.to_string()),
            WorkspaceKind::Checkout => dg::DiffSide::WorkingTree,
        };
        let d = self
            .repo
            .diff(&side, &side, &dg::DiffOptions::default())
            .map_err(map_git_error)?;
        d.from_tree
            .map(|t| t.as_str().to_string())
            .ok_or_else(|| CoreError::git("no tree for the workspace"))
    }

    /// What changed in the workspace since `tree` (the hand-back description).
    pub fn changes_since(
        &self,
        tree: &str,
        kind: WorkspaceKind,
        sid: &str,
    ) -> CoreResult<pd::Diff> {
        let to = match kind {
            WorkspaceKind::Worktree => dg::DiffSide::SessionWorktree(sid.to_string()),
            WorkspaceKind::Checkout => dg::DiffSide::WorkingTree,
        };
        let d = self
            .repo
            .diff(
                &dg::DiffSide::Rev(tree.to_string()),
                &to,
                &dg::DiffOptions::default(),
            )
            .map_err(map_git_error)?;
        Ok(to_proto_diff(&d))
    }

    /// The workspace on disk (uncommitted work included) against `from` (a commit;
    /// `None` = `HEAD` of the checkout, or the empty tree without commits). Never
    /// commits anything (unlike [`Git::session_changeset`]).
    pub fn diff_workspace(
        &self,
        from: Option<&str>,
        kind: WorkspaceKind,
        sid: &str,
    ) -> CoreResult<pd::Diff> {
        let to = match kind {
            WorkspaceKind::Worktree => dg::DiffSide::SessionWorktree(sid.to_string()),
            WorkspaceKind::Checkout => dg::DiffSide::WorkingTree,
        };
        let from = match from {
            Some(r) => dg::DiffSide::Rev(r.to_string()),
            None if self.has_commits()? => dg::DiffSide::Rev("HEAD".to_string()),
            None => dg::DiffSide::EmptyTree,
        };
        let d = self
            .repo
            .diff(&from, &to, &dg::DiffOptions::default())
            .map_err(map_git_error)?;
        Ok(to_proto_diff(&d))
    }

    /// Delete discard refs and snapshots older than `max_age`. Returns how many.
    pub fn prune(&self, max_age: Duration) -> CoreResult<usize> {
        let a = self
            .repo
            .prune_discarded(max_age)
            .map_err(map_git_error)?
            .len();
        let b = self
            .repo
            .prune_snapshots(max_age)
            .map_err(map_git_error)?
            .len();
        // Checkpoints live as long as their session's worktree or branch; only those
        // left behind by a crash are pruned here.
        let c = self
            .repo
            .prune_orphan_checkpoints()
            .map_err(map_git_error)?
            .len();
        Ok(a + b + c)
    }

    /// Checkpoint the session worktree as it is on disk after `turn` (never touches its
    /// index or branch). `resume_at` is where the conversation can be resumed.
    pub fn checkpoint(&self, sid: &str, turn: u32, resume_at: Option<&str>) -> CoreResult<dg::Checkpoint> {
        self.repo.checkpoint(sid, turn, resume_at).map_err(map_git_error)
    }

    /// The checkpoint of `turn`, if one was taken.
    pub fn get_checkpoint(&self, sid: &str, turn: u32) -> CoreResult<Option<dg::Checkpoint>> {
        match self.repo.get_checkpoint(sid, turn) {
            Ok(c) => Ok(Some(c)),
            Err(dg::Error::NotFound(_)) => Ok(None),
            Err(e) => Err(map_git_error(e)),
        }
    }

    /// Make the session worktree's files match `rev`; index and branch stay. Returns
    /// how many files were written and removed.
    pub fn restore_worktree_to(&self, sid: &str, rev: &str) -> CoreResult<(usize, usize)> {
        let (w, r) = self
            .repo
            .restore_worktree_to(sid, rev)
            .map_err(map_git_error)?;
        Ok((w.len(), r.len()))
    }

    pub fn scan_leftovers(&self, target: &str, worktrees_root: &Path) -> CoreResult<LeftoverScan> {
        self.repo
            .scan_leftovers(target, Some(worktrees_root))
            .map_err(map_git_error)
    }

    pub fn remove_orphan_dir(&self, dir: &Path, force: bool) -> CoreResult<()> {
        self.repo
            .remove_orphan_dir(dir, force)
            .map_err(map_git_error)
    }

    /// Commit rule: add or remove `.driver/` in `<common-dir>/info/exclude` (never
    /// `.gitignore`). Returns whether the file changed.
    ///
    /// driver-git can only add a pattern; removal edits the file here.
    pub fn set_driver_excluded(&self, excluded: bool) -> CoreResult<bool> {
        if excluded {
            return self.repo.ensure_driver_excluded().map_err(map_git_error);
        }
        let file = self.repo.common_dir().join("info").join("exclude");
        let Ok(text) = std::fs::read_to_string(&file) else {
            return Ok(false);
        };
        let is_ours = |l: &str| {
            let t = l.trim();
            t == dg::DRIVER_EXCLUDE_PATTERN || t == "/.driver/" || t == "/.driver" || t == ".driver"
        };
        if !text.lines().any(is_ours) {
            return Ok(false);
        }
        let mut out: String = text
            .lines()
            .filter(|l| !is_ours(l))
            .map(|l| format!("{l}\n"))
            .collect();
        if out.trim().is_empty() {
            out.clear();
        }
        std::fs::write(&file, out)?;
        Ok(true)
    }

    /// Whether `.driver/` is excluded through `info/exclude`.
    pub fn is_driver_excluded(&self) -> bool {
        let file = self.repo.common_dir().join("info").join("exclude");
        std::fs::read_to_string(file)
            .map(|t| {
                t.lines()
                    .any(|l| matches!(l.trim(), ".driver/" | "/.driver/" | ".driver" | "/.driver"))
            })
            .unwrap_or(false)
    }

    // ----- accepted proposals (propagate) -----------------------------------

    /// Paths with uncommitted changes in the user's checkout (staged, unstaged,
    /// untracked; ignored files excluded).
    pub fn dirty_entries(&self) -> CoreResult<Vec<dg::StatusEntry>> {
        self.repo.status().map_err(map_git_error)
    }

    /// Commit exactly `paths` of the checkout on its current branch, as the user.
    pub fn commit_paths(&self, paths: &[String], message: &str) -> CoreResult<Option<dg::PathCommit>> {
        let me = self.repo.user_identity();
        self.repo
            .commit_paths(paths, message, &me)
            .map_err(map_git_error)
    }

    /// Merge `target` into a clean session branch (fast-forward when it has no commits
    /// of its own); conflicts change nothing.
    pub fn update_session_branch(&self, sid: &str, target: &str, message: &str) -> CoreResult<dg::BranchUpdate> {
        self.repo
            .update_session_branch(sid, target, message, &dg::Identity::driver())
            .map_err(map_git_error)
    }
}

fn branch_diff(cs: dg::Changeset) -> BranchDiff {
    let base = cs
        .merge_base
        .as_ref()
        .unwrap_or(&cs.target_tip)
        .as_str()
        .to_string();
    BranchDiff {
        branch: cs.branch,
        head: cs.tip.as_str().to_string(),
        base,
        target_tip: cs.target_tip.as_str().to_string(),
        commits: cs.commits.len(),
        diff: to_proto_diff(&cs.diff),
    }
}

/// driver-git diff → protocol diff.
pub fn to_proto_diff(d: &dg::Diff) -> pd::Diff {
    let mut files = Vec::with_capacity(d.files.len());
    let mut stats = pd::DiffStats::default();
    for f in &d.files {
        let status = match f.status {
            dg::FileStatus::Added => pd::FileStatus::Added,
            dg::FileStatus::Deleted => pd::FileStatus::Deleted,
            dg::FileStatus::Renamed => pd::FileStatus::Renamed,
            dg::FileStatus::Copied => pd::FileStatus::Copied,
            dg::FileStatus::TypeChanged => pd::FileStatus::TypeChanged,
            dg::FileStatus::Modified | dg::FileStatus::Unknown => pd::FileStatus::Modified,
        };
        let (old_path, new_path) = match status {
            pd::FileStatus::Added => (None, Some(f.path.clone())),
            pd::FileStatus::Deleted => (
                Some(f.old_path.clone().unwrap_or_else(|| f.path.clone())),
                None,
            ),
            pd::FileStatus::Renamed | pd::FileStatus::Copied => (
                Some(f.old_path.clone().unwrap_or_else(|| f.path.clone())),
                Some(f.path.clone()),
            ),
            _ => (Some(f.path.clone()), Some(f.path.clone())),
        };
        let hunks = f
            .hunks
            .iter()
            .map(|h| pd::Hunk {
                old_start: h.old_start,
                old_lines: h.old_lines,
                new_start: h.new_start,
                new_lines: h.new_lines,
                header: h.section.clone(),
                lines: h
                    .lines
                    .iter()
                    .map(|l| pd::DiffLine {
                        kind: match l.kind {
                            dg::LineKind::Context => pd::LineKind::Context,
                            dg::LineKind::Add => pd::LineKind::Added,
                            dg::LineKind::Remove => pd::LineKind::Removed,
                        },
                        old_line: l.old_line,
                        new_line: l.new_line,
                        text: l.content.clone(),
                        no_newline: l.no_newline_at_eof,
                    })
                    .collect(),
            })
            .collect();
        stats.files += 1;
        stats.additions += f.additions;
        stats.deletions += f.deletions;
        files.push(pd::FileDiff {
            old_path,
            new_path,
            status,
            binary: f.binary,
            additions: f.additions,
            deletions: f.deletions,
            hunks,
        });
    }
    pd::Diff { files, stats }
}

fn refusal(
    code: ErrorCode,
    e: &dg::Error,
    paths: Vec<String>,
    worktree: Option<&Path>,
    detail: Option<String>,
) -> CoreError {
    let data = GitRefusal {
        kind: serde_json::to_value(e.kind())
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default(),
        message: e.to_string(),
        paths,
        worktree: worktree.map(util::slash),
        detail,
    };
    CoreError::with_data(
        code,
        e.to_string(),
        serde_json::to_value(data).unwrap_or_default(),
    )
}

/// driver-git error → RPC error. Typed refusals get their own codes and carry
/// [`GitRefusal`] data with the affected paths.
pub fn map_git_error(e: dg::Error) -> CoreError {
    use dg::Error as E;
    match &e {
        E::NotARepository { path, .. } => CoreError::with_data(
            ErrorCode::NotAGitRepo,
            e.to_string(),
            serde_json::to_value(driver_proto::NotAGitRepoData {
                path: util::slash(path),
                can_init: true,
            })
            .unwrap_or_default(),
        ),
        E::DetachedHead | E::BranchExists(_) | E::UnexpectedHead { .. } => {
            CoreError::invalid_state(e.to_string())
        }
        E::StaleEdit { path, reason } => refusal(
            ErrorCode::StaleEdit,
            &e,
            vec![path.clone()],
            None,
            Some(reason.clone()),
        ),
        E::InvalidSessionId(_)
        | E::InvalidPath(_)
        | E::InvalidRevision(_)
        | E::InvalidWorktreePath { .. } => CoreError::invalid_params(e.to_string()),
        E::NotFound(_) => CoreError::new(ErrorCode::NotFound, e.to_string()),
        E::WorktreeDirty { path, paths } => refusal(
            ErrorCode::WorktreeDirty,
            &e,
            paths.clone(),
            Some(path),
            None,
        ),
        E::OperationInProgress { path, operation } => refusal(
            ErrorCode::OperationInProgress,
            &e,
            vec![],
            Some(path),
            Some(operation.clone()),
        ),
        E::UnmergedWork { details, .. } => refusal(
            ErrorCode::UnmergedWork,
            &e,
            vec![],
            None,
            Some(details.join("; ")),
        ),
        E::Conflicts { paths, .. } => {
            refusal(ErrorCode::MergeConflicts, &e, paths.clone(), None, None)
        }
        E::NothingToMerge { .. } => refusal(ErrorCode::NothingToMerge, &e, vec![], None, None),
        E::NotFastForward { .. } | E::MergeCommitsInHistory { .. } => {
            refusal(ErrorCode::NotMergeable, &e, vec![], None, None)
        }
        E::DirtyOverlap { worktree, paths } => refusal(
            ErrorCode::DirtyOverlap,
            &e,
            paths.clone(),
            Some(worktree),
            None,
        ),
        E::CheckoutBlocked { worktree, stderr } => refusal(
            ErrorCode::CheckoutBlocked,
            &e,
            vec![],
            Some(worktree),
            Some(stderr.clone()),
        ),
        E::ConcurrentUpdate { detail, .. } => refusal(
            ErrorCode::ConcurrentUpdate,
            &e,
            vec![],
            None,
            Some(detail.clone()),
        ),
        _ => CoreError::git(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_carry_paths() {
        let e = map_git_error(dg::Error::Conflicts {
            branch: "driver/s1".into(),
            target: "main".into(),
            paths: vec!["a.txt".into(), "b/c.rs".into()],
        });
        assert_eq!(e.code(), Some(ErrorCode::MergeConflicts));
        let data: GitRefusal = serde_json::from_value(e.to_rpc().data.unwrap()).unwrap();
        assert_eq!(data.kind, "conflicts");
        assert_eq!(data.paths, vec!["a.txt", "b/c.rs"]);

        let e = map_git_error(dg::Error::DirtyOverlap {
            worktree: PathBuf::from("C:/x"),
            paths: vec!["f".into()],
        });
        assert_eq!(e.code(), Some(ErrorCode::DirtyOverlap));
        let data: GitRefusal = serde_json::from_value(e.to_rpc().data.unwrap()).unwrap();
        assert_eq!(data.worktree.as_deref(), Some("C:/x"));
        assert_eq!(
            map_git_error(dg::Error::NotFound("x".into())).code(),
            Some(ErrorCode::NotFound)
        );
    }
}
