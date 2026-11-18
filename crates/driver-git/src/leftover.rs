//! Crash recovery: find everything the app left behind and say what is at risk.

use std::collections::BTreeMap;
use std::path::Path;

use crate::error::Result;
use crate::repo::Repo;
use crate::types::{LeftoverBranch, LeftoverScan, LeftoverWorktree, SessionLeftover};
use crate::util;

impl Repo {
    /// Enumerates session branches, session worktrees (including worktrees under
    /// `worktrees_root` that are no longer on their session branch), unknown directories
    /// under `worktrees_root`, discarded changesets and snapshots. For every session it
    /// reports uncommitted changes and commits not merged into `target`.
    ///
    /// Read-only. Deleting is up to the caller: [`Repo::remove_session`] refuses
    /// unmerged/uncommitted work unless forced.
    pub fn scan_leftovers(
        &self,
        target: &str,
        worktrees_root: Option<&Path>,
    ) -> Result<LeftoverScan> {
        let tref = util::branch_ref(target)?;
        let tt = self
            .ref_tip(&tref)?
            .ok_or_else(|| crate::Error::NotFound(tref.clone()))?;
        let target_tip = Some(tt.clone());
        let worktrees = self.list_worktrees()?;
        let branches = self.list_session_branches()?;
        let discarded = self.list_discarded(None)?;
        let snapshots = self.list_snapshots(None)?;

        let mut sessions: BTreeMap<String, SessionLeftover> = BTreeMap::new();
        let entry = |m: &mut BTreeMap<String, SessionLeftover>, sid: &str| {
            m.entry(sid.to_string()).or_insert_with(|| SessionLeftover {
                session_id: sid.to_string(),
                branch: None,
                worktree: None,
                has_uncommitted_changes: false,
                has_unmerged_commits: false,
                reasons: Vec::new(),
            });
        };

        for b in &branches {
            let Some(sid) = &b.session_id else { continue };
            entry(&mut sessions, sid);
            let ahead = self.count_commits(&b.tip, &tt)?;
            // Nothing ahead means the tip is an ancestor of the target.
            let integrated = ahead == 0 || self.is_integrated_oid(&b.tip, target)?;
            let preserved = self.kept_by_discard(&b.tip)?;
            let s = sessions.get_mut(sid).expect("inserted");
            if ahead > 0 && !integrated && !preserved {
                s.has_unmerged_commits = true;
                s.reasons.push(format!(
                    "{} has {ahead} commit(s) not merged into {target}",
                    b.name
                ));
            }
            s.branch = Some(LeftoverBranch {
                refname: b.refname.clone(),
                tip: b.tip.clone(),
                ahead,
                integrated,
                preserved_by_discard: preserved,
            });
        }

        for w in worktrees.iter().filter(|w| !w.is_main) {
            let under_root = worktrees_root.is_some_and(|r| util::path_within(&w.path, r));
            let sid = match (&w.session_id, under_root) {
                (Some(s), _) => s.clone(),
                (None, true) => match w
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|n| util::validate_session_id(n).is_ok())
                {
                    Some(n) => n,
                    None => continue,
                },
                (None, false) => continue,
            };
            entry(&mut sessions, &sid);
            let exists = !w.prunable && w.path.is_dir();
            let mut lw = LeftoverWorktree {
                path: w.path.clone(),
                exists_on_disk: exists,
                branch: w.branch.clone(),
                uncommitted: Vec::new(),
                operation_in_progress: None,
                locked: w.locked,
            };
            let mut reasons = Vec::new();
            let mut dirty = false;
            if exists {
                lw.uncommitted = self.status_at(&w.path)?;
                if !lw.uncommitted.is_empty() {
                    dirty = true;
                    reasons.push(format!(
                        "worktree {} has {} uncommitted path(s)",
                        w.path.display(),
                        lw.uncommitted.len()
                    ));
                }
                if let Ok(admin) = self.admin_dir_of(&w.path) {
                    lw.operation_in_progress = self.operation_in_progress(&admin);
                }
                if let Some(op) = &lw.operation_in_progress {
                    dirty = true;
                    reasons.push(format!("a {op} is in progress in {}", w.path.display()));
                }
                if w.session_id.as_deref() != Some(sid.as_str()) {
                    // Not on its session branch: commits there may be reachable from nothing else.
                    let safe = match (&w.head, &target_tip) {
                        (Some(h), Some(tt)) => {
                            self.is_ancestor(h, tt)?
                                || self
                                    .ref_tip(&util::session_ref(&sid))?
                                    .map(|b| self.is_ancestor(h, &b))
                                    .transpose()?
                                    .unwrap_or(false)
                        }
                        (None, _) => true,
                        _ => false,
                    };
                    if !safe {
                        dirty = true;
                        reasons.push(format!(
                            "worktree {} is on {} instead of {}",
                            w.path.display(),
                            w.branch.as_deref().unwrap_or("a detached HEAD"),
                            util::session_branch(&sid)
                        ));
                    }
                }
            }
            let s = sessions.get_mut(&sid).expect("inserted");
            s.has_uncommitted_changes |= dirty;
            s.reasons.extend(reasons);
            s.worktree = Some(lw);
        }

        let mut orphan_dirs = Vec::new();
        if let Some(root) = worktrees_root {
            if let Ok(rd) = std::fs::read_dir(root) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if !p.is_dir() {
                        continue;
                    }
                    if !worktrees.iter().any(|w| util::same_path(&w.path, &p)) {
                        orphan_dirs.push(p);
                    }
                }
            }
            orphan_dirs.sort();
        }

        Ok(LeftoverScan {
            sessions: sessions.into_values().collect(),
            orphan_dirs,
            discarded,
            snapshots,
        })
    }
}
