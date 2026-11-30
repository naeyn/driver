//! Implementer worktrees: one `driver/<session-id>` branch per session, checked out in
//! a directory outside the repository.

use std::path::Path;

use crate::error::{Error, Result};
use crate::repo::{RefOp, Repo};
use crate::types::{BranchInfo, Identity, Oid, RemovedSession, WorktreeInfo};
use crate::util::{self, lossy, native_path};

impl Repo {
    /// Creates branch `driver/<session_id>` at `base` (any commit-ish) and checks it out in
    /// the new worktree `dir`. `dir` must be absolute, outside the repository, and either
    /// missing or an empty directory. Fails with [`Error::BranchExists`] if the branch exists.
    pub fn create_worktree(
        &self,
        session_id: &str,
        base: &str,
        dir: &Path,
    ) -> Result<WorktreeInfo> {
        util::validate_session_id(session_id)?;
        self.check_new_worktree_dir(dir)?;
        let bref = util::session_ref(session_id);
        if self.ref_tip(&bref)?.is_some() {
            return Err(Error::BranchExists(util::session_branch(session_id)));
        }
        let base_oid = self.resolve_commit(base)?;
        self.git()
            .args(["worktree", "add", "--no-track", "-b"])
            .arg(util::session_branch(session_id))
            .arg(dir)
            .arg(&base_oid)
            .run()?;
        self.session_worktree(session_id)?.ok_or_else(|| {
            Error::NotFound(format!(
                "worktree for session {session_id} after creating it"
            ))
        })
    }

    /// Checks out the existing branch `driver/<session_id>` in a new worktree `dir`
    /// (e.g. after [`Repo::restore_discarded`]). A stale registration of the branch in a
    /// worktree whose directory no longer exists is cleared first.
    pub fn attach_worktree(&self, session_id: &str, dir: &Path) -> Result<WorktreeInfo> {
        util::validate_session_id(session_id)?;
        self.check_new_worktree_dir(dir)?;
        let bref = util::session_ref(session_id);
        if self.ref_tip(&bref)?.is_none() {
            return Err(Error::NotFound(util::session_branch(session_id)));
        }
        if let Some(existing) = self.session_worktree(session_id)? {
            if existing.prunable || !existing.path.exists() {
                self.git()
                    .args(["worktree", "remove", "--force", "--force"])
                    .arg(&existing.path)
                    .run()?;
            } else {
                return Err(Error::InvalidWorktreePath {
                    path: existing.path,
                    reason: format!(
                        "{} is already checked out there",
                        util::session_branch(session_id)
                    ),
                });
            }
        }
        self.git()
            .args(["worktree", "add"])
            .arg(dir)
            .arg(util::session_branch(session_id))
            .run()?;
        self.session_worktree(session_id)?.ok_or_else(|| {
            Error::NotFound(format!(
                "worktree for session {session_id} after attaching it"
            ))
        })
    }

    fn check_new_worktree_dir(&self, dir: &Path) -> Result<()> {
        let bad = |reason: &str| Error::InvalidWorktreePath {
            path: dir.to_path_buf(),
            reason: reason.to_string(),
        };
        if !dir.is_absolute() {
            return Err(bad("path must be absolute"));
        }
        if util::path_within(dir, &self.root) || util::path_within(dir, &self.common_dir) {
            return Err(bad("path is inside the repository"));
        }
        if util::path_within(&self.root, dir) {
            return Err(bad("path contains the repository"));
        }
        if dir.exists() {
            if !dir.is_dir() {
                return Err(bad("path exists and is not a directory"));
            }
            let mut entries = std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))?;
            if entries.next().is_some() {
                return Err(bad("directory is not empty"));
            }
        }
        Ok(())
    }

    /// All worktrees of the repository, the main one first.
    pub fn list_worktrees(&self) -> Result<Vec<WorktreeInfo>> {
        let out = self
            .git()
            .args(["worktree", "list", "--porcelain", "-z"])
            .run()?;
        let mut list = Vec::new();
        let mut cur: Option<WorktreeInfo> = None;
        for field in out.stdout.split(|b| *b == 0) {
            let field = lossy(field);
            if field.is_empty() {
                if let Some(w) = cur.take() {
                    list.push(w);
                }
                continue;
            }
            let (key, value) = field.split_once(' ').unwrap_or((field.as_str(), ""));
            if key == "worktree" {
                if let Some(w) = cur.take() {
                    list.push(w);
                }
                cur = Some(WorktreeInfo {
                    path: native_path(value),
                    head: None,
                    branch: None,
                    session_id: None,
                    is_main: list.is_empty(),
                    locked: false,
                    prunable: false,
                });
                continue;
            }
            let Some(w) = cur.as_mut() else { continue };
            match key {
                "HEAD" => w.head = Oid::parse(value).filter(|o| !o.is_zero()),
                "branch" => {
                    w.session_id = util::session_id_of_branch(value);
                    w.branch = Some(util::short_branch(value));
                }
                "locked" => w.locked = true,
                "prunable" => w.prunable = true,
                _ => {}
            }
        }
        if let Some(w) = cur.take() {
            list.push(w);
        }
        // A worktree in the middle of a rebase or bisect has a detached HEAD, but git still
        // treats the branch as checked out there; so do we.
        for w in list.iter_mut() {
            if w.branch.is_some() || w.prunable || !w.path.is_dir() {
                continue;
            }
            let Ok(admin) = self.admin_dir_of(&w.path) else {
                continue;
            };
            if let Some((refname, _)) = self.branch_under_operation(&admin) {
                w.session_id = util::session_id_of_branch(&refname);
                w.branch = Some(util::short_branch(&refname));
            }
        }
        Ok(list)
    }

    /// The worktree that has `driver/<session_id>` checked out, if any.
    pub fn session_worktree(&self, session_id: &str) -> Result<Option<WorktreeInfo>> {
        util::validate_session_id(session_id)?;
        Ok(self
            .list_worktrees()?
            .into_iter()
            .find(|w| w.session_id.as_deref() == Some(session_id)))
    }

    pub(crate) fn require_session_worktree(&self, session_id: &str) -> Result<WorktreeInfo> {
        let wt = self
            .session_worktree(session_id)?
            .ok_or_else(|| Error::NotFound(format!("worktree for session {session_id}")))?;
        if wt.prunable || !wt.path.is_dir() {
            return Err(Error::NotFound(format!(
                "worktree directory {} for session {session_id}",
                wt.path.display()
            )));
        }
        Ok(wt)
    }

    /// All `driver/*` session branches.
    pub fn list_session_branches(&self) -> Result<Vec<BranchInfo>> {
        Ok(self
            .list_refs(util::SESSION_REF_PREFIX.trim_end_matches('/'))?
            .into_iter()
            .map(|(refname, tip)| BranchInfo {
                name: util::short_branch(&refname),
                session_id: util::session_id_of_branch(&refname),
                refname,
                tip,
            })
            .collect())
    }

    /// Commits everything uncommitted in the session worktree (tracked changes and
    /// untracked files; ignored files excluded) onto `driver/<session_id>`, so the whole
    /// changeset is on the branch. Returns the new commit, or `None` if there was nothing
    /// to commit. Hooks never run; `author` is also the committer.
    pub fn capture_worktree(
        &self,
        session_id: &str,
        message: &str,
        author: &Identity,
    ) -> Result<Option<Oid>> {
        let wt = self.require_session_worktree(session_id)?;
        let admin = self.admin_dir_of(&wt.path)?;
        if let Some(op) = self.operation_in_progress(&admin) {
            return Err(Error::OperationInProgress {
                path: wt.path,
                operation: op,
            });
        }
        let bref = util::session_ref(session_id);
        let head = self
            .ref_tip(&bref)?
            .ok_or_else(|| Error::NotFound(bref.clone()))?;
        self.git_in(&wt.path).args(["add", "-A"]).run()?;
        let tree = self.git_in(&wt.path).arg("write-tree").stdout()?;
        let tree = Oid::parse(&tree)
            .ok_or_else(|| Error::Parse(format!("write-tree returned {tree:?}")))?;
        if tree == self.tree_of(head.as_str())? {
            return Ok(None);
        }
        let commit = self.commit_tree(&tree, &[&head], message.as_bytes(), author, author, None)?;
        self.ref_transaction(
            &[RefOp::Update {
                refname: bref,
                new: commit.clone(),
                old: Some(head),
            }],
            "driver: capture worktree",
        )?;
        Ok(Some(commit))
    }

    /// Removes a session's worktree and branch.
    ///
    /// Without `force` this refuses with [`Error::UnmergedWork`] when the worktree has
    /// uncommitted changes, an operation in progress or is locked, or when the branch holds
    /// commits whose changes are neither in `target` nor preserved by a discard ref.
    /// With `force` everything is deleted.
    pub fn remove_session(
        &self,
        session_id: &str,
        target: &str,
        force: bool,
    ) -> Result<RemovedSession> {
        util::validate_session_id(session_id)?;
        let bref = util::session_ref(session_id);
        let tip = self.ref_tip(&bref)?;
        let wt = self.session_worktree(session_id)?;
        if tip.is_none() && wt.is_none() {
            return Err(Error::NotFound(format!("session {session_id}")));
        }
        if !force {
            let mut details = Vec::new();
            if let Some(w) = &wt {
                if w.locked {
                    details.push(format!("worktree {} is locked", w.path.display()));
                }
                if !w.prunable && w.path.is_dir() {
                    let admin = self.admin_dir_of(&w.path)?;
                    if let Some(op) = self.operation_in_progress(&admin) {
                        details.push(format!("a {op} is in progress in the worktree"));
                    }
                    let st = self.status_at(&w.path)?;
                    if !st.is_empty() {
                        let mut paths: Vec<String> =
                            st.iter().take(20).map(|e| e.path.clone()).collect();
                        if st.len() > 20 {
                            paths.push(format!("... ({} more)", st.len() - 20));
                        }
                        details.push(format!("uncommitted changes: {}", paths.join(", ")));
                    }
                }
            }
            if let Some(t) = &tip {
                if !self.is_preserved(t, target)? {
                    details.push(format!(
                        "{} has commits not merged into {target}",
                        util::session_branch(session_id)
                    ));
                }
            }
            if !details.is_empty() {
                return Err(Error::UnmergedWork {
                    what: format!("session {session_id}"),
                    target: target.to_string(),
                    details,
                });
            }
        }
        let mut removed = RemovedSession::default();
        if let Some(w) = wt {
            let mut cmd = self.git().args(["worktree", "remove", "--force"]);
            if w.locked {
                cmd = cmd.arg("--force");
            }
            cmd.arg(&w.path).run()?;
            removed.worktree = Some(w.path);
        }
        if let Some(t) = tip {
            self.ref_transaction(
                &[RefOp::Delete {
                    refname: bref,
                    old: Some(t.clone()),
                }],
                "driver: remove session branch",
            )?;
            let _ = self
                .git()
                .args(["config", "--remove-section"])
                .arg(format!("branch.{}", util::session_branch(session_id)))
                .output();
            removed.branch = Some(util::session_branch(session_id));
            removed.branch_tip = Some(t);
        }
        // The per-turn checkpoints go with the worktree.
        self.delete_checkpoints(session_id)?;
        Ok(removed)
    }

    /// True when deleting a branch at `tip` loses nothing: its changes are in `target`
    /// or a discard ref keeps the tip.
    pub(crate) fn is_preserved(&self, tip: &Oid, target: &str) -> Result<bool> {
        if self.is_integrated_oid(tip, target)? {
            return Ok(true);
        }
        self.kept_by_discard(tip)
    }

    /// True when some discard ref contains `tip` (one `for-each-ref --contains` call).
    pub(crate) fn kept_by_discard(&self, tip: &Oid) -> Result<bool> {
        let out = self
            .git()
            .args([
                "for-each-ref",
                "--count=1",
                "--format=%(refname)",
                "--contains",
            ])
            .arg(tip)
            .arg(util::DISCARDED_NS.trim_end_matches('/'))
            .run()?;
        Ok(!out.stdout.iter().all(u8::is_ascii_whitespace))
    }

    /// Removes a registered (non-main) worktree by its path, e.g. one that
    /// [`Repo::scan_leftovers`] found off its session branch. Never deletes a branch.
    ///
    /// Without `force` this refuses with [`Error::UnmergedWork`] when the worktree is
    /// locked, has uncommitted changes or an operation in progress, or has a detached HEAD
    /// with commits that no ref contains.
    pub fn remove_worktree(&self, dir: &Path, force: bool) -> Result<()> {
        let w = self
            .list_worktrees()?
            .into_iter()
            .find(|w| util::same_path(&w.path, dir))
            .ok_or_else(|| Error::NotFound(format!("worktree {}", dir.display())))?;
        if w.is_main {
            return Err(Error::InvalidWorktreePath {
                path: dir.to_path_buf(),
                reason: "the main worktree cannot be removed".into(),
            });
        }
        if !force {
            let mut details = Vec::new();
            if w.locked {
                details.push(format!("worktree {} is locked", w.path.display()));
            }
            if !w.prunable && w.path.is_dir() {
                let admin = self.admin_dir_of(&w.path)?;
                if let Some(op) = self.operation_in_progress(&admin) {
                    details.push(format!("a {op} is in progress in the worktree"));
                }
                let st = self.status_at(&w.path)?;
                if !st.is_empty() {
                    let paths: Vec<String> = st.iter().take(20).map(|e| e.path.clone()).collect();
                    details.push(format!("uncommitted changes: {}", paths.join(", ")));
                }
                if let (None, Some(h)) = (&w.branch, &w.head) {
                    let n = self
                        .git()
                        .args(["rev-list", "--count"])
                        .arg(h)
                        .args(["--not", "--single-worktree", "--all"])
                        .stdout()?;
                    if n.trim() != "0" {
                        details.push(format!(
                            "the detached HEAD has {} commit(s) on no ref",
                            n.trim()
                        ));
                    }
                }
            }
            if !details.is_empty() {
                return Err(Error::UnmergedWork {
                    what: format!("worktree {}", w.path.display()),
                    target: String::new(),
                    details,
                });
            }
        }
        let mut cmd = self.git().args(["worktree", "remove", "--force"]);
        if w.locked {
            cmd = cmd.arg("--force");
        }
        cmd.arg(&w.path).run()?;
        Ok(())
    }

    /// Deletes a directory that git no longer knows as a worktree (see
    /// [`LeftoverScan::orphan_dirs`](crate::LeftoverScan)). A non-empty directory is only
    /// deleted with `force`. Refuses paths inside or containing the repository.
    pub fn remove_orphan_dir(&self, dir: &Path, force: bool) -> Result<()> {
        let bad = |reason: &str| Error::InvalidWorktreePath {
            path: dir.to_path_buf(),
            reason: reason.to_string(),
        };
        if !dir.is_absolute() {
            return Err(bad("path must be absolute"));
        }
        if util::path_within(dir, &self.root)
            || util::path_within(dir, &self.common_dir)
            || util::path_within(&self.root, dir)
        {
            return Err(bad("path is inside or contains the repository"));
        }
        if self
            .list_worktrees()?
            .iter()
            .any(|w| util::same_path(&w.path, dir))
        {
            return Err(bad("path is a registered worktree; use remove_session"));
        }
        if !dir.exists() {
            return Ok(());
        }
        let empty = std::fs::read_dir(dir)
            .map_err(|e| Error::io(dir, e))?
            .next()
            .is_none();
        if !empty && !force {
            return Err(Error::UnmergedWork {
                what: format!("directory {}", dir.display()),
                target: String::new(),
                details: vec!["directory is not empty".into()],
            });
        }
        std::fs::remove_dir_all(dir).map_err(|e| Error::io(dir, e))
    }
}

/// Splits `rev-list --left-right --count` output.
pub(crate) fn parse_left_right(s: &str) -> Option<(u32, u32)> {
    let mut it = s.split_whitespace();
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}
