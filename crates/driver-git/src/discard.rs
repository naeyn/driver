//! Discarding a changeset while keeping it recoverable under
//! `refs/driver/discarded/<session-id>/<unix-seconds>`.

use std::time::Duration;

use crate::error::{Error, Result};
use crate::repo::{RefOp, Repo};
use crate::types::{BranchInfo, DiscardedChangeset, Identity};
use crate::util::{self, now_unix};

impl Repo {
    /// Discards a session: captures uncommitted worktree changes (as the app), keeps the
    /// branch tip under `refs/driver/discarded/<session>/<now>`, then removes the
    /// worktree and the branch. Nothing is lost until [`Repo::prune_discarded`].
    pub fn discard(&self, session_id: &str) -> Result<DiscardedChangeset> {
        util::validate_session_id(session_id)?;
        let bref = util::session_ref(session_id);
        let wt = self.session_worktree(session_id)?;
        if let Some(w) = &wt {
            if !w.prunable && w.path.is_dir() {
                self.capture_worktree(
                    session_id,
                    "Uncommitted agent changes (discarded)",
                    &Identity::driver(),
                )?;
            }
        }
        let tip = self
            .ref_tip(&bref)?
            .ok_or_else(|| Error::NotFound(util::session_branch(session_id)))?;

        // 1. Keep the tip (create-only; bump the timestamp on a collision).
        let mut ts = now_unix();
        let refname = loop {
            let r = format!("{}{session_id}/{ts}", util::DISCARDED_NS);
            match self.ref_transaction(
                &[RefOp::Create {
                    refname: r.clone(),
                    new: tip.clone(),
                }],
                "driver: discard",
            ) {
                Ok(()) => break r,
                Err(Error::ConcurrentUpdate { .. }) if self.ref_tip(&r)?.is_some() => ts += 1,
                Err(e) => return Err(e),
            }
        };

        // 2. Remove the worktree, 3. delete the branch.
        if let Some(w) = wt {
            let mut cmd = self.git().args(["worktree", "remove", "--force"]);
            if w.locked {
                cmd = cmd.arg("--force");
            }
            cmd.arg(&w.path).run()?;
        }
        self.ref_transaction(
            &[RefOp::Delete {
                refname: bref,
                old: Some(tip.clone()),
            }],
            "driver: discard",
        )?;
        let _ = self
            .git()
            .args(["config", "--remove-section"])
            .arg(format!("branch.{}", util::session_branch(session_id)))
            .output();
        // The discard ref keeps the work; the per-turn checkpoints are not needed any more.
        self.delete_checkpoints(session_id)?;
        Ok(DiscardedChangeset {
            session_id: session_id.to_string(),
            discarded_at: ts,
            tip,
            refname,
        })
    }

    /// Discarded changesets, oldest first; all sessions when `session_id` is `None`.
    pub fn list_discarded(&self, session_id: Option<&str>) -> Result<Vec<DiscardedChangeset>> {
        let prefix = match session_id {
            Some(s) => {
                util::validate_session_id(s)?;
                format!("{}{s}", util::DISCARDED_NS)
            }
            None => util::DISCARDED_NS.trim_end_matches('/').to_string(),
        };
        let mut v: Vec<DiscardedChangeset> = self
            .list_refs(&prefix)?
            .into_iter()
            .filter_map(|(refname, tip)| {
                let rest = refname.strip_prefix(util::DISCARDED_NS)?;
                let (sid, ts) = rest.split_once('/')?;
                let ts: i64 = ts.parse().ok()?;
                if session_id.is_some_and(|s| s != sid) {
                    return None;
                }
                Some(DiscardedChangeset {
                    session_id: sid.to_string(),
                    discarded_at: ts,
                    tip,
                    refname,
                })
            })
            .collect();
        v.sort_by(|a, b| (a.discarded_at, &a.session_id).cmp(&(b.discarded_at, &b.session_id)));
        Ok(v)
    }

    /// Recreates `driver/<session_id>` from a discarded changeset (the newest one, or the
    /// one discarded at `discarded_at`) and drops that discard ref, atomically. Use
    /// [`Repo::attach_worktree`] to get a worktree for it again.
    pub fn restore_discarded(
        &self,
        session_id: &str,
        discarded_at: Option<i64>,
    ) -> Result<BranchInfo> {
        let all = self.list_discarded(Some(session_id))?;
        let d = match discarded_at {
            Some(ts) => all.into_iter().find(|d| d.discarded_at == ts),
            None => all.into_iter().last(),
        }
        .ok_or_else(|| Error::NotFound(format!("discarded changeset of session {session_id}")))?;
        let bref = util::session_ref(session_id);
        if self.ref_tip(&bref)?.is_some() {
            return Err(Error::BranchExists(util::session_branch(session_id)));
        }
        self.ref_transaction(
            &[
                RefOp::Create {
                    refname: bref.clone(),
                    new: d.tip.clone(),
                },
                RefOp::Delete {
                    refname: d.refname.clone(),
                    old: Some(d.tip.clone()),
                },
            ],
            "driver: restore discarded",
        )?;
        Ok(BranchInfo {
            refname: bref,
            name: util::session_branch(session_id),
            tip: d.tip,
            session_id: Some(session_id.to_string()),
        })
    }

    /// Permanently drops discarded changesets older than `older_than` (retention).
    pub fn prune_discarded(&self, older_than: Duration) -> Result<Vec<DiscardedChangeset>> {
        self.prune_discarded_before(now_unix() - older_than.as_secs() as i64)
    }

    /// Permanently drops discarded changesets discarded before `cutoff` (unix seconds).
    pub fn prune_discarded_before(&self, cutoff: i64) -> Result<Vec<DiscardedChangeset>> {
        let doomed: Vec<DiscardedChangeset> = self
            .list_discarded(None)?
            .into_iter()
            .filter(|d| d.discarded_at < cutoff)
            .collect();
        let ops: Vec<RefOp> = doomed
            .iter()
            .map(|d| RefOp::Delete {
                refname: d.refname.clone(),
                old: Some(d.tip.clone()),
            })
            .collect();
        self.ref_transaction(&ops, "driver: prune discarded")?;
        Ok(doomed)
    }
}
