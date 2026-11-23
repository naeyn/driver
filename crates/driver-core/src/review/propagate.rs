//! Accepted audit proposals reach git and the sessions already running.
//!
//! `proposal.decide` writes the accepted change into the user's checkout. With
//! `commit_accepted_proposals` (default on) the core then commits exactly those files on
//! the checkout's branch, as the user ([`commit_accepted`]), and brings every worktree
//! session that targets that branch up to date ([`propagate`]): an idle session's work is
//! captured and the branch merged in; a session mid-turn (or taken over, or with
//! background tasks running) is marked and updated when its turn ends
//! ([`drain_pending`]). A conflict changes nothing: the session's changeset is flagged
//! by the usual re-test, or, without one, an inbox notice says so.

use std::collections::HashMap;
use std::sync::Arc;

use driver_audit::skills as dskills;
use driver_proto::methods::ProposalCommit;
use driver_proto::{EventData, InboxKind, Mergeability, Session, SessionState, Timestamp, WorkspaceKind};

use crate::app::{App, ProjectCtx};
use crate::inbox;
use crate::review::{blocking, flow};
use crate::sessions::SessionEntry;
use crate::util;
use driver_git::BranchUpdate;

/// Title of the notice when an accepted proposal was applied but not committed. One
/// open notice per project: the files stay uncommitted, so later accepts skip too.
pub const NOT_COMMITTED_TITLE: &str = "Accepted proposal not committed";

/// kv key: the session's branch should take in its target once the session is idle.
/// Value: the target branch.
fn kv_pending(sid: &str) -> String {
    format!("baseupdate:{sid}")
}

// ---------------------------------------------------------------------- the commit

/// What to do with the files an accepted proposal wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitPlan {
    /// Off, or nothing was written (working-agreement proposals).
    Nothing,
    /// Commit the files on this branch.
    Commit { branch: String },
    /// Leave the files uncommitted; the reason goes to the inbox.
    Skip(String),
}

/// `a` and `b` name the same file or one contains the other (`/`-separated).
pub fn overlaps(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim_end_matches('/'), b.trim_end_matches('/'));
    a == b
        || a.strip_prefix(b).is_some_and(|r| r.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|r| r.starts_with('/'))
}

/// The commit decision. `current` is the checkout's branch (`None`: detached HEAD),
/// `targets` the branches open worktree sessions and changesets merge into (the
/// checkout's branch must be one of them, unless there are none), `changed` what the
/// proposal wrote, `dirty_before` the checkout's uncommitted paths before it did.
pub fn plan_commit(
    enabled: bool,
    current: Option<&str>,
    targets: &[String],
    changed: &[String],
    dirty_before: &[String],
) -> CommitPlan {
    if !enabled || changed.is_empty() {
        return CommitPlan::Nothing;
    }
    let Some(branch) = current else {
        return CommitPlan::Skip("the checkout is not on a branch (detached HEAD)".into());
    };
    if !targets.is_empty() && !targets.iter().any(|t| t == branch) {
        let mut t: Vec<&str> = targets.iter().map(|s| s.as_str()).collect();
        t.sort();
        t.dedup();
        return CommitPlan::Skip(format!(
            "the checkout is on {branch}, but sessions work against {}",
            t.join(", ")
        ));
    }
    let mut mixed: Vec<&str> = changed
        .iter()
        .filter(|c| dirty_before.iter().any(|d| overlaps(c, d)))
        .map(|s| s.as_str())
        .collect();
    if !mixed.is_empty() {
        mixed.sort();
        mixed.dedup();
        return CommitPlan::Skip(format!(
            "these files already had uncommitted changes of yours: {}",
            mixed.join(", ")
        ));
    }
    CommitPlan::Commit {
        branch: branch.to_string(),
    }
}

/// Branches the project's open work merges into: worktree sessions that are not
/// finished, and open changesets.
pub fn targets(app: &App, p: &ProjectCtx) -> Vec<String> {
    let mut v: Vec<String> = app
        .sessions_of(Some(&p.id))
        .into_iter()
        .map(|s| s.snapshot())
        .filter(|r| r.workspace.kind == WorkspaceKind::Worktree && !r.state.is_final())
        .filter_map(|r| r.workspace.base_branch)
        .collect();
    v.extend(
        flow::all(p)
            .into_iter()
            .filter(|c| !c.state.is_final())
            .map(|c| c.base_branch),
    );
    v.sort();
    v.dedup();
    v
}

/// The user's uncommitted paths in the checkout before a proposal is applied (`None`:
/// commits are off, or git could not tell; then nothing is committed). Files Driver
/// wrote itself and nobody changed since ([`drivers_own`]) are not the user's: they are
/// committed with the next accepted proposal that writes them.
pub fn dirty_before(p: &ProjectCtx) -> Option<Vec<String>> {
    if !p.settings().commit_accepted_proposals {
        return None;
    }
    match p.git.dirty_entries() {
        Ok(v) => {
            let mut applied = None;
            Some(
                v.into_iter()
                    .filter(|e| !drivers_own(p, e, &mut applied))
                    .map(|e| e.path)
                    .collect(),
            )
        }
        Err(e) => {
            tracing::warn!(project = %p.id, "git status before applying a proposal: {e}");
            None
        }
    }
}

/// kv key: the content hash of a file an accepted proposal wrote that was not committed
/// (and held no uncommitted work of the user's). The file stays Driver's own while it
/// still has exactly that content.
fn kv_owned(path: &str) -> String {
    format!("owned:{path}")
}

fn file_hash(p: &ProjectCtx, rel: &str) -> Option<String> {
    let bytes = std::fs::read(p.root.join(rel)).ok()?;
    Some(format!("fnv64:{:016x}", crate::project::fnv1a(&bytes)))
}

/// Slack between writing an accepted proposal's files and recording `proposal_applied`.
const APPLIED_SLACK_SECS: i64 = 2;

/// An uncommitted file Driver wrote itself and nobody changed since, so committing it
/// takes nothing of the user's:
/// - a file recorded by [`record_owned`] that still has the recorded content;
/// - a generated skill copy in `.claude/skills/<name>/` without hand edits (its marker
///   holds the hash it was written with);
/// - an untracked file an accepted proposal wrote before Driver recorded ownership, last
///   modified when that proposal was applied.
fn drivers_own(
    p: &ProjectCtx,
    e: &driver_git::StatusEntry,
    applied: &mut Option<HashMap<String, Timestamp>>,
) -> bool {
    if let Ok(Some(hash)) = p.store.kv_get(&kv_owned(&e.path)) {
        return file_hash(p, &e.path).as_deref() == Some(hash.as_str());
    }
    let copies = format!("{}/", dskills::CLAUDE_SKILLS_DIR);
    if let Some((name, _)) = e.path.strip_prefix(&copies).and_then(|r| r.split_once('/')) {
        let dest = p.root.join(dskills::CLAUDE_SKILLS_DIR).join(name);
        return matches!(
            dskills::dest_state(&dest),
            dskills::DestState::Generated { marker_hash, current_hash } if marker_hash == current_hash
        );
    }
    if !e.is_untracked() {
        return false;
    }
    let applied = applied.get_or_insert_with(|| last_applied(p));
    let Some(at) = applied.get(&e.path).and_then(|t| util::parse_ts(t)) else {
        return false;
    };
    let Ok(modified) = std::fs::metadata(p.root.join(&e.path)).and_then(|m| m.modified()) else {
        return false;
    };
    chrono::DateTime::<chrono::Utc>::from(modified) <= at + chrono::Duration::seconds(APPLIED_SLACK_SECS)
}

/// Each file accepted proposals wrote (their targets and the rendered `CLAUDE.md`),
/// with the time of the last such write.
fn last_applied(p: &ProjectCtx) -> HashMap<String, Timestamp> {
    let kinds = ["proposal_applied".to_string(), "instructions_rendered".to_string()];
    let mut out = HashMap::new();
    let mut after = None;
    loop {
        let Ok(page) = p.store.query(None, after, Some(1000), Some(&kinds)) else {
            break;
        };
        for ev in &page.events {
            match &ev.data {
                EventData::ProposalApplied { files, .. } => {
                    for f in files {
                        out.insert(f.clone(), ev.at.clone());
                    }
                }
                EventData::InstructionsRendered { target, changed: true, .. } => {
                    out.insert(target.clone(), ev.at.clone());
                }
                _ => {}
            }
        }
        match page.events.last() {
            Some(last) if page.more => after = Some(last.seq),
            _ => break,
        }
    }
    out
}

/// [`kv_owned`] value of a file that mixes the user's uncommitted work with Driver's:
/// the user's until it is committed.
const OWNED_BY_USER: &str = "user";

/// After an accepted proposal was not committed: remember the files it wrote that held
/// no uncommitted work of the user's, so the next accepted proposal commits them; the
/// ones that did stay the user's even though Driver wrote them last.
fn record_owned(p: &ProjectCtx, changed: &[String], user_dirty: &[String]) {
    for path in changed {
        if !p.root.join(path).is_file() {
            continue;
        }
        let value = if user_dirty.iter().any(|d| overlaps(path, d)) {
            Some(OWNED_BY_USER.to_string())
        } else {
            file_hash(p, path)
        };
        if let Some(v) = value {
            let _ = p.store.kv_set(&kv_owned(path), &v);
        }
    }
}

/// After an accepted proposal wrote `changed`: commit them if [`plan_commit`] says so.
/// Never fails the accept: problems become an inbox notice and `commit_skipped`.
/// Runs on a blocking thread, under the project's op lock.
pub fn commit_accepted(
    app: &App,
    p: &ProjectCtx,
    proposal_id: &str,
    title: &str,
    changed: &[String],
    dirty: Option<Vec<String>>,
) -> (Option<ProposalCommit>, Option<String>) {
    let Some(dirty) = dirty else {
        return (None, None);
    };
    let current = match p.git.current_branch() {
        Ok(b) => b,
        Err(e) => {
            let why = format!("git could not tell the branch: {}", e.to_rpc().message);
            record_owned(p, changed, &dirty);
            return skipped(app, p, title, why);
        }
    };
    let plan = plan_commit(
        p.settings().commit_accepted_proposals,
        current.as_deref(),
        &targets(app, p),
        changed,
        &dirty,
    );
    let branch = match plan {
        CommitPlan::Nothing => return (None, None),
        CommitPlan::Skip(why) => {
            record_owned(p, changed, &dirty);
            return skipped(app, p, title, why);
        }
        CommitPlan::Commit { branch } => branch,
    };
    let message = format!("Driver: apply proposal \"{}\"", util_title(title));
    match p.git.commit_paths(changed, &message) {
        Ok(Some(c)) => {
            for path in changed {
                let _ = p.store.kv_delete(&kv_owned(path));
            }
            let commit = ProposalCommit {
                commit: c.commit.to_string(),
                branch: c.branch,
                files: c.files,
            };
            tracing::info!(project = %p.id, proposal = proposal_id, commit = %commit.commit, branch = %branch, "accepted proposal committed");
            app.record(
                p,
                None,
                EventData::ProposalCommitted {
                    proposal_id: proposal_id.to_string(),
                    commit: commit.commit.clone(),
                    branch: commit.branch.clone(),
                    files: commit.files.clone(),
                },
            );
            (Some(commit), None)
        }
        // Ignored files only, or nothing differs from HEAD.
        Ok(None) => (None, None),
        Err(e) => {
            record_owned(p, changed, &dirty);
            skipped(app, p, title, format!("the commit failed: {}", e.to_rpc().message))
        }
    }
}

/// One line, no quotes that would break the commit subject.
fn util_title(title: &str) -> String {
    crate::util::one_line(title, 120).replace('"', "'")
}

fn skipped(
    app: &App,
    p: &ProjectCtx,
    title: &str,
    why: String,
) -> (Option<ProposalCommit>, Option<String>) {
    tracing::info!(project = %p.id, "accepted proposal not committed: {why}");
    let open = inbox::list(p, false)
        .into_iter()
        .any(|i| i.kind == InboxKind::Notice && i.title == NOT_COMMITTED_TITLE);
    if !open {
        inbox::notice(
            app,
            p,
            NOT_COMMITTED_TITLE,
            &format!(
                "\"{title}\" was applied to your checkout but not committed: {why}. Commit \
                 the files yourself; sessions in worktrees only see them once they are \
                 committed on their target branch."
            ),
        );
    }
    (None, Some(why))
}

// ---------------------------------------------------------------------- propagation

/// Whether a session's branch can take in `target` now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eligible {
    Now,
    /// Mid-turn, taken over, stopping or with background tasks: at the turn end.
    Later,
    Never,
}

/// `cs_final`: the session's changeset is merged or discarded.
pub fn eligibility(rec: &Session, target: &str, cs_final: bool) -> Eligible {
    if rec.workspace.kind != WorkspaceKind::Worktree
        || rec.workspace.base_branch.as_deref() != Some(target)
        || rec.state.is_final()
        || cs_final
    {
        return Eligible::Never;
    }
    if rec.state.is_busy()
        || rec.state == SessionState::TakenOver
        || rec.stopping
        || rec.background_tasks > 0
    {
        return Eligible::Later;
    }
    Eligible::Now
}

fn cs_final(p: &ProjectCtx, rec: &Session) -> bool {
    rec.changeset_id
        .as_ref()
        .and_then(|id| flow::get(p, id).ok())
        .is_some_and(|c| c.state.is_final())
}

/// After an accepted proposal was committed on `branch`: update the worktree sessions
/// targeting it, then re-test the open changesets. Spawned by `proposal.decide`.
pub fn spawn_propagation(app: &Arc<App>, p: &Arc<ProjectCtx>, branch: String) {
    let (app, p) = (app.clone(), p.clone());
    tokio::spawn(async move { propagate(&app, &p, &branch).await });
}

pub async fn propagate(app: &Arc<App>, p: &Arc<ProjectCtx>, branch: &str) {
    let _g = p.op_lock.lock().await;
    for s in app.sessions_of(Some(&p.id)) {
        let rec = s.snapshot();
        match eligibility(&rec, branch, cs_final(p, &rec)) {
            Eligible::Never => {}
            Eligible::Later => {
                if let Err(e) = p.store.kv_set(&kv_pending(s.id.as_str()), branch) {
                    tracing::warn!("session {}: cannot mark the branch update: {e}", s.id);
                }
            }
            Eligible::Now => update_one(app, p, &s, branch).await,
        }
    }
    flow::retest(app, p, branch, None).await;
}

/// A session's turn ended (or it went idle): take in a target update that waited for
/// it. Takes the project's op lock.
pub async fn drain_pending(app: &Arc<App>, s: &Arc<SessionEntry>) {
    let p = s.project.clone();
    let key = kv_pending(s.id.as_str());
    let _g = p.op_lock.lock().await;
    let Ok(Some(target)) = p.store.kv_get(&key) else {
        return;
    };
    let rec = s.snapshot();
    match eligibility(&rec, &target, cs_final(&p, &rec)) {
        Eligible::Later => return,
        Eligible::Never => {}
        Eligible::Now => update_one(app, &p, s, &target).await,
    }
    let _ = p.store.kv_delete(&key);
    if rec.changeset_id.is_some() {
        flow::retest(app, &p, &target, None).await;
    }
}

/// Capture the session's work, merge `target` into its branch, refresh its changeset.
/// The caller holds the op lock.
async fn update_one(app: &Arc<App>, p: &Arc<ProjectCtx>, s: &Arc<SessionEntry>, target: &str) {
    let rec = s.snapshot();
    let sid = s.id.to_string();
    let cap = flow::agent_work_message(p, rec.card_id.as_ref(), &rec.title, &sid);
    let msg = format!("Merge {target} into {} (accepted proposal)", crate::review::session_branch(&sid));
    let cs = rec.changeset_id.as_ref().and_then(|id| flow::get(p, id).ok());
    let (git, t, sid2) = (p.git.clone(), target.to_string(), sid.clone());
    let with_cs = cs.is_some();
    let res = blocking(move || {
        if !git.has_session_worktree(&sid2)? {
            return Ok(None);
        }
        git.capture_with(&sid2, &cap)?;
        let up = git.update_session_branch(&sid2, &t, &msg)?;
        let refresh = match &up {
            BranchUpdate::Updated(_) if with_cs => {
                let bd = git.session_changeset(&sid2, &t)?;
                let mc = git.check_mergeable(&bd.branch, &t)?;
                Some((bd, mc))
            }
            _ => None,
        };
        Ok(Some((up, refresh)))
    })
    .await;
    let (up, refresh) = match res {
        Ok(Some(x)) => x,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(session = %sid, "updating the branch from {target} failed: {e}");
            inbox_session_notice(
                app,
                p,
                &rec,
                &format!("{} was not updated", rec.title),
                &format!(
                    "Driver could not bring the session's branch up to date with {target} \
                     after an accepted proposal: {}",
                    e.to_rpc().message
                ),
            );
            return;
        }
    };
    match up {
        BranchUpdate::UpToDate => {}
        BranchUpdate::Updated(commit) => {
            tracing::info!(session = %sid, commit = %commit, "session branch updated from {target}");
            app.record(
                p,
                Some(&s.id),
                EventData::BranchUpdated {
                    target: target.to_string(),
                    commit: commit.to_string(),
                    reason: "accepted proposal".into(),
                },
            );
            if let (Some(mut cs), Some((bd, mc))) = (cs, refresh) {
                // The merge base moved; the review diff stays the session's own work.
                // No new revision: nothing the reviewer has to look at changed.
                cs.base_commit = bd.base;
                cs.head_commit = bd.head;
                cs.stats = bd.diff.stats;
                cs.mergeable = mc.mergeable;
                cs.needs_update = mc.mergeable == Mergeability::Conflicts;
                cs.conflicts = mc.conflicts;
                if let Err(e) = flow::save(app, p, &mut cs) {
                    tracing::warn!("cannot save {}: {e}", cs.id);
                }
            }
        }
        BranchUpdate::Conflicts(paths) => {
            // With a changeset the re-test flags it (needs update); without one, say so.
            if cs.is_none() {
                inbox_session_notice(
                    app,
                    p,
                    &rec,
                    &format!("{} was not updated", rec.title),
                    &format!(
                        "{target} does not merge cleanly into the session's branch \
                         (conflicting files: {}); the session was left as it was.",
                        paths.join(", ")
                    ),
                );
            }
        }
    }
}

fn inbox_session_notice(app: &App, p: &ProjectCtx, rec: &Session, title: &str, detail: &str) {
    let mut item = inbox::new_item(p, InboxKind::Notice, title);
    item.detail = detail.to_string();
    item.session_id = Some(rec.id.clone());
    item.card_id = rec.card_id.clone();
    inbox::add(app, p, item);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn overlap_is_path_aware() {
        assert!(overlaps("CLAUDE.md", "CLAUDE.md"));
        assert!(overlaps(".claude/skills/x", ".claude/skills/x/SKILL.md"));
        assert!(overlaps(".claude/skills/x/SKILL.md", ".claude/skills/x/"));
        assert!(!overlaps(".claude/skills/x", ".claude/skills/xy/SKILL.md"));
        assert!(!overlaps("CLAUDE.md", "CLAUDE.md.bak"));
    }

    #[test]
    fn plan_commits_on_the_target_branch_only() {
        let changed = s(&["CLAUDE.md", ".claude/skills/x"]);
        assert_eq!(plan_commit(false, Some("main"), &[], &changed, &[]), CommitPlan::Nothing);
        assert_eq!(plan_commit(true, Some("main"), &[], &[], &[]), CommitPlan::Nothing);
        assert_eq!(
            plan_commit(true, Some("main"), &[], &changed, &s(&["src/lib.rs"])),
            CommitPlan::Commit { branch: "main".into() }
        );
        assert_eq!(
            plan_commit(true, Some("main"), &s(&["dev", "main"]), &changed, &[]),
            CommitPlan::Commit { branch: "main".into() }
        );
        let CommitPlan::Skip(why) = plan_commit(true, Some("feature"), &s(&["main"]), &changed, &[]) else {
            panic!("expected a skip")
        };
        assert!(why.contains("feature") && why.contains("main"), "{why}");
        assert!(matches!(plan_commit(true, None, &[], &changed, &[]), CommitPlan::Skip(_)));
    }

    #[test]
    fn plan_skips_files_the_user_was_editing() {
        let changed = s(&["CLAUDE.md", ".claude/skills/x"]);
        let CommitPlan::Skip(why) =
            plan_commit(true, Some("main"), &[], &changed, &s(&["README.md", ".claude/skills/x/SKILL.md"]))
        else {
            panic!("expected a skip")
        };
        assert!(why.contains(".claude/skills/x") && !why.contains("README"), "{why}");
    }

    #[test]
    fn eligibility_waits_for_busy_sessions() {
        let mut rec: Session = serde_json::from_value(serde_json::json!({
            "id": "s1", "project_id": "p1", "title": "t", "backend": "claude",
            "preset": "implementer", "state": "idle",
            "workspace": {"kind": "worktree", "path": "/w", "base_branch": "main"},
            "created": "2026-01-01T00:00:00Z", "updated": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        assert_eq!(eligibility(&rec, "main", false), Eligible::Now);
        assert_eq!(eligibility(&rec, "dev", false), Eligible::Never);
        assert_eq!(eligibility(&rec, "main", true), Eligible::Never);
        rec.state = SessionState::Running;
        assert_eq!(eligibility(&rec, "main", false), Eligible::Later);
        rec.state = SessionState::TakenOver;
        assert_eq!(eligibility(&rec, "main", false), Eligible::Later);
        rec.state = SessionState::Idle;
        rec.background_tasks = 1;
        assert_eq!(eligibility(&rec, "main", false), Eligible::Later);
        rec.background_tasks = 0;
        rec.state = SessionState::Finished;
        assert_eq!(eligibility(&rec, "main", false), Eligible::Never);
        rec.state = SessionState::Idle;
        rec.workspace.kind = WorkspaceKind::Checkout;
        assert_eq!(eligibility(&rec, "main", false), Eligible::Never);
    }
}
