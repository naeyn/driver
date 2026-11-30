//! Per-turn checkpoints of a session worktree under
//! `refs/driver/checkpoints/<session-id>/turn/<n>`.
//!
//! A checkpoint is a commit of the worktree as it is on disk after turn `n` (tracked and
//! untracked files, ignored files excluded), with the worktree's HEAD as its parent. It
//! is built in a temporary index: the session's index, branch and files are never
//! touched. The refs go away with the session's worktree and branch
//! ([`Repo::remove_session`], [`Repo::discard`]).

use crate::error::{Error, Result};
use crate::repo::{RefOp, Repo};
use crate::types::{Checkpoint, Identity, Oid};
use crate::util::{self, lossy};

/// Subject of a checkpoint commit: `driver checkpoint <session> turn <n>`, then
/// ` at <id>` when the conversation can be resumed at that point.
fn subject(session_id: &str, turn: u32, resume_at: Option<&str>) -> String {
    match resume_at {
        Some(at) => format!("driver checkpoint {session_id} turn {turn} at {at}"),
        None => format!("driver checkpoint {session_id} turn {turn}"),
    }
}

fn resume_at_of(subject: &str) -> Option<String> {
    let (_, at) = subject.rsplit_once(" at ")?;
    let at = at.trim();
    (!at.is_empty() && !at.contains(char::is_whitespace)).then(|| at.to_string())
}

impl Repo {
    /// Takes (or replaces) checkpoint `turn` of the session's worktree. `resume_at` is the
    /// backend's id of the turn's last message, kept with the checkpoint.
    pub fn checkpoint(
        &self,
        session_id: &str,
        turn: u32,
        resume_at: Option<&str>,
    ) -> Result<Checkpoint> {
        let wt = self.require_session_worktree(session_id)?;
        let tree = self.working_tree_tree(&wt.path)?;
        let head = wt.head.clone();
        let parents: Vec<&Oid> = head.iter().collect();
        let resume_at = resume_at.filter(|a| !a.is_empty() && !a.contains(char::is_whitespace));
        let msg = subject(session_id, turn, resume_at);
        let commit = self.commit_tree(
            &tree,
            &parents,
            msg.as_bytes(),
            &Identity::driver(),
            &Identity::driver(),
            None,
        )?;
        self.ref_transaction(
            &[RefOp::Update {
                refname: Checkpoint::refname_of(session_id, turn),
                new: commit.clone(),
                old: None,
            }],
            "driver: checkpoint",
        )?;
        Ok(Checkpoint {
            session_id: session_id.to_string(),
            turn,
            commit,
            tree,
            head,
            created_at: util::now_unix(),
            resume_at: resume_at.map(str::to_string),
        })
    }

    /// Checkpoints ordered by session and turn; all sessions when `None`.
    pub fn list_checkpoints(&self, session_id: Option<&str>) -> Result<Vec<Checkpoint>> {
        let prefix = match session_id {
            Some(s) => {
                util::validate_session_id(s)?;
                format!("{}{s}/turn", util::CHECKPOINT_NS)
            }
            None => util::CHECKPOINT_NS.trim_end_matches('/').to_string(),
        };
        let out = self
            .git()
            .args([
                "for-each-ref",
                "--format=%(refname)%09%(objectname)%09%(tree)%09%(parent)%09%(committerdate:unix)%09%(contents:subject)",
            ])
            .arg(&prefix)
            .run()?;
        let mut v = Vec::new();
        for line in lossy(&out.stdout).lines() {
            let f: Vec<&str> = line.splitn(6, '\t').collect();
            if f.len() != 6 {
                continue;
            }
            let Some(rest) = f[0].strip_prefix(util::CHECKPOINT_NS) else {
                continue;
            };
            let Some((sid, turn)) = rest.split_once("/turn/") else {
                continue;
            };
            let Ok(turn) = turn.parse::<u32>() else {
                continue;
            };
            if session_id.is_some_and(|s| s != sid) {
                continue;
            }
            let (Some(commit), Some(tree)) = (Oid::parse(f[1]), Oid::parse(f[2])) else {
                continue;
            };
            v.push(Checkpoint {
                session_id: sid.to_string(),
                turn,
                commit,
                tree,
                head: f[3].split_whitespace().next().and_then(Oid::parse),
                created_at: f[4].trim().parse().unwrap_or(0),
                resume_at: resume_at_of(f[5]),
            });
        }
        v.sort_by(|a, b| (&a.session_id, a.turn).cmp(&(&b.session_id, b.turn)));
        Ok(v)
    }

    pub fn get_checkpoint(&self, session_id: &str, turn: u32) -> Result<Checkpoint> {
        self.list_checkpoints(Some(session_id))?
            .into_iter()
            .find(|c| c.turn == turn)
            .ok_or_else(|| Error::NotFound(Checkpoint::refname_of(session_id, turn)))
    }

    /// Makes the session worktree's files match `rev` (a checkpoint commit, or any commit
    /// such as the session's base): files it lacks are deleted, the others written.
    /// Ignored files are kept; the index, HEAD and branch are not touched, so the result
    /// shows as uncommitted changes. Returns the written and the removed paths.
    pub fn restore_worktree_to(
        &self,
        session_id: &str,
        rev: &str,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let wt = self.require_session_worktree(session_id)?;
        let target = self.resolve_tree(rev)?;
        let admin = self.admin_dir_of(&wt.path)?;
        let current = self.working_tree_tree(&wt.path)?;
        self.restore_tree_at(&wt.path, &admin, &current, &target, None)
    }

    /// Deletes all checkpoints of a session; returns how many were deleted.
    pub fn delete_checkpoints(&self, session_id: &str) -> Result<usize> {
        let cps = self.list_checkpoints(Some(session_id))?;
        self.delete_checkpoint_refs(&cps, "driver: delete checkpoints")?;
        Ok(cps.len())
    }

    /// Deletes the checkpoints of sessions that have neither a branch nor a worktree any
    /// more (left behind by a crash between removing a session and its checkpoints).
    pub fn prune_orphan_checkpoints(&self) -> Result<Vec<Checkpoint>> {
        let mut doomed = Vec::new();
        for c in self.list_checkpoints(None)? {
            let alive = self
                .ref_tip(&util::session_ref(&c.session_id))?
                .is_some()
                || self.session_worktree(&c.session_id)?.is_some();
            if !alive {
                doomed.push(c);
            }
        }
        self.delete_checkpoint_refs(&doomed, "driver: prune checkpoints")?;
        Ok(doomed)
    }

    fn delete_checkpoint_refs(&self, cps: &[Checkpoint], reason: &str) -> Result<()> {
        let ops: Vec<RefOp> = cps
            .iter()
            .map(|c| RefOp::Delete {
                refname: Checkpoint::refname_of(&c.session_id, c.turn),
                old: Some(c.commit.clone()),
            })
            .collect();
        self.ref_transaction(&ops, reason)
    }

    fn resolve_tree(&self, rev: &str) -> Result<Oid> {
        self.rev_parse_opt(&format!("{rev}^{{tree}}"))?
            .ok_or_else(|| Error::NotFound(rev.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_point_round_trips_through_the_subject() {
        let s = subject("s-1", 3, Some("0b6a-uuid"));
        assert_eq!(s, "driver checkpoint s-1 turn 3 at 0b6a-uuid");
        assert_eq!(resume_at_of(&s).as_deref(), Some("0b6a-uuid"));
        assert_eq!(resume_at_of(&subject("s-1", 3, None)), None);
    }
}
