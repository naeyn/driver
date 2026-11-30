//! Pair-mode snapshots of the user's checkout under
//! `refs/driver/snapshots/<session-id>/<seq>`.
//!
//! A snapshot is a commit (parent: the checkout's HEAD) of the working tree as it is on
//! disk: tracked and untracked files, ignored files excluded. It is built in a temporary
//! index, so the user's index and files are never touched.

use std::time::Duration;

use crate::error::{Error, Result};
use crate::repo::{RefOp, Repo};
use crate::types::{Identity, Oid, RestoreOutcome, Snapshot, SnapshotId};
use crate::util::{self, lossy, now_unix, split_nul};

impl Repo {
    /// Takes the next snapshot of the checkout for `session_id`.
    pub fn snapshot(&self, session_id: &str) -> Result<Snapshot> {
        util::validate_session_id(session_id)?;
        let tree = self.working_tree_tree(&self.root)?;
        let head = self.head()?;
        let parents: Vec<&Oid> = head.iter().collect();
        for _ in 0..16 {
            let seq = self
                .list_snapshots(Some(session_id))?
                .last()
                .map(|s| s.id.seq + 1)
                .unwrap_or(1);
            let id = SnapshotId::new(session_id, seq);
            let msg = format!("driver snapshot {session_id}/{seq}");
            let commit = self.commit_tree(
                &tree,
                &parents,
                msg.as_bytes(),
                &Identity::driver(),
                &Identity::driver(),
                None,
            )?;
            match self.ref_transaction(
                &[RefOp::Create {
                    refname: id.refname(),
                    new: commit.clone(),
                }],
                "driver: snapshot",
            ) {
                Ok(()) => {
                    // Read it back so `created_at` is the commit date, exactly as
                    // `list_snapshots` and the prune functions see it.
                    return self.get_snapshot(&id).or_else(|_| {
                        Ok(Snapshot {
                            id,
                            commit,
                            tree,
                            head,
                            created_at: now_unix(),
                        })
                    });
                }
                Err(Error::ConcurrentUpdate { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(Error::ConcurrentUpdate {
            refname: format!("{}{session_id}", util::SNAPSHOT_NS),
            detail: "could not allocate a snapshot number".into(),
        })
    }

    /// Snapshots ordered by session and sequence number; all sessions when `None`.
    pub fn list_snapshots(&self, session_id: Option<&str>) -> Result<Vec<Snapshot>> {
        let prefix = match session_id {
            Some(s) => {
                util::validate_session_id(s)?;
                format!("{}{s}", util::SNAPSHOT_NS)
            }
            None => util::SNAPSHOT_NS.trim_end_matches('/').to_string(),
        };
        let out = self
            .git()
            .args([
                "for-each-ref",
                "--format=%(refname)%09%(objectname)%09%(tree)%09%(parent)%09%(committerdate:unix)",
            ])
            .arg(&prefix)
            .run()?;
        let mut v = Vec::new();
        for line in lossy(&out.stdout).lines() {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() != 5 {
                continue;
            }
            let Some(rest) = f[0].strip_prefix(util::SNAPSHOT_NS) else {
                continue;
            };
            let Some((sid, seq)) = rest.split_once('/') else {
                continue;
            };
            let Ok(seq) = seq.parse::<u32>() else {
                continue;
            };
            if session_id.is_some_and(|s| s != sid) {
                continue;
            }
            let (Some(commit), Some(tree)) = (Oid::parse(f[1]), Oid::parse(f[2])) else {
                continue;
            };
            v.push(Snapshot {
                id: SnapshotId::new(sid, seq),
                commit,
                tree,
                head: f[3].split_whitespace().next().and_then(Oid::parse),
                created_at: f[4].trim().parse().unwrap_or(0),
            });
        }
        v.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(v)
    }

    pub fn get_snapshot(&self, id: &SnapshotId) -> Result<Snapshot> {
        self.list_snapshots(Some(&id.session_id))?
            .into_iter()
            .find(|s| s.id == *id)
            .ok_or_else(|| Error::NotFound(id.refname()))
    }

    /// Restores files of the checkout to their content in snapshot `id`: everything, or
    /// only `paths` (files or directories, repo-relative). Files the snapshot does not
    /// have are deleted (within `paths`). A safety snapshot of the current state is taken
    /// first so the restore can itself be undone. The index is not modified, so restored
    /// changes show up as unstaged. Ignored files are never deleted; if one sits where
    /// the snapshot has a file, nothing is changed and [`Error::DirtyOverlap`] is returned.
    pub fn restore_snapshot(
        &self,
        id: &SnapshotId,
        paths: Option<&[String]>,
    ) -> Result<RestoreOutcome> {
        let snap = self.get_snapshot(id)?;
        let mut specs = Vec::new();
        if let Some(ps) = paths {
            for p in ps {
                specs.push(util::validate_rel_path(p)?);
            }
        }
        let safety = self.snapshot(&id.session_id)?;
        if paths.is_some() && specs.is_empty() {
            return Ok(RestoreOutcome {
                safety_snapshot: safety,
                written: vec![],
                removed: vec![],
            });
        }
        let specs = paths.map(|_| specs);
        let (written, removed) =
            self.restore_tree_at(&self.root, &self.git_dir, &safety.tree, &snap.tree, specs.as_deref())?;
        Ok(RestoreOutcome {
            safety_snapshot: safety,
            written,
            removed,
        })
    }

    /// Makes the files of working tree `dir` (admin dir `admin`) whose content is `current`
    /// match `target`: files `target` lacks are deleted, the others written; only within
    /// `specs` when given. Ignored files are never deleted; if one sits where `target` has
    /// a file, nothing is changed and [`Error::DirtyOverlap`] is returned. The index is
    /// not modified. Returns the written and the removed paths.
    pub(crate) fn restore_tree_at(
        &self,
        dir: &std::path::Path,
        admin: &std::path::Path,
        current: &Oid,
        target: &Oid,
        specs: Option<&[String]>,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let mut cmd = self
            .git()
            .args([
                "diff-tree",
                "-r",
                "-z",
                "--name-status",
                "--no-renames",
                "--no-ext-diff",
            ])
            .arg(current)
            .arg(target);
        if let Some(specs) = specs {
            cmd = cmd.arg("--").args(specs);
        }
        let out = cmd.run()?;
        let recs = split_nul(&out.stdout);
        let mut to_write = Vec::new();
        let mut to_remove = Vec::new();
        let mut blocked = Vec::new();
        let mut i = 0;
        while i + 1 < recs.len() {
            let status = lossy(recs[i]);
            let path = lossy(recs[i + 1]);
            i += 2;
            if status.starts_with('D') {
                to_remove.push(path);
            } else {
                // A path the current tree lacks but that exists as a file is ignored (the
                // safety snapshot excludes ignored files): never overwrite it.
                if status.starts_with('A') {
                    let abs = util::join_rel(dir, &path);
                    if abs.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                        blocked.push(path.clone());
                    }
                }
                to_write.push(path);
            }
        }
        if !blocked.is_empty() {
            return Err(Error::DirtyOverlap {
                worktree: dir.to_path_buf(),
                paths: blocked,
            });
        }
        // Deletions first, so a file can replace a directory of the same name.
        for p in &to_remove {
            let abs = util::join_rel(dir, p);
            match std::fs::remove_file(&abs) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io(&abs, e)),
            }
            util::prune_empty_parents(dir, &abs);
        }
        if !to_write.is_empty() {
            let tmp = self.temp_index(admin, false)?;
            self.git_in(dir)
                .env("GIT_INDEX_FILE", &tmp.path)
                .arg("read-tree")
                .arg(target)
                .run()?;
            let mut input = Vec::new();
            for p in &to_write {
                let abs = util::join_rel(dir, p);
                // A directory in the way of a file (all of whose files the snapshot
                // lacks) has already been emptied above; remove it if it is now empty.
                if abs.is_dir() {
                    let _ = std::fs::remove_dir(&abs);
                }
                input.extend_from_slice(p.as_bytes());
                input.push(0);
            }
            self.git_in(dir)
                .env("GIT_INDEX_FILE", &tmp.path)
                .args(["checkout-index", "-f", "-z", "--stdin"])
                .stdin(input)
                .run()?;
        }
        Ok((to_write, to_remove))
    }

    /// Deletes all snapshots of a session; returns how many were deleted.
    pub fn delete_snapshots(&self, session_id: &str) -> Result<usize> {
        let snaps = self.list_snapshots(Some(session_id))?;
        self.delete_snapshot_refs(&snaps, "driver: delete snapshots")?;
        Ok(snaps.len())
    }

    /// Deletes snapshots taken more than `older_than` ago (retention).
    pub fn prune_snapshots(&self, older_than: Duration) -> Result<Vec<Snapshot>> {
        self.prune_snapshots_before(now_unix() - older_than.as_secs() as i64)
    }

    /// Deletes snapshots taken before `cutoff` (unix seconds).
    pub fn prune_snapshots_before(&self, cutoff: i64) -> Result<Vec<Snapshot>> {
        let doomed: Vec<Snapshot> = self
            .list_snapshots(None)?
            .into_iter()
            .filter(|s| s.created_at < cutoff)
            .collect();
        self.delete_snapshot_refs(&doomed, "driver: prune snapshots")?;
        Ok(doomed)
    }

    fn delete_snapshot_refs(&self, snaps: &[Snapshot], reason: &str) -> Result<()> {
        let ops: Vec<RefOp> = snaps
            .iter()
            .map(|s| RefOp::Delete {
                refname: s.id.refname(),
                old: Some(s.commit.clone()),
            })
            .collect();
        self.ref_transaction(&ops, reason)
    }
}
