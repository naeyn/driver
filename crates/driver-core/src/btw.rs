//! `/btw` side questions (`session.btw`): a quick question about a session, answered
//! by a throwaway read-only fork of its backend conversation, so the session itself
//! (transcript, workspace, state) is not touched. Works while the session is idle or
//! mid-turn.
//!
//! The call returns a `btw_id` at once; the answer arrives as `btw.done`. The cost is
//! recorded as a `side_question` event on the session (not a turn, and not added to the
//! session's usage totals).

use std::sync::Arc;
use std::time::Duration;

use driver_proto::methods::{SessionBtwParams, SessionBtwResult};
use driver_proto::notifications::{BtwDone, BtwDoneParams};
use driver_proto::EventData;

use crate::adapter::SideQuestion;
use crate::app::App;
use crate::error::{CoreError, CoreResult};
use crate::util;

/// Wall-clock limit of one side question.
pub const BTW_TIMEOUT: Duration = Duration::from_secs(300);

/// `session.btw`.
pub async fn ask(app: &Arc<App>, params: SessionBtwParams) -> CoreResult<SessionBtwResult> {
    let question = params.question.trim().to_string();
    if question.is_empty() {
        return Err(CoreError::invalid_params("the side question is empty"));
    }
    let s = app.session(&params.session_id)?;
    let rec = s.snapshot();
    let adapter = app.adapter(&rec.backend)?;
    if !adapter.answers_side_questions() {
        return Err(CoreError::invalid_state(format!(
            "{} cannot answer side questions (/btw)",
            adapter.info().name
        )));
    }
    let Some(conversation) = rec.backend_session_id.clone() else {
        return Err(CoreError::invalid_state(
            "the session has no backend conversation yet; ask once it has started",
        ));
    };
    let workspace = std::path::PathBuf::from(&rec.workspace.path);
    if !workspace.is_dir() {
        return Err(CoreError::invalid_state(format!(
            "the session's workspace {} is gone",
            rec.workspace.path
        )));
    }
    let model = rec
        .model
        .clone()
        .filter(|m| !m.is_empty())
        .or(rec.reported_model.clone());
    let btw_id = util::short_id("btw");
    let q = SideQuestion {
        backend_session_id: conversation,
        workspace,
        model,
        question,
        timeout: BTW_TIMEOUT,
    };
    let (app2, id) = (app.clone(), btw_id.clone());
    tokio::spawn(async move {
        let res = adapter.side_question(q).await;
        let (text, usage, error) = match res {
            Ok(a) => (a.text, a.usage, None),
            Err(e) => (String::new(), Default::default(), Some(e.to_rpc().message)),
        };
        let p = &s.project;
        tracing::info!(session = %s.id, btw = %id, error = ?error, cost = usage.cost_usd, "side question answered");
        app2.record(
            p,
            Some(&s.id),
            EventData::SideQuestion {
                btw_id: id.clone(),
                usage,
                error: error.clone(),
            },
        );
        app2.bus.publish::<BtwDone>(
            Some(&p.id),
            Some(&s.id),
            &BtwDoneParams {
                project_id: p.id.clone(),
                session_id: s.id.clone(),
                btw_id: id,
                text,
                usage,
                error,
            },
        );
    });
    Ok(SessionBtwResult { btw_id })
}
