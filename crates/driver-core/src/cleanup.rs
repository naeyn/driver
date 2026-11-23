//! Startup reconciliation and retention.
//!
//! On open, the core compares what is on disk (session branches, worktrees, stray
//! directories under the project's worktree folder) with what it knows. Leftovers
//! without unique work are removed; leftovers with work go to the inbox, where the
//! user opens them as a review, keeps them, or deletes them. Nothing with work in it
//! is deleted without that explicit action.

use std::path::PathBuf;
use std::sync::Arc;

use driver_proto::methods::InboxResolveParams;
use driver_proto::{
    InboxAction, InboxItem, InboxItemId, InboxKind, InboxState, Leftover, SessionId,
};

use crate::app::{App, ProjectCtx, RETENTION};
use crate::error::{CoreError, CoreResult};
use crate::inbox;
use crate::permissions;
use crate::review::{blocking, flow, SessionLeftover};
use crate::sessions;
use crate::util;

const KEEP: &str = "keep";

/// Whether the user chose "keep" for this leftover before.
fn kept(p: &ProjectCtx, worktree: &Option<String>, branch: &Option<String>) -> bool {
    inbox::list(p, true).iter().any(|i| {
        i.kind == InboxKind::Leftover
            && i.state == InboxState::Resolved
            && i.resolution.as_deref() == Some(KEEP)
            && i.leftover
                .as_ref()
                .is_some_and(|l| &l.worktree == worktree && &l.branch == branch)
    })
}

/// Compare disk with the store after (re)opening a project.
pub async fn reconcile(app: &Arc<App>, p: &Arc<ProjectCtx>) -> CoreResult<()> {
    let git = p.git.clone();
    let root = app.paths.worktrees_dir(&p.id);
    let scan = blocking(move || {
        if !git.has_commits()? {
            return Ok(None);
        }
        let Some(target) = git.current_branch()? else {
            return Ok(None);
        };
        let scan = git.scan_leftovers(&target, &root)?;
        Ok(Some((target, scan)))
    })
    .await?;
    let Some((target, scan)) = scan else {
        return Ok(());
    };
    // A worktree that is not on its session branch is named by its directory, which is
    // the session id's short form (`paths::short_session_dir`): map it back.
    let known: Vec<String> = app
        .sessions_of(Some(&p.id))
        .iter()
        .map(|s| s.id.as_str().to_string())
        .collect();
    for mut l in scan.sessions {
        if !known.contains(&l.session_id) {
            if let Some(full) = known
                .iter()
                .find(|k| crate::paths::short_session_dir(k) == l.session_id)
            {
                l.session_id = full.clone();
            }
        }
        if sessions::in_use(app, p, &l.session_id) {
            continue;
        }
        if l.is_harmless() {
            let git = p.git.clone();
            let (sid, t) = (l.session_id.clone(), target.clone());
            match blocking(move || git.remove_session(&sid, &t, false)).await {
                Ok(()) => tracing::info!(
                    "removed leftover of session {} (nothing unmerged)",
                    l.session_id
                ),
                Err(e) => tracing::warn!("cannot remove leftover of session {}: {e}", l.session_id),
            }
            continue;
        }
        add_leftover_item(app, p, &l);
    }
    for dir in scan.orphan_dirs {
        let git = p.git.clone();
        let d = dir.clone();
        if blocking(move || git.remove_orphan_dir(&d, false))
            .await
            .is_ok()
        {
            continue; // was empty
        }
        let worktree = Some(util::slash(&dir));
        if kept(p, &worktree, &None) {
            continue;
        }
        let mut item = inbox::new_item(
            p,
            InboxKind::Leftover,
            "Unknown folder in the worktree area",
        );
        item.detail = format!(
            "{} is not a git worktree any more but still has files in it.",
            util::slash(&dir)
        );
        item.leftover = Some(Leftover {
            worktree,
            branch: None,
            dirty: true,
            unmerged_commits: 0,
        });
        item.actions = vec![InboxAction::Keep, InboxAction::Delete];
        inbox::add(app, p, item);
    }
    prune_session_dirs(app, p);
    Ok(())
}

/// Remove the generated per-session files (MCP config, CLI settings) of sessions that
/// cannot start again: finished, or no longer known.
fn prune_session_dirs(app: &App, p: &ProjectCtx) {
    let dir = app.paths.project_dir(&p.id).join("sessions");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for e in entries.flatten() {
        let sid = SessionId::new(e.file_name().to_string_lossy().to_string());
        let alive = app
            .session(&sid)
            .is_ok_and(|s| s.snapshot().state != driver_proto::SessionState::Finished);
        if !alive {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Put a session's leftover (branch/worktree with work) in the inbox, unless the user
/// chose to keep it before or an open item for it exists.
fn add_leftover_item(app: &Arc<App>, p: &Arc<ProjectCtx>, l: &SessionLeftover) {
    let worktree = l.worktree.as_ref().map(|w| util::slash(&w.path));
    let branch = l.branch.as_ref().map(|b| {
        b.refname
            .strip_prefix("refs/heads/")
            .unwrap_or(&b.refname)
            .to_string()
    });
    if kept(p, &worktree, &branch) {
        return;
    }
    let sid = SessionId::new(l.session_id.clone());
    let open = inbox::list(p, false).iter().any(|i| {
        i.kind == InboxKind::Leftover
            && i.state != InboxState::Resolved
            && i.session_id.as_ref() == Some(&sid)
    });
    if open {
        return;
    }
    let known = app.session(&sid).ok().map(|s| s.snapshot());
    let title = match &known {
        Some(s) => format!("Unreviewed work left by \"{}\"", s.title),
        None => format!("Unreviewed work left by session {}", l.session_id),
    };
    let mut item = inbox::new_item(p, InboxKind::Leftover, &title);
    item.detail = if l.reasons.is_empty() {
        "The branch has work that is not merged.".into()
    } else {
        l.reasons.join("; ")
    };
    item.session_id = Some(sid);
    item.card_id = known.and_then(|s| s.card_id);
    item.leftover = Some(Leftover {
        worktree,
        branch,
        dirty: l.has_uncommitted_changes,
        unmerged_commits: l.branch.as_ref().map(|b| b.ahead).unwrap_or(0),
    });
    item.actions = vec![
        InboxAction::OpenAsReview,
        InboxAction::Keep,
        InboxAction::Delete,
    ];
    inbox::add(app, p, item);
}

/// A session ended without a changeset: remove its worktree and branch now. When git
/// refuses (work that is not in a changeset, e.g. commits whose net diff is empty), the
/// leftover goes to the inbox right away instead of waiting for the next start.
pub async fn release_session(app: &Arc<App>, p: &Arc<ProjectCtx>, sid: &SessionId, target: &str) {
    let git = p.git.clone();
    let (s, t) = (sid.to_string(), target.to_string());
    let refused = match blocking(move || git.remove_session(&s, &t, false)).await {
        Ok(()) => return,
        Err(e) => e,
    };
    tracing::info!("session {sid} keeps its worktree: {refused}");
    let git = p.git.clone();
    let root = app.paths.worktrees_dir(&p.id);
    let t = target.to_string();
    match blocking(move || git.scan_leftovers(&t, &root)).await {
        Ok(scan) => {
            if let Some(l) = scan.sessions.iter().find(|l| l.session_id == sid.as_str()) {
                add_leftover_item(app, p, l);
            }
        }
        Err(e) => tracing::warn!("cannot scan the leftovers of session {sid}: {e}"),
    }
}

/// Delete discard refs and checkout snapshots past the retention period.
pub async fn prune(app: &Arc<App>, p: &Arc<ProjectCtx>) {
    // Oversized gateway results of sessions that are over (sessions are recovered
    // before the first prune).
    crate::gateway::prune_spill(app, p);
    let git = p.git.clone();
    match blocking(move || git.prune(RETENTION)).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("pruned {n} expired refs in {}", p.id),
        Err(e) => tracing::warn!("pruning {} failed: {e}", p.id),
    }
}

fn find_item(app: &App, id: &InboxItemId) -> CoreResult<(Arc<ProjectCtx>, InboxItem)> {
    for p in app.open_projects() {
        if let Ok(i) = inbox::get(&p, id) {
            return Ok((p, i));
        }
    }
    Err(CoreError::not_found(format!("inbox item {id}")))
}

/// `inbox.resolve`: run the chosen action, then mark the item resolved.
pub async fn resolve(app: &Arc<App>, params: InboxResolveParams) -> CoreResult<InboxItem> {
    let (p, item) = find_item(app, &params.item_id)?;
    if item.state == InboxState::Resolved {
        return Ok(item);
    }
    if !item.actions.contains(&params.action) {
        return Err(CoreError::invalid_params(format!(
            "{:?} is not an action of this item (allowed: {:?})",
            params.action, item.actions
        )));
    }
    let mut item = item;
    let resolution = match (item.kind, params.action) {
        (InboxKind::PermissionRequest, InboxAction::Dismiss) => {
            if let Some(id) = &item.permission_request_id {
                permissions::dismiss(app, &p, id);
            }
            "dismissed"
        }
        (InboxKind::Question, InboxAction::Dismiss) => {
            // Skip: the agent is told the user declined to answer.
            if let Some(q) = &item.question {
                crate::questions::dismiss(app, &p, &q.id);
            }
            "skipped"
        }
        (InboxKind::Leftover, InboxAction::Delete) => {
            delete_leftover(&p, &item).await?;
            "deleted"
        }
        (InboxKind::Leftover, InboxAction::OpenAsReview) => {
            let sid = item
                .session_id
                .clone()
                .ok_or_else(|| CoreError::invalid_state("no branch to review"))?;
            let cs = flow::open_leftover(app, &p, sid.as_str()).await?;
            item.changeset_id = Some(cs.id);
            "opened as review"
        }
        (InboxKind::SessionFailed, InboxAction::Resume) => {
            let sid = item
                .session_id
                .clone()
                .ok_or_else(|| CoreError::invalid_state("no session"))?;
            let s = app.session(&sid)?;
            sessions::resume(app, &s, None).await?;
            "resumed"
        }
        (InboxKind::NeedsUpdate, InboxAction::Resume) => {
            let cid = item
                .changeset_id
                .clone()
                .ok_or_else(|| CoreError::invalid_state("no changeset"))?;
            flow::resolve_conflicts(
                app,
                driver_proto::methods::ReviewResolveConflictsParams {
                    changeset_id: cid,
                    note: None,
                },
            )
            .await?;
            "sent to the session to resolve"
        }
        (InboxKind::Hint, InboxAction::StartAudit) => {
            let hint = item.hint.as_ref().map(|h| h.id.clone());
            crate::audit::start(
                app,
                driver_proto::methods::AuditStartParams {
                    project_id: p.id.clone(),
                    reference_repo: None,
                    reference_label: None,
                    hint_id: hint,
                    backend: None,
                    model: None,
                },
            )
            .await?;
            "audit started"
        }
        (InboxKind::Proposal, a @ (InboxAction::Accept | InboxAction::Reject)) => {
            let id = item
                .proposal
                .as_ref()
                .map(|x| x.id.clone())
                .ok_or_else(|| CoreError::invalid_state("no proposal"))?;
            let accept = a == InboxAction::Accept;
            crate::audit::decide(
                app,
                driver_proto::methods::ProposalDecideParams {
                    project_id: p.id.clone(),
                    proposal_id: id,
                    decision: if accept {
                        driver_proto::methods::ProposalVerdict::Accept
                    } else {
                        driver_proto::methods::ProposalVerdict::Reject
                    },
                    content: None,
                    note: None,
                },
            )
            .await?;
            if accept {
                "accepted"
            } else {
                "rejected"
            }
        }
        (InboxKind::McpApproval, a @ (InboxAction::Accept | InboxAction::Reject)) => {
            let r = item
                .mcp
                .clone()
                .ok_or_else(|| CoreError::invalid_state("no MCP server"))?;
            if a == InboxAction::Accept {
                // The definition the user saw (fingerprint), not a later one.
                crate::connections::approve(
                    app,
                    driver_proto::McpApproveParams {
                        project_id: p.id.clone(),
                        name: r.name,
                        fingerprint: Some(r.fingerprint),
                    },
                )?;
                "approved"
            } else {
                let removed = crate::connections::remove(
                    app,
                    driver_proto::McpRef {
                        project_id: p.id.clone(),
                        name: r.name,
                        scope: Some(driver_proto::McpScope::Project),
                    },
                );
                match removed {
                    Ok(_) => "rejected",
                    Err(e) if e.code() == Some(driver_proto::ErrorCode::NotFound) => "rejected",
                    Err(e) => return Err(e),
                }
            }
        }
        (InboxKind::TokenGate, InboxAction::Continue) => {
            let sid = item
                .session_id
                .clone()
                .ok_or_else(|| CoreError::invalid_state("no session"))?;
            crate::audit::continue_session(app, &sid).await?;
            "continued"
        }
        (InboxKind::TokenGate, InboxAction::Stop) => {
            let sid = item
                .session_id
                .clone()
                .ok_or_else(|| CoreError::invalid_state("no session"))?;
            let s = app.session(&sid)?;
            sessions::stop(app, &s, driver_proto::board::CardState::Ready).await?;
            "stopped"
        }
        (_, InboxAction::Keep) => KEEP,
        (_, InboxAction::Dismiss) => "dismissed",
        (k, a) => {
            return Err(CoreError::invalid_params(format!(
                "{a:?} does not apply to {k:?} items"
            )))
        }
    };
    // The action may already have resolved the item (e.g. resume).
    let current = inbox::get(&p, &item.id).unwrap_or(item.clone());
    if current.state == InboxState::Resolved {
        return Ok(current);
    }
    item.state = current.state;
    Ok(inbox::mark_resolved(app, &p, item, resolution))
}

async fn delete_leftover(p: &Arc<ProjectCtx>, item: &InboxItem) -> CoreResult<()> {
    let git = p.git.clone();
    let sid = item.session_id.clone();
    let dir = item
        .leftover
        .as_ref()
        .and_then(|l| l.worktree.clone())
        .map(PathBuf::from);
    blocking(move || {
        match sid {
            Some(sid) => {
                let target = git.current_branch()?.unwrap_or_else(|| "HEAD".into());
                git.remove_session(sid.as_str(), &target, true)?;
                let _ = git.delete_snapshots(sid.as_str());
                if let Some(d) = dir.filter(|d| d.exists()) {
                    let _ = git.remove_orphan_dir(&d, true);
                }
            }
            None => {
                if let Some(d) = dir {
                    git.remove_orphan_dir(&d, true)?;
                }
            }
        }
        Ok(())
    })
    .await
}
