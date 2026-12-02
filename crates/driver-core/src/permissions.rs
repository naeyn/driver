//! Permission routing. Every tool call the backend's own rules do not settle reaches
//! the core (Claude: through `mcp-bridge` as `bridge.permission`; in-band backends
//! through [`crate::adapter::AdapterEvent::PermissionAsked`]). The core decides with
//! the compiled working agreement plus the session's "always allow" rules; when the
//! verdict is `ask` it creates a [`PermissionRequest`] (with a diff preview for
//! edit tools), adds an inbox item, notifies clients and waits until
//! `permission.answer`, a cancellation or the end of the session.
//!
//! Questions to the user that arrive the same way (`AskUserQuestion`, `ExitPlanMode`)
//! are handed to [`crate::questions`] before any rule is looked at.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use driver_proto::methods::{
    BridgeCancelParams, BridgePermissionParams, BridgePermissionResult, PermissionAnswerParams,
};
use driver_proto::notifications::{PermissionRequested, PermissionResolved};
use driver_proto::{
    Behavior, DecidedBy, EventData, InboxKind, PermissionDecision, PermissionRequest,
    PermissionRequestId, PermissionState, Preset, RuleAction, RuleSource, Session, SessionId,
    SessionState,
};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::agreement::{self, DecideCtx};
use crate::app::{App, ProjectCtx};
use crate::diffutil;
use crate::error::{CoreError, CoreResult};
use crate::inbox;
use crate::review::blocking;
use crate::sessions::SessionEntry;
use crate::store::kind;
use crate::util;

struct Waiter {
    session: SessionId,
    tool_use_id: Option<String>,
    tx: oneshot::Sender<PermissionDecision>,
}

/// Open requests that someone is waiting on.
#[derive(Default)]
pub struct Broker {
    waiters: Mutex<HashMap<PermissionRequestId, Waiter>>,
}

impl Broker {
    fn take(&self, id: &PermissionRequestId) -> Option<Waiter> {
        self.waiters.lock().unwrap().remove(id)
    }

    fn ids_where(&self, f: impl Fn(&Waiter) -> bool) -> Vec<PermissionRequestId> {
        self.waiters
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, w)| f(w))
            .map(|(k, _)| k.clone())
            .collect()
    }
}

fn deny(message: impl Into<String>) -> BridgePermissionResult {
    BridgePermissionResult {
        behavior: Behavior::Deny,
        message: Some(message.into()),
        updated_input: None,
    }
}

/// `bridge.permission`.
pub async fn on_bridge(app: &Arc<App>, p: BridgePermissionParams) -> BridgePermissionResult {
    let Ok(s) = app.session(&p.session_id) else {
        return deny(format!(
            "Agentic Driver does not know session {}; tool call denied.",
            p.session_id
        ));
    };
    let d = request(app, &s, &p.tool_name, p.input.clone(), p.tool_use_id).await;
    BridgePermissionResult {
        behavior: d.behavior,
        message: d.message,
        updated_input: if d.behavior == Behavior::Allow {
            Some(d.updated_input.unwrap_or(p.input))
        } else {
            None
        },
    }
}

/// Decide a tool call of session `s`, asking the user if needed. Never fails: errors
/// deny.
pub async fn request(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    tool: &str,
    input: Value,
    tool_use_id: Option<String>,
) -> PermissionDecision {
    let proj = s.project.clone();
    let rec = s.snapshot();
    if rec.state.is_final() || rec.state == SessionState::TakenOver || app.is_shutting_down() {
        return PermissionDecision {
            behavior: Behavior::Deny,
            decided_by: DecidedBy::Rule,
            message: Some(format!(
                "The session is {}; tool call denied.",
                rec.state.as_str()
            )),
            rule: None,
            updated_input: None,
        };
    }
    // Questions to the user (`AskUserQuestion`, plan approval) are not permissions: no
    // rule, session rule or classifier answers them.
    if crate::questions::is_question_tool(tool) {
        return crate::questions::ask(app, s, tool, input, tool_use_id).await;
    }
    app.check_agreement(&proj);
    let workspace = PathBuf::from(&rec.workspace.path);
    let compiled = s.compiled();
    let rules = s.session_rules();
    let verdict = {
        let ctx = DecideCtx {
            workspace: &workspace,
            project_root: &proj.root,
            appdata: &app.paths.root,
        };
        agreement::decide(&compiled, &rules, &ctx, tool, &input)
    };
    // The session may read its own spilled gateway results (outside the workspace,
    // so otherwise asked).
    let verdict = match &verdict.abs_path {
        Some(path)
            if verdict.action == RuleAction::Ask
                && agreement::is_read_tool(tool)
                && crate::gateway::is_spill_file(app, &proj, s.id.as_str(), path) =>
        {
            agreement::Verdict {
                action: RuleAction::Allow,
                reason: "the session's own oversized tool result".into(),
                ..verdict
            }
        }
        _ => verdict,
    };
    let summary = agreement::summarize_call(tool, &input, verdict.path.as_deref());
    match verdict.action {
        RuleAction::Allow | RuleAction::Deny => {
            let allow = verdict.action == RuleAction::Allow;
            // Quick chats take no checkout snapshots (spec: no changeset, nothing to review).
            if allow
                && rec.preset == Preset::Pair
                && !rec.tool_scope.is_quick()
                && agreement::is_edit_tool(tool)
            {
                pair_snapshot(&proj, &s.id).await;
            }
            let d = PermissionDecision {
                behavior: if allow {
                    Behavior::Allow
                } else {
                    Behavior::Deny
                },
                decided_by: DecidedBy::Rule,
                message: (!allow).then(|| {
                    format!(
                        "Denied by the project's working agreement: {}",
                        verdict.reason
                    )
                }),
                rule: verdict.rule.clone(),
                updated_input: None,
            };
            app.record(
                &proj,
                Some(&s.id),
                EventData::PermissionDecided {
                    request_id: PermissionRequestId::new(util::short_id("perm")),
                    tool_name: tool.to_string(),
                    summary,
                    decision: d.clone(),
                },
            );
            d
        }
        RuleAction::Ask => ask_user(app, s, &rec, tool, input, tool_use_id, verdict, summary).await,
    }
}

/// Ask the user whether `tool` may run with `input`, whatever the rules say: the
/// project manager's `manage.start` when the project's `[manager] dispatch` is
/// `confirm`. `summary` is the request's one line, `reason` says why it is asked.
pub async fn confirm(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    tool: &str,
    input: Value,
    tool_use_id: Option<String>,
    summary: String,
    reason: &str,
) -> PermissionDecision {
    let rec = s.snapshot();
    if rec.state.is_final() || rec.state == SessionState::TakenOver || app.is_shutting_down() {
        return PermissionDecision {
            behavior: Behavior::Deny,
            decided_by: DecidedBy::Rule,
            message: Some(format!("The session is {}; tool call denied.", rec.state.as_str())),
            rule: None,
            updated_input: None,
        };
    }
    let verdict = agreement::Verdict {
        action: RuleAction::Ask,
        rule: None,
        path: None,
        abs_path: None,
        reason: reason.to_string(),
    };
    ask_user(app, s, &rec, tool, input, tool_use_id, verdict, summary).await
}

/// Put a permission request to the user (inbox item, `waiting_permission`) and wait
/// for the answer.
#[allow(clippy::too_many_arguments)]
async fn ask_user(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    rec: &Session,
    tool: &str,
    input: Value,
    tool_use_id: Option<String>,
    verdict: agreement::Verdict,
    summary: String,
) -> PermissionDecision {
    let proj = s.project.clone();
    let current = verdict
        .abs_path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok());
    let preview = if agreement::is_edit_tool(tool) {
        diffutil::tool_preview(
            tool,
            &input,
            verdict.path.as_deref().unwrap_or("file"),
            current.as_deref(),
        )
    } else {
        None
    };
    let req = PermissionRequest {
        id: PermissionRequestId::new(util::short_id("perm")),
        project_id: proj.id.clone(),
        session_id: s.id.clone(),
        card_id: rec.card_id.clone(),
        tool_name: tool.to_string(),
        tool_use_id: tool_use_id.clone(),
        suggestions: agreement::suggestions(tool, &input, verdict.path.as_deref()),
        input,
        summary: summary.clone(),
        path: verdict.path.clone(),
        preview,
        matched_rule: verdict.rule.clone(),
        state: PermissionState::Pending,
        decision: None,
        created: util::now(),
        resolved: None,
    };
    let (tx, rx) = oneshot::channel();
    app.broker.waiters.lock().unwrap().insert(
        req.id.clone(),
        Waiter {
            session: s.id.clone(),
            tool_use_id,
            tx,
        },
    );
    if let Err(e) = proj.store.put(kind::PERMISSION, req.id.as_str(), &req) {
        app.broker.take(&req.id);
        return PermissionDecision {
            behavior: Behavior::Deny,
            decided_by: DecidedBy::Rule,
            message: Some(format!("Agentic Driver could not record the request: {e}")),
            rule: None,
            updated_input: None,
        };
    }
    app.record(
        &proj,
        Some(&s.id),
        EventData::PermissionRequested {
            request_id: req.id.clone(),
            tool_name: tool.to_string(),
            summary: summary.clone(),
        },
    );
    app.bus
        .publish::<PermissionRequested>(Some(&proj.id), Some(&s.id), &req);
    let mut item = inbox::new_item(
        &proj,
        InboxKind::PermissionRequest,
        &format!("Allow {summary}?"),
    );
    item.detail = format!("{} ({})", crate::sessions::label(rec), verdict.reason);
    item.session_id = Some(s.id.clone());
    item.card_id = rec.card_id.clone();
    item.permission_request_id = Some(req.id.clone());
    inbox::add(app, &proj, item);
    // An open question keeps `waiting_answer` (it needs the user more). The state
    // check is atomic with the change, for a question asked meanwhile.
    if !crate::questions::has_pending(&proj, &s.id) {
        s.set_state_if(
            app,
            |st| st != SessionState::WaitingAnswer,
            SessionState::WaitingPermission,
            Some(summary),
        );
    }
    match rx.await {
        Ok(d) => d,
        Err(_) => PermissionDecision {
            behavior: Behavior::Deny,
            decided_by: DecidedBy::Backend,
            message: Some("The permission request was cancelled.".into()),
            rule: None,
            updated_input: None,
        },
    }
}

async fn pair_snapshot(p: &Arc<ProjectCtx>, sid: &SessionId) {
    let git = p.git.clone();
    let sid = sid.to_string();
    if let Err(e) = blocking(move || git.snapshot(&sid)).await {
        tracing::warn!("pair snapshot before an edit failed: {e}");
    }
}

/// Find a request in any open project.
pub fn find(
    app: &App,
    id: &PermissionRequestId,
) -> CoreResult<(Arc<ProjectCtx>, PermissionRequest)> {
    for p in app.open_projects() {
        if let Some(r) = p
            .store
            .get::<PermissionRequest>(kind::PERMISSION, id.as_str())?
        {
            return Ok((p, r));
        }
    }
    Err(CoreError::not_found(format!("permission request {id}")))
}

/// Requests of a project, oldest first.
pub fn list(
    p: &ProjectCtx,
    session: Option<&SessionId>,
    include_resolved: bool,
) -> Vec<PermissionRequest> {
    let mut v: Vec<PermissionRequest> = p.store.all(kind::PERMISSION).unwrap_or_default();
    v.retain(|r| {
        (include_resolved || r.state == PermissionState::Pending)
            && session.is_none_or(|s| &r.session_id == s)
    });
    v.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    v
}

/// `permission.answer`.
pub async fn answer(app: &Arc<App>, a: PermissionAnswerParams) -> CoreResult<PermissionRequest> {
    let (proj, req) = find(app, &a.request_id)?;
    if req.state != PermissionState::Pending {
        return Err(CoreError::invalid_state(format!(
            "permission request {} is already {:?}",
            req.id, req.state
        )));
    }
    let session = app.session(&req.session_id).ok();
    let mut rule = None;
    if a.behavior == Behavior::Allow && a.always_allow {
        if let Some(mut r) = a.rule.clone().or_else(|| req.suggestions.first().cloned()) {
            r.action = RuleAction::Allow;
            r.source = RuleSource::Session;
            if let Some(s) = &session {
                s.add_session_rule(r.clone());
            }
            rule = Some(r);
        }
    }
    let d = PermissionDecision {
        behavior: a.behavior,
        decided_by: DecidedBy::User,
        message: a
            .message
            .clone()
            .filter(|m| !m.trim().is_empty())
            .or_else(|| {
                (a.behavior == Behavior::Deny)
                    .then(|| "The user denied this tool call.".to_string())
            }),
        rule,
        updated_input: a.updated_input.clone(),
    };
    if a.behavior == Behavior::Allow
        && agreement::is_edit_tool(&req.tool_name)
        && session
            .as_ref()
            .is_some_and(|s| {
                let r = s.snapshot();
                r.preset == Preset::Pair && !r.tool_scope.is_quick()
            })
    {
        pair_snapshot(&proj, &req.session_id).await;
    }
    let done = resolve(app, &proj, req, d);
    // A new "always allow" rule may settle other requests of the session.
    if let (Some(s), true) = (
        &session,
        done.decision.as_ref().is_some_and(|d| d.rule.is_some()),
    ) {
        settle_by_rules(app, &proj, s);
    }
    Ok(done)
}

/// Record a decision for a pending request and wake its waiter.
fn resolve(
    app: &App,
    p: &ProjectCtx,
    mut req: PermissionRequest,
    d: PermissionDecision,
) -> PermissionRequest {
    let waiter = app.broker.take(&req.id);
    req.state = if d.behavior == Behavior::Allow {
        PermissionState::Allowed
    } else {
        PermissionState::Denied
    };
    req.decision = Some(d.clone());
    req.resolved = Some(util::now());
    if let Err(e) = p.store.put(kind::PERMISSION, req.id.as_str(), &req) {
        tracing::error!("cannot store permission request {}: {e}", req.id);
    }
    app.record(
        p,
        Some(&req.session_id),
        EventData::PermissionDecided {
            request_id: req.id.clone(),
            tool_name: req.tool_name.clone(),
            summary: req.summary.clone(),
            decision: d.clone(),
        },
    );
    app.bus
        .publish::<PermissionResolved>(Some(&p.id), Some(&req.session_id), &req);
    let rid = req.id.clone();
    inbox::resolve_where(
        app,
        p,
        if d.behavior == Behavior::Allow {
            "allowed"
        } else {
            "denied"
        },
        |i| i.permission_request_id.as_ref() == Some(&rid),
    );
    if let Some(w) = waiter {
        let _ = w.tx.send(d);
    }
    after_resolution(app, p, &req.session_id);
    req
}

fn settle_by_rules(app: &App, p: &ProjectCtx, s: &Arc<SessionEntry>) {
    let rec = s.snapshot();
    let workspace = PathBuf::from(&rec.workspace.path);
    let compiled = s.compiled();
    let rules = s.session_rules();
    for req in list(p, Some(&s.id), false) {
        let v = {
            let ctx = DecideCtx {
                workspace: &workspace,
                project_root: &p.root,
                appdata: &app.paths.root,
            };
            agreement::decide(&compiled, &rules, &ctx, &req.tool_name, &req.input)
        };
        if v.action == RuleAction::Allow
            && v.rule
                .as_ref()
                .is_some_and(|r| r.source == RuleSource::Session)
        {
            let d = PermissionDecision {
                behavior: Behavior::Allow,
                decided_by: DecidedBy::Rule,
                message: None,
                rule: v.rule,
                updated_input: None,
            };
            resolve(app, p, req, d);
        }
    }
}

/// A request ended: leave `waiting_permission` when nothing else is open (an open
/// question keeps or makes it `waiting_answer`). Atomic: a turn end that set
/// `interrupted`/`idle` meanwhile wins.
fn after_resolution(app: &App, p: &ProjectCtx, sid: &SessionId) {
    crate::questions::refresh_waiting(app, p, sid);
}

fn cancel_one(app: &App, p: &ProjectCtx, id: &PermissionRequestId, reason: &str) {
    let waiter = app.broker.take(id);
    drop(waiter); // the waiting call returns "cancelled"
    let Ok(Some(mut req)) = p
        .store
        .get::<PermissionRequest>(kind::PERMISSION, id.as_str())
    else {
        return;
    };
    if req.state != PermissionState::Pending {
        return;
    }
    req.state = PermissionState::Cancelled;
    req.resolved = Some(util::now());
    req.decision = Some(PermissionDecision {
        behavior: Behavior::Deny,
        decided_by: DecidedBy::Backend,
        message: Some(reason.to_string()),
        rule: None,
        updated_input: None,
    });
    if let Err(e) = p.store.put(kind::PERMISSION, id.as_str(), &req) {
        tracing::error!("cannot store permission request {id}: {e}");
    }
    app.record(
        p,
        Some(&req.session_id),
        EventData::PermissionCancelled {
            request_id: id.clone(),
        },
    );
    app.bus
        .publish::<PermissionResolved>(Some(&p.id), Some(&req.session_id), &req);
    inbox::resolve_where(app, p, "cancelled", |i| {
        i.permission_request_id.as_ref() == Some(id)
    });
    after_resolution(app, p, &req.session_id);
}

/// `bridge.cancel`: the backend withdrew a request (interrupt, exit).
pub fn on_cancel(app: &App, c: BridgeCancelParams) {
    let Ok(s) = app.session(&c.session_id) else {
        return;
    };
    let ids = app.broker.ids_where(|w| {
        w.session == c.session_id && (c.tool_use_id.is_none() || w.tool_use_id == c.tool_use_id)
    });
    for id in ids {
        cancel_one(app, &s.project, &id, "withdrawn by the backend");
    }
    crate::questions::on_cancel(app, &s.project, &c.session_id, c.tool_use_id.as_deref());
}

/// Cancel every open request and question of a session (interrupt, stop, take over,
/// exit).
pub fn cancel_session(app: &App, p: &ProjectCtx, sid: &SessionId, reason: &str) {
    crate::questions::cancel_session(app, p, sid, reason, false);
    for req in list(p, Some(sid), false) {
        cancel_one(app, p, &req.id, reason);
    }
}

/// Deny a request from the inbox (`dismiss`).
pub fn dismiss(app: &App, p: &ProjectCtx, id: &PermissionRequestId) {
    if let Ok(Some(req)) = p
        .store
        .get::<PermissionRequest>(kind::PERMISSION, id.as_str())
    {
        if req.state == PermissionState::Pending {
            let d = PermissionDecision {
                behavior: Behavior::Deny,
                decided_by: DecidedBy::User,
                message: Some("The user dismissed this request.".into()),
                rule: None,
                updated_input: None,
            };
            resolve(app, p, req, d);
        }
    }
}

/// After a restart nobody waits for old requests or questions: cancel them.
pub fn recover(app: &App, p: &ProjectCtx) {
    crate::questions::recover(app, p);
    for req in list(p, None, false) {
        cancel_one(app, p, &req.id, "the core restarted");
    }
}
