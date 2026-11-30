//! Per-turn checkpoints of implementer worktrees and "Edit from here".
//!
//! After every turn of an implementer session in its own worktree, the worktree is
//! recorded as `refs/driver/checkpoints/<session>/turn/<n>`, where `n` counts the
//! session's `turn_ended` events so far (see `driver_git::Repo::checkpoint`; the
//! session's index and branch are never touched). The checkpoint keeps the backend's
//! id of the turn's last message when the turn completed.
//!
//! "Edit from here" on user message `m` restores the state before `m`: checkpoint `k`,
//! `k` being the number of turns that ended before `m`, or the session's base commit
//! when `m` started the first turn. Only the files go back; the branch is not reset,
//! and the next turn's capture commits the difference. When the checkpoint has a
//! resume point the conversation resumes there too (the process is restarted with
//! the pin); otherwise the result says so. The latest checkpoint is then rewritten to
//! the restored state, so the message sent next counts from there: editing it again
//! goes back to the same point, not to the abandoned turn.

use std::sync::Arc;

use driver_proto::methods::SessionEditFromResult;
use driver_proto::{EventData, Preset, SessionState, WorkspaceKind};

use crate::app::App;
use crate::error::{CoreError, CoreResult};
use crate::review::{blocking, flow};
use crate::sessions::{self, SessionEntry};

/// Record checkpoint `turn` of the session's worktree. Failures are logged only.
pub async fn take(app: &Arc<App>, s: &Arc<SessionEntry>, turn: u32, resume_at: Option<String>) {
    let _ = app;
    let p = s.project.clone();
    let _g = p.op_lock.lock().await;
    let git = p.git.clone();
    let sid = s.id.to_string();
    let res = blocking(move || {
        if !git.has_session_worktree(&sid)? {
            return Ok(None);
        }
        git.checkpoint(&sid, turn, resume_at.as_deref()).map(Some)
    })
    .await;
    if let Err(e) = res {
        tracing::warn!("session {}: checkpoint of turn {turn} failed: {e}", s.id);
    }
}

/// Why "Edit from here" is not offered for this session now; `None` when it is.
pub fn refusal(rec: &driver_proto::Session) -> Option<&'static str> {
    if rec.preset != Preset::Implementer || rec.workspace.kind != WorkspaceKind::Worktree {
        return Some(
            "Edit from here needs a session in its own worktree; Pair and Advisor sessions work in the shared checkout",
        );
    }
    match rec.state {
        SessionState::Idle | SessionState::Interrupted => {}
        SessionState::TakenOver => return Some("the user has taken over this session; hand it back first"),
        st if st.is_final() => return Some("the session has ended"),
        _ => return Some("wait until the agent is idle"),
    }
    if rec.stopping {
        return Some("the session is stopping");
    }
    if rec.background_tasks > 0 {
        return Some("background tasks are still running");
    }
    None
}

/// `session.edit_from`.
pub async fn edit_from(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    seq: i64,
) -> CoreResult<SessionEditFromResult> {
    let p = s.project.clone();
    let rec = s.snapshot();
    if let Some(why) = refusal(&rec) {
        return Err(CoreError::invalid_state(why));
    }
    if let Some(id) = &rec.changeset_id {
        if flow::get(&p, id).is_ok_and(|c| c.state.is_final()) {
            return Err(CoreError::invalid_state(
                "the session's changes were already merged or discarded",
            ));
        }
    }
    let kinds = ["user_message".to_string()];
    let page = p.store.query(Some(&s.id), Some(seq - 1), Some(1), Some(&kinds))?;
    let text = match page.events.into_iter().next() {
        Some(ev) if ev.seq == seq => match ev.data {
            EventData::UserMessage { text, .. } => text,
            _ => return Err(CoreError::invalid_params("not a user message")),
        },
        _ => return Err(CoreError::not_found_msg(format!("no user message {seq} in this session"))),
    };
    // Turns that ended before the message: the state to go back to.
    let before = p.store.count_kind(&s.id, "turn_ended", seq)?;
    let git = p.git.clone();
    let sid = s.id.to_string();
    let (rev, turn, resume_at) = if before == 0 {
        let base = rec
            .workspace
            .base_commit
            .clone()
            .ok_or_else(|| CoreError::invalid_state("the session has no base commit"))?;
        (base, None, None)
    } else {
        let (g, id) = (git.clone(), sid.clone());
        let cp = blocking(move || g.get_checkpoint(&id, before))
            .await?
            .ok_or_else(|| {
                CoreError::invalid_state(format!(
                    "there is no checkpoint of turn {before} (the turn was cut off, or ended before checkpoints were kept)"
                ))
            })?;
        (cp.commit.as_str().to_string(), Some(before), cp.resume_at)
    };
    let latest = p.store.count_kind(&s.id, "turn_ended", i64::MAX)?;
    let (written, removed) = {
        let _g = p.op_lock.lock().await;
        // The state may have changed while waiting for the lock.
        if let Some(why) = refusal(&s.snapshot()) {
            return Err(CoreError::invalid_state(why));
        }
        let at = resume_at.clone();
        blocking(move || {
            let counts = git.restore_worktree_to(&sid, &rev)?;
            // The next message continues from the restored state.
            if latest > 0 {
                git.checkpoint(&sid, latest, at.as_deref())?;
            }
            Ok(counts)
        })
        .await?
    };
    let (conversation_rewound, note) = match (turn, resume_at, &rec.backend_session_id) {
        (None, _, _) => (
            false,
            Some("This was the first message: the files are back at the session's base commit; the conversation is unchanged.".to_string()),
        ),
        (Some(_), Some(at), Some(_)) => {
            p.store.kv_set(&sessions::kv_resume_at(&s.id), &at)?;
            sessions::end_idle_process(app, s).await;
            (true, None)
        }
        (Some(_), _, _) => (
            false,
            Some("The backend reported no point to resume that turn at; only the files went back.".to_string()),
        ),
    };
    app.record(
        &p,
        Some(&s.id),
        EventData::EditFrom {
            seq,
            turn,
            files_written: written as u32,
            files_removed: removed as u32,
            conversation_rewound,
            note: note.clone(),
        },
    );
    Ok(SessionEditFromResult {
        session: s.snapshot(),
        draft: text,
        turn,
        conversation_rewound,
        note,
    })
}
