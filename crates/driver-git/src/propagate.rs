//! Committing files the core wrote into the user's checkout (an accepted audit
//! proposal) and bringing session branches up to date with their target.
//!
//! [`Repo::commit_paths`] commits exactly the named paths on the checkout's current
//! branch. The commit is built in a temporary index seeded from `HEAD`, so whatever
//! else the user staged or changed stays out of it and stays staged; afterwards only the
//! committed paths are reset in the real index.
//!
//! [`Repo::update_session_branch`] merges a target branch into a clean session worktree:
//! the merge commit is built with plumbing first, so a conflict changes nothing.

use crate::error::{Error, Result};
use crate::merge::TreeMerge;
use crate::repo::{RefOp, Repo};
use crate::types::{Identity, Oid};
use crate::util::{self, lossy, split_nul};

/// A commit made by [`Repo::commit_paths`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathCommit {
    pub commit: Oid,
    /// The branch it was committed on (short name).
    pub branch: String,
    /// Files in the commit (repository-relative, `/`-separated), sorted.
    pub files: Vec<String>,
}

/// Outcome of [`Repo::update_session_branch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BranchUpdate {
    /// The session branch already contains the target.
    UpToDate,
    /// The session branch (and its worktree) moved to this commit.
    Updated(Oid),
    /// The target does not merge cleanly into the session branch; nothing was changed.
    Conflicts(Vec<String>),
}

impl Repo {
    /// Commits exactly `paths` (files or directories, repository-relative) as they are
    /// in the checkout onto its current branch, as `author` (also the committer). Paths
    /// that are ignored, and paths that exist neither on disk nor in `HEAD`, are skipped.
    /// Nothing else the user changed or staged ends up in the commit, and it stays as it
    /// was. Hooks never run.
    ///
    /// Returns `None` when the paths have no changes against `HEAD`. Errors:
    /// [`Error::DetachedHead`], [`Error::OperationInProgress`], [`Error::InvalidPath`],
    /// [`Error::ConcurrentUpdate`] if the branch moved meanwhile.
    pub fn commit_paths(
        &self,
        paths: &[String],
        message: &str,
        author: &Identity,
    ) -> Result<Option<PathCommit>> {
        let branch = self.current_branch()?.ok_or(Error::DetachedHead)?;
        let bref = util::branch_ref(&branch)?;
        let head = self
            .ref_tip(&bref)?
            .ok_or_else(|| Error::NotFound(bref.clone()))?;
        let admin = self.admin_dir_of(self.root())?;
        if let Some(op) = self.operation_in_progress(&admin) {
            return Err(Error::OperationInProgress {
                path: self.root().to_path_buf(),
                operation: op,
            });
        }
        let mut wanted: Vec<String> = Vec::new();
        for p in paths {
            let rel = util::validate_rel_path(p)?;
            if !wanted.contains(&rel) {
                wanted.push(rel);
            }
        }
        let ignored = self.ignored_among(&wanted)?;
        let mut keep: Vec<String> = Vec::new();
        for rel in wanted {
            if ignored.contains(&rel) {
                continue;
            }
            let on_disk = util::join_rel(self.root(), &rel).symlink_metadata().is_ok();
            if on_disk || self.rev_parse_opt(&format!("{head}:{rel}"))?.is_some() {
                keep.push(rel);
            }
        }
        if keep.is_empty() {
            return Ok(None);
        }
        let spec = nul_list(&keep);
        let tmp = self.temp_index(&admin, false)?;
        self.git()
            .env("GIT_INDEX_FILE", &tmp.path)
            .args(["read-tree"])
            .arg(&head)
            .run()?;
        self.git()
            .env("GIT_INDEX_FILE", &tmp.path)
            .args(["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"])
            .stdin(spec)
            .run()?;
        let tree = self
            .git()
            .env("GIT_INDEX_FILE", &tmp.path)
            .arg("write-tree")
            .stdout()?;
        drop(tmp);
        let tree = Oid::parse(&tree)
            .ok_or_else(|| Error::Parse(format!("write-tree returned {tree:?}")))?;
        let old_tree = self.tree_of(head.as_str())?;
        if tree == old_tree {
            return Ok(None);
        }
        let out = self
            .git()
            .args(["diff-tree", "-r", "-z", "--name-only", "--no-renames"])
            .arg(&old_tree)
            .arg(&tree)
            .run()?;
        let mut files: Vec<String> = split_nul(&out.stdout)
            .into_iter()
            .filter(|r| !r.is_empty())
            .map(lossy)
            .collect();
        files.sort();
        let commit = self.commit_tree(&tree, &[&head], message.as_bytes(), author, author, None)?;
        self.ref_transaction(
            &[RefOp::Update {
                refname: bref,
                new: commit.clone(),
                old: Some(head),
            }],
            "driver: commit applied files",
        )?;
        // The branch moved under the checkout: make the real index agree for the
        // committed files (everything else in it is untouched).
        self.git()
            .args(["reset", "-q", "--pathspec-from-file=-", "--pathspec-file-nul"])
            .stdin(nul_list(&files))
            .run_ok(&[0, 1])?;
        Ok(Some(PathCommit {
            commit,
            branch,
            files,
        }))
    }

    /// Those of `paths` git ignores (`.gitignore`, `info/exclude`, the global excludes
    /// file). Tracked paths are never reported.
    fn ignored_among(&self, paths: &[String]) -> Result<Vec<String>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        // Exit code 1: none of them is ignored. check-ignore refuses literal pathspecs
        // (the runner's default); it takes plain paths, not patterns, anyway.
        let out = self
            .git()
            .env("GIT_LITERAL_PATHSPECS", "0")
            .args(["check-ignore", "-z", "--stdin"])
            .stdin(nul_list(paths))
            .run_ok(&[0, 1])?;
        Ok(split_nul(&out.stdout)
            .into_iter()
            .filter(|r| !r.is_empty())
            .map(|r| lossy(r).trim_end_matches('/').to_string())
            .collect())
    }

    /// Merges `target` into the session branch `driver/<session_id>` and moves its
    /// worktree along (`git merge --ff-only` to a commit built with plumbing, as
    /// `committer`). A fast-forward when the session branch has no commits of its own.
    ///
    /// The worktree must be clean (capture first): [`Error::WorktreeDirty`] otherwise;
    /// [`Error::OperationInProgress`] if a merge or rebase runs there. Conflicts are
    /// reported as [`BranchUpdate::Conflicts`] without changing anything.
    pub fn update_session_branch(
        &self,
        session_id: &str,
        target: &str,
        message: &str,
        committer: &Identity,
    ) -> Result<BranchUpdate> {
        let wt = self.require_session_worktree(session_id)?;
        let admin = self.admin_dir_of(&wt.path)?;
        if let Some(op) = self.operation_in_progress(&admin) {
            return Err(Error::OperationInProgress {
                path: wt.path,
                operation: op,
            });
        }
        let status = self.status_at(&wt.path)?;
        if !status.is_empty() {
            return Err(Error::WorktreeDirty {
                path: wt.path,
                paths: status.into_iter().map(|e| e.path).collect(),
            });
        }
        let bref = util::session_ref(session_id);
        let tip = self
            .ref_tip(&bref)?
            .ok_or_else(|| Error::NotFound(bref.clone()))?;
        let tref = util::branch_ref(target)?;
        let ttip = self
            .ref_tip(&tref)?
            .ok_or_else(|| Error::NotFound(tref.clone()))?;
        if self.is_ancestor(&ttip, &tip)? {
            return Ok(BranchUpdate::UpToDate);
        }
        let new = if self.is_ancestor(&tip, &ttip)? {
            ttip
        } else {
            match self.merge_trees(&tip, &ttip, None)? {
                TreeMerge::Clean(tree) => {
                    self.commit_tree(&tree, &[&tip, &ttip], message.as_bytes(), committer, committer, None)?
                }
                TreeMerge::Conflicts(paths) => return Ok(BranchUpdate::Conflicts(paths)),
            }
        };
        let out = self
            .git_in(&wt.path)
            .args([
                "merge",
                "--ff-only",
                "--no-overwrite-ignore",
                "--no-autostash",
                "--no-verify",
                "--no-stat",
                "--no-edit",
                "-q",
            ])
            .arg(&new)
            .env("GIT_COMMITTER_NAME", &committer.name)
            .env("GIT_COMMITTER_EMAIL", &committer.email)
            .env("GIT_REFLOG_ACTION", "driver: update from target")
            .output()?;
        if !out.success() {
            return Err(crate::runner::git_error("merge --ff-only", &wt.path, &out));
        }
        let now = self.ref_tip(&bref)?;
        if now.as_ref() != Some(&new) {
            return Err(Error::ConcurrentUpdate {
                refname: bref,
                detail: format!("expected {new} after the update, found {now:?}"),
            });
        }
        Ok(BranchUpdate::Updated(new))
    }
}

fn nul_list(paths: &[String]) -> Vec<u8> {
    let mut v = Vec::new();
    for p in paths {
        v.extend_from_slice(p.as_bytes());
        v.push(0);
    }
    v
}
