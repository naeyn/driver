//! Mergeability checks and merging a changeset into its target branch without ever
//! destroying uncommitted work in the user's checkout.
//!
//! A merge first builds the new target commit with plumbing (`merge-tree --write-tree`,
//! `commit-tree`), which touches neither a working tree nor an index. Only then is the
//! target advanced, by a fast-forward:
//!
//! * target not checked out anywhere: compare-and-swap `update-ref`; no files touched.
//! * target checked out in a worktree: refuse if an operation (merge, rebase, ...) is in
//!   progress there or if any uncommitted change (staged, unstaged or untracked) touches a
//!   path the merge rewrites ([`Error::DirtyOverlap`]); otherwise `git merge --ff-only`
//!   in that worktree, which carries unrelated uncommitted changes along and itself
//!   refuses to overwrite untracked or ignored files ([`Error::CheckoutBlocked`]). If git
//!   fails part-way (a file locked by an editor on Windows), the files it already wrote
//!   are restored from the unchanged index before `CheckoutBlocked` is returned.

use std::collections::BTreeSet;
use std::path::Path;

use crate::error::{Error, Result};
use crate::repo::{RefOp, Repo};
use crate::types::{
    AheadBehind, Identity, MergeCheck, MergeCheckOutcome, MergeOptions, MergeOutcome, MergeStyle,
    Oid, StashRestore, WorktreeInfo,
};
use crate::util::{self, lossy, path_key, split_nul};
use crate::worktree::parse_left_right;

/// Result of `git merge-tree --write-tree`.
pub(crate) enum TreeMerge {
    Clean(Oid),
    Conflicts(Vec<String>),
}

impl Repo {
    /// Merge-base of `branch` and `target` and how far each is ahead of the other.
    pub fn ahead_behind(&self, branch: &str, target: &str) -> Result<AheadBehind> {
        let (_, tip) = self.branch_and_tip(branch)?;
        let (_, ttip) = self.branch_and_tip(target)?;
        self.ahead_behind_oids(&tip, &ttip)
    }

    pub(crate) fn ahead_behind_oids(&self, tip: &Oid, target_tip: &Oid) -> Result<AheadBehind> {
        let s = self
            .git()
            .args(["rev-list", "--left-right", "--count"])
            .arg(format!("{target_tip}...{tip}"))
            .stdout()?;
        let (behind, ahead) =
            parse_left_right(&s).ok_or_else(|| Error::Parse(format!("rev-list --count: {s:?}")))?;
        Ok(AheadBehind {
            merge_base: self.merge_base(tip, target_tip)?,
            ahead,
            behind,
        })
    }

    /// Whether `branch` would merge into `target` now. Uses `merge-tree --write-tree`:
    /// no working tree, index or ref is touched.
    pub fn check_mergeable(&self, branch: &str, target: &str) -> Result<MergeCheck> {
        let (_, tip) = self.branch_and_tip(branch)?;
        let (tref, ttip) = self.branch_and_tip(target)?;
        let ab = self.ahead_behind_oids(&tip, &ttip)?;
        let outcome = if ab.merge_base.is_none() {
            MergeCheckOutcome::UnrelatedHistories
        } else if self.is_ancestor(&tip, &ttip)? {
            MergeCheckOutcome::AlreadyMerged
        } else {
            match self.merge_trees(&ttip, &tip, None)? {
                TreeMerge::Conflicts(paths) => MergeCheckOutcome::Conflicts { paths },
                TreeMerge::Clean(tree) => {
                    if tree == self.tree_of(&tref)? {
                        MergeCheckOutcome::AlreadyMerged
                    } else {
                        MergeCheckOutcome::Clean { tree }
                    }
                }
            }
        };
        Ok(MergeCheck {
            branch_tip: tip,
            target_tip: ttip,
            merge_base: ab.merge_base,
            ahead: ab.ahead,
            behind: ab.behind,
            outcome,
        })
    }

    /// Whether everything on `branch` is already in `target`: the tip is an ancestor of
    /// the target, every commit has an equivalent patch in the target (rebase merges), or
    /// merging it would not change the target's tree (squash merges).
    pub fn is_integrated(&self, branch: &str, target: &str) -> Result<bool> {
        let (_, tip) = self.branch_and_tip(branch)?;
        self.is_integrated_oid(&tip, target)
    }

    pub(crate) fn is_integrated_oid(&self, tip: &Oid, target: &str) -> Result<bool> {
        let (_, ttip) = self.branch_and_tip(target)?;
        if self.is_ancestor(tip, &ttip)? {
            return Ok(true);
        }
        if self.merge_base(tip, &ttip)?.is_none() {
            return Ok(false);
        }
        if let TreeMerge::Clean(tree) = self.merge_trees(&ttip, tip, None)? {
            if tree == self.tree_of(ttip.as_str())? {
                return Ok(true);
            }
        }
        // `git cherry` marks commits with an equivalent patch upstream with '-'. It skips
        // merge commits, so also require that it accounted for every commit.
        let out = self.git().arg("cherry").arg(&ttip).arg(tip).run()?;
        let text = lossy(&out.stdout);
        let minus = text.lines().filter(|l| l.starts_with('-')).count();
        let plus = text.lines().filter(|l| l.starts_with('+')).count();
        let total = self.count_commits(tip, &ttip)? as usize;
        Ok(plus == 0 && total > 0 && minus == total)
    }

    /// `merge-tree --write-tree` of two commits (optionally with an explicit base).
    pub(crate) fn merge_trees(
        &self,
        ours: &Oid,
        theirs: &Oid,
        base: Option<&Oid>,
    ) -> Result<TreeMerge> {
        let mut cmd = self.git().args([
            "merge-tree",
            "--write-tree",
            "-z",
            "--name-only",
            "--no-messages",
        ]);
        if let Some(b) = base {
            cmd = cmd.arg(format!("--merge-base={b}"));
        }
        let out = cmd.arg(ours).arg(theirs).run_ok(&[0, 1])?;
        let recs = split_nul(&out.stdout);
        let tree = recs
            .first()
            .and_then(|t| Oid::parse(&lossy(t)))
            .ok_or_else(|| Error::Parse("merge-tree printed no tree".into()))?;
        if out.code == Some(0) {
            return Ok(TreeMerge::Clean(tree));
        }
        let mut paths: Vec<String> = recs[1..]
            .iter()
            .filter(|r| !r.is_empty())
            .map(|r| lossy(r))
            .collect();
        paths.sort();
        paths.dedup();
        Ok(TreeMerge::Conflicts(paths))
    }

    fn branch_and_tip(&self, branch: &str) -> Result<(String, Oid)> {
        let r = util::branch_ref(branch)?;
        let tip = self
            .ref_tip(&r)?
            .ok_or_else(|| Error::NotFound(r.clone()))?;
        Ok((r, tip))
    }

    /// Merges `branch` into `target` (see the module docs for how the user's checkout
    /// is protected).
    ///
    /// Refuses, before changing anything, with:
    /// [`Error::WorktreeDirty`] if `branch` is checked out somewhere with uncommitted
    /// changes (capture them first); [`Error::NothingToMerge`]; [`Error::Conflicts`];
    /// [`Error::NotFastForward`] (FastForwardOnly); [`Error::MergeCommitsInHistory`]
    /// (Rebase); [`Error::OperationInProgress`] if the target is being rebased/bisected or
    /// its worktree is mid-merge; [`Error::DirtyOverlap`]; [`Error::CheckoutBlocked`];
    /// [`Error::ConcurrentUpdate`] if the target moved meanwhile.
    pub fn merge(&self, branch: &str, target: &str, opts: &MergeOptions) -> Result<MergeOutcome> {
        let (bref, tip) = self.branch_and_tip(branch)?;
        let (tref, old) = self.branch_and_tip(target)?;
        if bref == tref {
            return Err(Error::NothingToMerge {
                branch: util::short_branch(&bref),
                target: util::short_branch(&tref),
            });
        }
        let worktrees = self.list_worktrees()?;
        let bshort = util::short_branch(&bref);
        let tshort = util::short_branch(&tref);

        // Uncommitted work on the source branch would silently be left out.
        if let Some(w) = live_worktree_with(&worktrees, &bshort) {
            let st = self.status_at(&w.path)?;
            if !st.is_empty() {
                return Err(Error::WorktreeDirty {
                    path: w.path.clone(),
                    paths: st.into_iter().map(|e| e.path).collect(),
                });
            }
        }
        if self.is_ancestor(&tip, &old)? {
            return Err(Error::NothingToMerge {
                branch: bshort,
                target: tshort,
            });
        }

        let author = opts.author.clone().unwrap_or_else(|| self.user_identity());
        let committer = opts.committer.clone().unwrap_or_else(|| author.clone());
        let message = if opts.message.trim().is_empty() {
            format!("Merge {bshort} into {tshort}")
        } else {
            opts.message.clone()
        };

        // Build the new target commit without touching anything.
        let mut created = Vec::new();
        let new = match opts.style {
            MergeStyle::FastForwardOnly => {
                if !self.is_ancestor(&old, &tip)? {
                    return Err(Error::NotFastForward {
                        branch: bshort,
                        target: tshort,
                    });
                }
                tip.clone()
            }
            MergeStyle::Squash | MergeStyle::MergeCommit => {
                if self.merge_base(&old, &tip)?.is_none() {
                    return Err(Error::Conflicts {
                        branch: bshort,
                        target: tshort,
                        paths: vec!["(unrelated histories)".into()],
                    });
                }
                let tree = match self.merge_trees(&old, &tip, None)? {
                    TreeMerge::Clean(t) => t,
                    TreeMerge::Conflicts(paths) => {
                        return Err(Error::Conflicts {
                            branch: bshort,
                            target: tshort,
                            paths,
                        })
                    }
                };
                let parents: Vec<&Oid> = if opts.style == MergeStyle::Squash {
                    if tree == self.tree_of(old.as_str())? {
                        return Err(Error::NothingToMerge {
                            branch: bshort,
                            target: tshort,
                        });
                    }
                    vec![&old]
                } else {
                    vec![&old, &tip]
                };
                let c = self.commit_tree(
                    &tree,
                    &parents,
                    message.as_bytes(),
                    &author,
                    &committer,
                    None,
                )?;
                created.push(c.clone());
                c
            }
            MergeStyle::Rebase => {
                if self.is_ancestor(&old, &tip)? {
                    tip.clone()
                } else {
                    let (n, made) = self.replay(&tip, &old, &committer, &bshort, &tshort)?;
                    created = made;
                    n
                }
            }
        };

        let updated = self.advance_target(&tref, &old, &new, &worktrees, &committer)?;
        Ok(MergeOutcome {
            style: opts.style,
            target: tshort,
            old_tip: old,
            new_tip: new,
            created,
            updated_checkout: updated,
        })
    }

    /// Replays `tip --not onto` onto `onto` one commit at a time, keeping authorship and
    /// messages. Commits that become empty are dropped.
    fn replay(
        &self,
        tip: &Oid,
        onto: &Oid,
        committer: &Identity,
        bshort: &str,
        tshort: &str,
    ) -> Result<(Oid, Vec<Oid>)> {
        let out = self
            .git()
            .args(["rev-list", "--reverse", "--topo-order", "--parents"])
            .arg(tip)
            .arg("--not")
            .arg(onto)
            .run()?;
        let mut current = onto.clone();
        let mut current_tree = self.tree_of(onto.as_str())?;
        let mut created = Vec::new();
        for line in lossy(&out.stdout).lines() {
            let ids: Vec<Oid> = line.split_whitespace().filter_map(Oid::parse).collect();
            let Some((c, parents)) = ids.split_first() else {
                continue;
            };
            if parents.len() > 1 {
                return Err(Error::MergeCommitsInHistory {
                    branch: bshort.to_string(),
                });
            }
            let tree = if let Some(p) = parents.first() {
                match self.merge_trees(&current, c, Some(p))? {
                    TreeMerge::Clean(t) => t,
                    TreeMerge::Conflicts(paths) => {
                        return Err(Error::Conflicts {
                            branch: bshort.to_string(),
                            target: tshort.to_string(),
                            paths,
                        })
                    }
                }
            } else {
                // A root commit on the branch: unrelated history.
                return Err(Error::Conflicts {
                    branch: bshort.to_string(),
                    target: tshort.to_string(),
                    paths: vec!["(unrelated histories)".into()],
                });
            };
            if tree == current_tree {
                continue;
            }
            let (author, date, message) = self.commit_meta(c)?;
            let n = self.commit_tree(
                &tree,
                &[&current],
                &message,
                &author,
                committer,
                Some(&date),
            )?;
            created.push(n.clone());
            current = n;
            current_tree = tree;
        }
        if &current == onto {
            return Err(Error::NothingToMerge {
                branch: bshort.to_string(),
                target: tshort.to_string(),
            });
        }
        Ok((current, created))
    }

    /// Author identity, author date (git internal format) and raw message of a commit.
    fn commit_meta(&self, c: &Oid) -> Result<(Identity, String, Vec<u8>)> {
        let out = self.git().args(["cat-file", "commit"]).arg(c).run()?;
        let data = out.stdout;
        let split = data
            .windows(2)
            .position(|w| w == b"\n\n")
            .ok_or_else(|| Error::Parse(format!("commit {c} has no message separator")))?;
        let headers = lossy(&data[..split]);
        let message = data[split + 2..].to_vec();
        let line = headers
            .lines()
            .find_map(|l| l.strip_prefix("author "))
            .ok_or_else(|| Error::Parse(format!("commit {c} has no author")))?;
        // "Name <email> 1700000000 +0100"
        let lt = line
            .rfind('<')
            .ok_or_else(|| Error::Parse(line.to_string()))?;
        let gt = line
            .rfind('>')
            .ok_or_else(|| Error::Parse(line.to_string()))?;
        let name = line[..lt].trim().to_string();
        let email = line[lt + 1..gt].to_string();
        let date = line[gt + 1..].trim().to_string();
        Ok((Identity { name, email }, date, message))
    }

    /// Moves `tref` from `old` to `new` (a descendant of `old`), updating the checkout
    /// that has it checked out, if any.
    fn advance_target(
        &self,
        tref: &str,
        old: &Oid,
        new: &Oid,
        worktrees: &[WorktreeInfo],
        committer: &Identity,
    ) -> Result<Option<std::path::PathBuf>> {
        let tshort = util::short_branch(tref);
        // Refuse while any worktree is rebasing or bisecting the target branch.
        for w in worktrees.iter().filter(|w| !w.prunable && w.path.is_dir()) {
            if let Ok(admin) = self.admin_dir_of(&w.path) {
                if let Some((b, op)) = self.branch_under_operation(&admin) {
                    if b == tref {
                        return Err(Error::OperationInProgress {
                            path: w.path.clone(),
                            operation: format!("{op} of {tshort}"),
                        });
                    }
                }
            }
        }
        let Some(w) = live_worktree_with(worktrees, &tshort) else {
            self.ref_transaction(
                &[RefOp::Update {
                    refname: tref.to_string(),
                    new: new.clone(),
                    old: Some(old.clone()),
                }],
                "driver: merge",
            )?;
            return Ok(None);
        };
        let wt = w.path.clone();
        let admin = self.admin_dir_of(&wt)?;
        if let Some(op) = self.operation_in_progress(&admin) {
            return Err(Error::OperationInProgress {
                path: wt,
                operation: op,
            });
        }
        let changed = self.check_overlap(&wt, old, new)?;
        // The checkout must still be at `old` (the user may have committed meanwhile).
        let head = self
            .git_in(&wt)
            .args(["rev-parse", "-q", "--verify", "HEAD^{commit}"])
            .output()?;
        if head.stdout_trimmed() != old.as_str() {
            return Err(Error::ConcurrentUpdate {
                refname: tref.to_string(),
                detail: format!("checkout at {} moved away from {old}", wt.display()),
            });
        }
        let out = self
            .git_in(&wt)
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
            .arg(new)
            .env("GIT_COMMITTER_NAME", &committer.name)
            .env("GIT_COMMITTER_EMAIL", &committer.email)
            .env("GIT_REFLOG_ACTION", "driver: merge")
            .output()?;
        let now = self.ref_tip(tref)?;
        if !out.success() {
            if now.as_ref() == Some(old) {
                // Git may have written some files before failing on another (e.g. one
                // locked by an editor). Put those back so the checkout is as before.
                self.rollback_checkout(&wt, &changed);
                return Err(Error::CheckoutBlocked {
                    worktree: wt,
                    stderr: out.stderr_string(),
                });
            }
            return Err(crate::runner::git_error("merge --ff-only", &wt, &out));
        }
        if now.as_ref() != Some(new) {
            return Err(Error::ConcurrentUpdate {
                refname: tref.to_string(),
                detail: format!("expected {new} after the fast-forward, found {now:?}"),
            });
        }
        Ok(Some(wt))
    }

    /// Refuses when uncommitted changes in `wt` touch any path that differs between
    /// `old` and `new`, or when a file the merge adds already exists on disk. Returns the
    /// paths that differ.
    fn check_overlap(&self, wt: &Path, old: &Oid, new: &Oid) -> Result<Vec<ChangedPath>> {
        let out = self
            .git()
            .args([
                "diff-tree",
                "-r",
                "-z",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "--no-ext-diff",
            ])
            .arg(old)
            .arg(new)
            .run()?;
        let recs = split_nul(&out.stdout);
        let mut changed: Vec<ChangedPath> = Vec::new();
        let mut i = 0;
        while i + 1 < recs.len() {
            // ":<old mode> <new mode> <old oid> <new oid> <status>" then the path.
            let meta = lossy(recs[i]);
            let path = lossy(recs[i + 1]);
            i += 2;
            let f: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            if f.len() < 5 {
                return Err(Error::Parse(format!("diff-tree --raw: {meta:?}")));
            }
            changed.push(ChangedPath {
                added: f[4].starts_with('A'),
                deleted: f[4].starts_with('D'),
                new_oid: Oid::parse(f[3]).filter(|o| !o.is_zero()),
                path,
            });
        }
        if changed.is_empty() {
            return Ok(changed);
        }
        let changed_keys: BTreeSet<String> = changed.iter().map(|c| path_key(&c.path)).collect();
        let status = self.status_at(wt)?;
        let mut overlap: BTreeSet<String> = BTreeSet::new();
        for e in &status {
            let k = path_key(&e.path);
            let hit = changed_keys.contains(&k)
                || changed_keys
                    .iter()
                    .any(|c| k.starts_with(&format!("{c}/")) || c.starts_with(&format!("{k}/")));
            if hit {
                overlap.insert(e.path.clone());
            }
        }
        // Files the merge adds that exist on disk although they are untracked and not
        // reported by status, i.e. ignored files git would overwrite.
        for c in &changed {
            if c.added && util::join_rel(wt, &c.path).symlink_metadata().is_ok() {
                overlap.insert(c.path.clone());
            }
        }
        if overlap.is_empty() {
            Ok(changed)
        } else {
            Err(Error::DirtyOverlap {
                worktree: wt.to_path_buf(),
                paths: overlap.into_iter().collect(),
            })
        }
    }

    /// Best-effort undo of a fast-forward checkout that failed part-way. Only files that
    /// git demonstrably wrote (their content is the merge result's blob) or removed are
    /// touched: written files are reset to the index (which still holds the old content,
    /// and none of these paths had uncommitted changes), added files are deleted, removed
    /// files are re-created.
    fn rollback_checkout(&self, wt: &Path, changed: &[ChangedPath]) {
        let mut candidates: Vec<&ChangedPath> = Vec::new();
        let mut restore: Vec<&str> = Vec::new();
        for c in changed {
            let abs = util::join_rel(wt, &c.path);
            match abs.symlink_metadata() {
                Ok(m) if !m.is_dir() && c.new_oid.is_some() && !c.path.contains('\n') => {
                    candidates.push(c)
                }
                Err(_) if !c.added => restore.push(&c.path),
                _ => {}
            }
        }
        if !candidates.is_empty() {
            let mut input = Vec::new();
            for c in &candidates {
                input.extend_from_slice(c.path.as_bytes());
                input.push(b'\n');
            }
            let hashes = self
                .git_in(wt)
                .args(["hash-object", "--stdin-paths"])
                .stdin(input)
                .stdout()
                .unwrap_or_default();
            for (c, h) in candidates.iter().zip(hashes.lines()) {
                if Oid::parse(h.trim()) != c.new_oid {
                    continue;
                }
                if c.added {
                    let abs = util::join_rel(wt, &c.path);
                    if std::fs::remove_file(&abs).is_ok() {
                        util::prune_empty_parents(wt, &abs);
                    }
                } else if !c.deleted {
                    restore.push(&c.path);
                }
            }
        }
        if !restore.is_empty() {
            let mut input = Vec::new();
            for p in restore {
                input.extend_from_slice(p.as_bytes());
                input.push(0);
            }
            let _ = self
                .git_in(wt)
                .args(["checkout-index", "-f", "-z", "--stdin"])
                .stdin(input)
                .output();
        }
    }

    /// Stash the uncommitted changes (tracked, untracked and ignored) of `paths` in the
    /// worktree `wt`, e.g. the user's edits a merge would overwrite
    /// ([`Error::DirtyOverlap`]). Returns the stash commit; `None` when there was
    /// nothing to stash.
    pub fn stash_paths(&self, wt: &Path, paths: &[String], message: &str) -> Result<Option<Oid>> {
        if paths.is_empty() {
            return Ok(None);
        }
        let before = self.stash_top(wt)?;
        let mut cmd = self
            .git_in(wt)
            .args(["stash", "push", "--all", "-m", message, "--"]);
        for p in paths {
            cmd = cmd.arg(p);
        }
        cmd.run()?;
        let after = self.stash_top(wt)?;
        Ok(after.filter(|a| Some(a) != before.as_ref()))
    }

    /// Apply a stash made by [`Repo::stash_paths`] back onto `wt` and drop it. On
    /// conflicts the stash is kept and git's conflict markers stay in the files; on any
    /// other failure the stash is kept too.
    pub fn stash_restore(&self, wt: &Path, stash: &Oid) -> Result<StashRestore> {
        let out = self
            .git_in(wt)
            .args(["stash", "apply"])
            .arg(stash.as_str())
            .output()?;
        if !out.success() {
            let unmerged = self
                .git_in(wt)
                .args(["diff", "--name-only", "-z", "--diff-filter=U"])
                .output()?;
            let paths: Vec<String> = split_nul(&unmerged.stdout).into_iter().map(lossy).collect();
            return Ok(if paths.is_empty() {
                StashRestore::Failed {
                    message: out.stderr_string(),
                }
            } else {
                StashRestore::Conflicts { paths }
            });
        }
        // Drop exactly this entry; leave the stash alone if it moved.
        let list = self
            .git_in(wt)
            .args(["stash", "list", "--format=%H"])
            .stdout()?;
        if let Some(i) = list.lines().position(|l| l.trim() == stash.as_str()) {
            self.git_in(wt)
                .args(["stash", "drop", "-q"])
                .arg(format!("stash@{{{i}}}"))
                .run()?;
        }
        Ok(StashRestore::Restored)
    }

    /// The newest stash entry, if any.
    fn stash_top(&self, wt: &Path) -> Result<Option<Oid>> {
        let out = self
            .git_in(wt)
            .args(["rev-parse", "-q", "--verify", "refs/stash"])
            .output()?;
        Ok(if out.success() {
            Oid::parse(&out.stdout_trimmed())
        } else {
            None
        })
    }
}

/// A path that differs between the old and the new target tip.
struct ChangedPath {
    path: String,
    added: bool,
    deleted: bool,
    new_oid: Option<Oid>,
}

/// The non-stale worktree that has `branch` (short name) checked out.
fn live_worktree_with<'a>(worktrees: &'a [WorktreeInfo], branch: &str) -> Option<&'a WorktreeInfo> {
    worktrees
        .iter()
        .find(|w| w.branch.as_deref() == Some(branch) && !w.prunable && w.path.is_dir())
}
