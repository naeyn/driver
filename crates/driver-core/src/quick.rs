//! Quick chat: one light conversation per project in the user's checkout, for small
//! tasks (git, builds, devops, questions) where a session with a card is too much.
//!
//! A quick chat is an ordinary session record with `tool_scope: quick` and the Pair
//! preset, so streaming, resume, interrupt, permission prompts, questions, usage and
//! the event log work as for any session. What it does not get: a card, a worktree, a
//! changeset, review, checkout snapshots before edits, reverse mode. It does not count
//! against the session cap, does not make the checkout busy for a Pair session, and is
//! left out of `session.list`, the project snapshot and the session-count hint.
//!
//! Lifecycle: at most one active chat per project (`archived: false`, not finished).
//! The active chat is empty (no session) until its first `quick.send`. `quick.new`
//! archives it (the process is shut down; a running turn is cut off) and
//! `quick.open` swaps an archived chat back in. Chats are never finished, so an
//! archived chat resumes through the backend's resume like any idle session.

use std::sync::Arc;

use driver_proto::methods::{
    QuickGetResult, QuickListResult, QuickOpenParams, QuickSendParams, SessionStartParams,
};
use driver_proto::{
    MessageOrigin, Preset, ProjectId, Session, SessionStartExtra, SessionState, ToolScope,
};

use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::sessions::{self, SessionEntry, StartOpts};

/// Serializes creating and swapping chats (two first messages must not make two).
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Every quick chat of the project.
pub fn chats(app: &App, p: &ProjectCtx) -> Vec<Arc<SessionEntry>> {
    app.sessions_of(Some(&p.id))
        .into_iter()
        .filter(|s| s.snapshot().tool_scope.is_quick())
        .collect()
}

/// The project's active chat, if it has one (not archived, not finished). Should
/// several exist (an older core, a crash between steps), the newest wins.
pub fn active(app: &App, p: &ProjectCtx) -> Option<Arc<SessionEntry>> {
    let mut v: Vec<_> = chats(app, p)
        .into_iter()
        .filter(|s| {
            let r = s.snapshot();
            !r.archived && r.state != SessionState::Finished
        })
        .collect();
    v.sort_by_key(|s| s.snapshot().created);
    v.pop()
}

/// `quick.get`.
pub fn get(app: &App, project: &ProjectId) -> CoreResult<QuickGetResult> {
    let p = app.project(project)?;
    Ok(QuickGetResult {
        chat: active(app, &p).map(|s| s.snapshot()),
    })
}

/// `quick.list`: the active chat and the archived ones, newest first.
pub fn list(app: &App, project: &ProjectId) -> CoreResult<QuickListResult> {
    let p = app.project(project)?;
    let active = active(app, &p);
    let mut archived: Vec<Session> = chats(app, &p)
        .into_iter()
        .filter(|s| active.as_ref().is_none_or(|a| a.id != s.id))
        .map(|s| s.snapshot())
        .filter(|r| r.state != SessionState::Finished)
        .collect();
    archived.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| b.id.cmp(&a.id)));
    Ok(QuickListResult {
        active: active.map(|s| s.snapshot()),
        archived,
    })
}

/// `quick.send`: to the active chat, or a new one started with this message.
pub async fn send(app: &Arc<App>, q: QuickSendParams) -> CoreResult<Session> {
    if q.text.trim().is_empty() && q.images.is_empty() {
        return Err(CoreError::invalid_params("empty message"));
    }
    // Checked and stored before anything else: a refused image changes nothing.
    let images = app.blobs().ingest(&q.images)?;
    let model = q.model.filter(|m| !m.trim().is_empty());
    let p = app.project(&q.project_id)?;
    let guard = LOCK.lock().await;
    let Some(s) = active(app, &p) else {
        // The first message: the chat starts now (the backend too).
        let r = sessions::start_with(
            app,
            SessionStartParams {
                project_id: p.id.clone(),
                card_id: None,
                backend: None,
                preset: Some(Preset::Pair),
                model,
                effort: q.effort,
                advisor_model: q.advisor_model.clone().filter(|a| !a.trim().is_empty()),
                prompt: Some(q.text),
                review_changeset: None,
                goal: None,
            },
            SessionStartExtra {
                cards: None,
                tool_scope: Some(ToolScope::Quick),
                permission_classifier: None,
            },
            StartOpts {
                images,
                ..StartOpts::default()
            },
        )
        .await;
        drop(guard);
        return r;
    };
    drop(guard);
    // `Some("")`: the advisor is turned off.
    let advisor = q.advisor_model.map(|a| Some(a).filter(|a| !a.trim().is_empty()));
    if model.is_some() || q.effort.is_some() || advisor.is_some() {
        sessions::set_options(app, &s, model.map(Some), q.effort.map(Some), advisor)?;
    }
    match s.snapshot().state {
        // Cut off or failed: the same as `session.resume` with this message.
        SessionState::Interrupted | SessionState::Failed => {
            sessions::resume_with_images(app, &s, &q.text, &images, MessageOrigin::User).await
        }
        _ => sessions::send_with(app, &s, &q.text, &images, MessageOrigin::User).await,
    }
}

/// `quick.new`: archive the active chat; the next `quick.send` starts a new one.
pub async fn new_chat(app: &Arc<App>, project: &ProjectId) -> CoreResult<()> {
    let p = app.project(project)?;
    let _g = LOCK.lock().await;
    if let Some(s) = active(app, &p) {
        archive(app, &s).await;
    }
    Ok(())
}

/// `quick.open`: make an archived chat the active one (archiving the current one).
pub async fn open(app: &Arc<App>, q: QuickOpenParams) -> CoreResult<Session> {
    let p = app.project(&q.project_id)?;
    let s = app.session(&q.session_id)?;
    let rec = s.snapshot();
    if rec.project_id != p.id || !rec.tool_scope.is_quick() {
        return Err(CoreError::invalid_params(format!(
            "{} is not a quick chat of this project",
            q.session_id
        )));
    }
    if rec.state == SessionState::Finished {
        return Err(CoreError::invalid_state("the chat has finished"));
    }
    let _g = LOCK.lock().await;
    if let Some(a) = active(app, &p) {
        if a.id == s.id {
            return Ok(a.snapshot());
        }
        archive(app, &a).await;
    }
    tracing::info!(project = %p.id, session = %s.id, "quick chat reopened");
    Ok(s.update(app, |r| r.archived = false))
}

/// Mark the chat archived, then shut its process down (a running turn is cut off and can be
/// continued after reopening). Marked first so clients show the empty chat at once: ending
/// the process can take the backend's exit grace (seconds).
async fn archive(app: &Arc<App>, s: &Arc<SessionEntry>) {
    s.update(app, |r| r.archived = true);
    sessions::park(app, s, "the quick chat was archived", "archived").await;
    tracing::info!(project = %s.project.id, session = %s.id, "quick chat archived");
}

/// Methods a quick chat refuses (it has no card, workspace of its own or review).
pub fn refuse(rec: &Session, what: &str) -> CoreResult<()> {
    if rec.tool_scope.is_quick() {
        return Err(CoreError::invalid_params(format!(
            "a quick chat cannot be {what}; start another with quick.new"
        )));
    }
    Ok(())
}
