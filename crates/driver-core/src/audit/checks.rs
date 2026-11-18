//! Project checks (`.driver/checks/`): run when a changeset enters review and on each
//! new revision, and on demand (`check.run`). Results land in `check_run` events (the
//! audit's input), on the changeset (`audit_checks`, `checks_revision`) and in a
//! `checks.updated` notification.
//!
//! Checks are the user's scripts; agents can only propose them. The scripts are taken
//! from the user's checkout and run in the session's worktree (or the checkout for
//! `check.run` without a changeset), never while the core holds the project's
//! operation lock.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use driver_audit::checks::{discover_checks, run_checks, RunOptions, CHECKS_DIR};
use driver_proto::audit::CheckResult;
use driver_proto::methods::{
    CheckEntry, CheckListResult, CheckRunParams, CheckRunResult, ProjectRef,
};
use driver_proto::notifications::{ChangesetUpdated, ChecksUpdated, ChecksUpdatedParams};
use driver_proto::{Changeset, ChangesetId, EventData, Timestamp};
use serde::{Deserialize, Serialize};

use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::review::{blocking, flow};
use crate::store::kind;
use crate::util;

/// Project kv: the last `check.run` on the user's checkout.
const KV_LAST: &str = "audit.checks_last";

#[derive(Default, Serialize, Deserialize)]
struct LastRun {
    results: Vec<CheckResult>,
    at: Timestamp,
}

/// Changed files of a changeset's branch against its base (repository-relative).
fn changed_files(p: &ProjectCtx, cs: &Changeset) -> (Option<Vec<String>>, Option<String>, Option<String>) {
    match p.git.branch_changeset(&cs.branch, &cs.base_branch) {
        Ok(d) => {
            let files: Vec<String> = d
                .diff
                .files
                .iter()
                .filter_map(|f| f.new_path.clone().or_else(|| f.old_path.clone()))
                .collect();
            (Some(files), Some(d.base), Some(d.head))
        }
        Err(e) => {
            tracing::warn!(changeset = %cs.id, "checks: no diff, running every check: {e}");
            (None, None, None)
        }
    }
}

/// Run the user's checks in `ws` (blocking). The scripts and `checks.toml` always come
/// from the user's checkout, never from the worktree: an agent that changes
/// `.driver/checks/` on its branch does not change what grades its work.
fn run_in(
    p: &ProjectCtx,
    ws: &Path,
    changed: Option<&[String]>,
    base: Option<&str>,
    head: Option<&str>,
) -> Vec<CheckResult> {
    let settings = p.settings().audit;
    let d = discover_checks(&p.root, settings.check_timeout_secs);
    for pr in &d.problems {
        tracing::warn!(project = %p.id, "checks: {pr}");
    }
    if d.checks.is_empty() {
        return Vec::new();
    }
    let mut opts = RunOptions::new(ws, &settings);
    opts.changed_files = changed;
    opts.base = base;
    opts.head = head;
    run_checks(&d.checks, &opts)
}

fn record_runs(app: &App, p: &ProjectCtx, cs: Option<&Changeset>, results: &[CheckResult]) {
    for r in results {
        app.record(
            p,
            cs.and_then(|c| c.session_id.as_ref()),
            EventData::CheckRun {
                changeset_id: cs.map(|c| c.id.clone()),
                revision: cs.map(|c| c.revision),
                check: r.file.clone(),
                name: r.name.clone(),
                rule: r.rule.clone(),
                status: r.status,
                exit_code: r.exit_code,
                duration_ms: r.duration_ms,
                message: r.message.clone(),
            },
        );
    }
}

fn publish_checks(
    app: &App,
    p: &ProjectCtx,
    cs: Option<&Changeset>,
    running: bool,
    results: Option<Vec<CheckResult>>,
) {
    app.bus.publish::<ChecksUpdated>(
        Some(&p.id),
        cs.and_then(|c| c.session_id.as_ref()),
        &ChecksUpdatedParams {
            project_id: p.id.clone(),
            changeset_id: cs.map(|c| c.id.clone()),
            revision: cs.map(|c| c.revision),
            running,
            results,
        },
    );
}

fn put_changeset(app: &App, p: &ProjectCtx, cs: &mut Changeset) -> CoreResult<()> {
    cs.updated = util::now();
    p.store.put(kind::CHANGESET, cs.id.as_str(), cs)?;
    app.bus
        .publish::<ChangesetUpdated>(Some(&p.id), cs.session_id.as_ref(), cs);
    Ok(())
}

/// The user's checkout has checks (see [`run_in`]).
fn has_checks(root: &Path) -> bool {
    root.join(CHECKS_DIR).is_dir()
}

/// Run the checks of a changeset's current revision in the background, unless they
/// already ran (or run) for it. Callers may hold the operation lock: this only spawns.
pub fn schedule_checks(app: &Arc<App>, p: &Arc<ProjectCtx>, id: &ChangesetId) {
    let (app, p, id) = (app.clone(), p.clone(), id.clone());
    tokio::spawn(async move {
        if let Err(e) = run_for_changeset(&app, &p, &id, false).await {
            tracing::warn!(changeset = %id, "checks failed to run: {e}");
        }
    });
}

/// Run the checks of a changeset. `force`: also when they ran for this revision.
/// Returns `None` when nothing ran (no worktree, no checks, final, already done).
async fn run_for_changeset(
    app: &Arc<App>,
    p: &Arc<ProjectCtx>,
    id: &ChangesetId,
    force: bool,
) -> CoreResult<Option<Changeset>> {
    let (ws, revision) = {
        let _g = p.op_lock.lock().await;
        let mut cs = flow::get(p, id)?;
        let Some(ws) = cs.worktree.clone().map(PathBuf::from) else {
            return Ok(None);
        };
        if cs.state.is_final()
            || cs.checks_running
            || (!force && cs.checks_revision == Some(cs.revision))
            || !has_checks(&p.root)
        {
            return Ok(None);
        }
        cs.checks_running = true;
        put_changeset(app, p, &mut cs)?;
        publish_checks(app, p, Some(&cs), true, None);
        (ws, cs.revision)
    };
    let p2 = p.clone();
    let id2 = id.clone();
    let results = blocking(move || {
        let cs = flow::get(&p2, &id2)?;
        let (changed, base, head) = changed_files(&p2, &cs);
        Ok(run_in(
            &p2,
            &ws,
            changed.as_deref(),
            base.as_deref(),
            head.as_deref(),
        ))
    })
    .await;
    let _g = p.op_lock.lock().await;
    let mut cs = flow::get(p, id)?;
    cs.checks_running = false;
    let results = match results {
        Ok(r) => r,
        Err(e) => {
            put_changeset(app, p, &mut cs)?;
            publish_checks(app, p, Some(&cs), false, None);
            return Err(e);
        }
    };
    let current = cs.revision == revision;
    if current {
        cs.audit_checks = Some(results.clone());
        cs.checks_revision = Some(revision);
    }
    put_changeset(app, p, &mut cs)?;
    let mut at_run = cs.clone();
    at_run.revision = revision;
    record_runs(app, p, Some(&at_run), &results);
    publish_checks(app, p, Some(&at_run), false, Some(results));
    if !current && !cs.state.is_final() {
        // A new revision arrived while the checks ran: run them for it.
        schedule_checks(app, p, id);
    }
    Ok(Some(cs))
}

/// `check.run`: the checks on a changeset's worktree, or on the user's checkout.
pub async fn run(app: &Arc<App>, params: CheckRunParams) -> CoreResult<CheckRunResult> {
    let p = app.project(&params.project_id)?;
    match params.changeset_id {
        Some(id) => {
            let cs = flow::get(&p, &id)?;
            if cs.worktree.is_none() {
                return Err(CoreError::invalid_state(format!(
                    "changeset {id} has no worktree (it is {})",
                    cs.state.as_str()
                )));
            }
            if cs.checks_running {
                return Err(CoreError::invalid_state(format!(
                    "the checks of {id} are running"
                )));
            }
            let cs = run_for_changeset(app, &p, &id, true)
                .await?
                .unwrap_or(cs);
            let results = if cs.checks_revision == Some(cs.revision) {
                cs.audit_checks.clone().unwrap_or_default()
            } else {
                Vec::new()
            };
            Ok(CheckRunResult {
                results,
                changeset_id: Some(id),
                revision: Some(cs.revision),
            })
        }
        None => {
            publish_checks(app, &p, None, true, None);
            let p2 = p.clone();
            let results = blocking(move || Ok(run_in(&p2, &p2.root.clone(), None, None, None))).await;
            let results = match results {
                Ok(r) => r,
                Err(e) => {
                    publish_checks(app, &p, None, false, None);
                    return Err(e);
                }
            };
            let last = LastRun {
                results: results.clone(),
                at: util::now(),
            };
            if let Ok(s) = serde_json::to_string(&last) {
                let _ = p.store.kv_set(KV_LAST, &s);
            }
            record_runs(app, &p, None, &results);
            publish_checks(app, &p, None, false, Some(results.clone()));
            Ok(CheckRunResult {
                results,
                changeset_id: None,
                revision: None,
            })
        }
    }
}

/// `check.list`: the checks in the user's checkout with their scripts and the last
/// result (from any changeset or `check.run`).
pub async fn list(app: &Arc<App>, r: ProjectRef) -> CoreResult<CheckListResult> {
    let p = app.project(&r.project_id)?;
    blocking(move || {
        let settings = p.settings().audit;
        let d = discover_checks(&p.root, settings.check_timeout_secs);
        // Latest result per check file: the newest of the changesets and check.run.
        let mut last: Vec<(Timestamp, CheckResult)> = Vec::new();
        for cs in flow::all(&p) {
            for r in cs.audit_checks.iter().flatten() {
                last.push((cs.updated.clone(), r.clone()));
            }
        }
        if let Some(l) = super::kv_json::<LastRun>(&p, KV_LAST) {
            for r in l.results {
                last.push((l.at.clone(), r));
            }
        }
        last.sort_by(|a, b| a.0.cmp(&b.0));
        let checks = d
            .checks
            .iter()
            .map(|c| {
                let script = std::fs::read_to_string(&c.path).unwrap_or_default();
                let found = last.iter().rev().find(|(_, r)| r.file == c.info.file);
                CheckEntry {
                    info: c.info.clone(),
                    script,
                    last: found.map(|(_, r)| r.clone()),
                    last_run: found.map(|(at, _)| at.clone()),
                }
            })
            .collect();
        Ok(CheckListResult {
            checks,
            problems: d.problems,
        })
    })
    .await
}
