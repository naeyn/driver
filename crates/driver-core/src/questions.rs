//! Questions the agent asks the user: Claude Code's `AskUserQuestion` and plan
//! approval (`ExitPlanMode`).
//!
//! Headless Claude routes both tools through the permission-prompt tool like any other
//! tool call, so they reach [`crate::permissions::request`], which hands them here
//! before any rule is consulted: no agreement rule, session "always allow" rule or the
//! backend's classifier ever answers a question. A [`QuestionRequest`] is stored, an
//! inbox item added, clients notified, the session set to `waiting_answer`, and the
//! call waits for `question.answer` (or a cancellation).
//!
//! What goes back to the backend (observed with Claude Code 2.1.302, see
//! `docs/claude-adapter-notes.md`):
//!
//! * answered `AskUserQuestion`: allow, with the original input plus
//!   `answers: {"<question text>": "<label>[, <label>...][, <free text>]"}`. The CLI
//!   turns that into "Your questions have been answered: ..." for the model. (Allowing
//!   without `answers` makes the CLI report "The user did not answer the questions.")
//! * skipped: deny with a message saying the user declined to answer.
//! * plan approved: allow unchanged (the CLI leaves plan mode); keep planning: deny with
//!   the user's feedback (the session stays in plan mode).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use driver_proto::methods::QuestionAnswerParams;
use driver_proto::notifications::{QuestionRequested, QuestionResolved};
use driver_proto::{
    Behavior, DecidedBy, EventData, InboxKind, PermissionDecision, Question, QuestionAnswer,
    QuestionKind, QuestionOption, QuestionRequest, QuestionRequestId, QuestionState, SessionId,
    SessionState,
};
use serde_json::{Map, Value};
use tokio::sync::oneshot;

use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::inbox;
use crate::sessions::SessionEntry;
use crate::store::kind;
use crate::util;

/// Claude Code's question tool.
pub const ASK_TOOL: &str = "AskUserQuestion";
/// Claude Code's plan-approval tool.
pub const PLAN_TOOL: &str = "ExitPlanMode";
/// Plan approval: the option that approves.
pub const PLAN_APPROVE: &str = "Approve";
/// Plan approval: the option that sends the agent back to planning.
pub const PLAN_KEEP: &str = "Keep planning";
/// The single question of a plan approval.
pub const PLAN_QUESTION: &str = "Approve this plan?";

/// Told to the agent when the user skips a question.
pub const DECLINED: &str = "The user declined to answer. Proceed without these answers: make a reasonable assumption and say which one you made, or stop and explain what you need from the user.";
/// Told to the agent when the user skips a plan approval.
pub const PLAN_DECLINED: &str = "The user did not review the plan yet. Do not start implementing: stay in plan mode and end your turn; the user will tell you how to go on.";

/// Tools that are questions to the user rather than permissions.
pub fn is_question_tool(tool: &str) -> bool {
    tool == ASK_TOOL || tool == PLAN_TOOL
}

struct Waiter {
    session: SessionId,
    tool_use_id: Option<String>,
    /// The settled request, or why it was withdrawn.
    tx: oneshot::Sender<Result<QuestionRequest, String>>,
}

/// Open questions that a backend call is waiting on.
#[derive(Default)]
pub struct Broker {
    waiters: Mutex<HashMap<QuestionRequestId, Waiter>>,
    /// Held from "is it still pending?" to the stored outcome, so an answer and a
    /// cancellation that race settle a question once.
    gate: Mutex<()>,
}

impl Broker {
    fn take(&self, id: &QuestionRequestId) -> Option<Waiter> {
        self.waiters.lock().unwrap().remove(id)
    }

    fn ids_where(&self, f: impl Fn(&Waiter) -> bool) -> Vec<QuestionRequestId> {
        self.waiters
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, w)| f(w))
            .map(|(k, _)| k.clone())
            .collect()
    }
}

fn deny(decided_by: DecidedBy, message: impl Into<String>) -> PermissionDecision {
    PermissionDecision {
        behavior: Behavior::Deny,
        decided_by,
        message: Some(message.into()),
        rule: None,
        updated_input: None,
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// The questions of an `AskUserQuestion` input, or what is wrong with it.
pub fn parse_questions(input: &Value) -> Result<Vec<Question>, String> {
    let Some(list) = input.get("questions").and_then(Value::as_array) else {
        return Err(format!(
            "{ASK_TOOL} needs a `questions` list; nothing was asked."
        ));
    };
    let mut out = Vec::new();
    for q in list {
        let question = str_field(q, "question").unwrap_or_default().trim();
        if question.is_empty() {
            return Err(format!(
                "Every {ASK_TOOL} question needs a non-empty `question` text; nothing was asked."
            ));
        }
        let options = q
            .get("options")
            .and_then(Value::as_array)
            .map(|opts| {
                opts.iter()
                    .filter_map(|o| match o {
                        Value::String(s) => Some(QuestionOption {
                            label: s.clone(),
                            description: String::new(),
                        }),
                        _ => str_field(o, "label").map(|l| QuestionOption {
                            label: l.to_string(),
                            description: str_field(o, "description")
                                .unwrap_or_default()
                                .to_string(),
                        }),
                    })
                    .filter(|o| !o.label.trim().is_empty())
                    .collect()
            })
            .unwrap_or_default();
        out.push(Question {
            question: question.to_string(),
            header: str_field(q, "header").unwrap_or_default().to_string(),
            options,
            multi_select: q
                .get("multiSelect")
                .or_else(|| q.get("multi_select"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    if out.is_empty() {
        return Err(format!(
            "{ASK_TOOL} was called with no questions; nothing was asked."
        ));
    }
    Ok(out)
}

/// The one question of a plan approval.
pub fn plan_question() -> Question {
    Question {
        question: PLAN_QUESTION.to_string(),
        header: "Plan".to_string(),
        options: vec![
            QuestionOption {
                label: PLAN_APPROVE.to_string(),
                description: "Leave plan mode and start working on it.".to_string(),
            },
            QuestionOption {
                label: PLAN_KEEP.to_string(),
                description: "Stay in plan mode; your note goes to the agent as feedback."
                    .to_string(),
            },
        ],
        multi_select: false,
    }
}

/// What goes back to the backend for a settled request.
pub fn decision_for(req: &QuestionRequest) -> PermissionDecision {
    match (req.kind, req.state) {
        (QuestionKind::Ask, QuestionState::Answered) => {
            let mut answers = Map::new();
            for (q, a) in req.questions.iter().zip(&req.answers) {
                answers.insert(q.question.clone(), Value::String(a.text()));
            }
            let mut input = match &req.input {
                Value::Object(m) => m.clone(),
                _ => Map::new(),
            };
            input.insert("answers".into(), Value::Object(answers));
            PermissionDecision {
                behavior: Behavior::Allow,
                decided_by: DecidedBy::User,
                message: None,
                rule: None,
                updated_input: Some(Value::Object(input)),
            }
        }
        (QuestionKind::Plan, QuestionState::Answered) => {
            let a = req.answers.first().cloned().unwrap_or_default();
            if a.selected.iter().any(|l| l == PLAN_APPROVE) {
                PermissionDecision {
                    behavior: Behavior::Allow,
                    decided_by: DecidedBy::User,
                    message: None,
                    rule: None,
                    updated_input: None,
                }
            } else {
                let mut m = "The user did not approve the plan; keep planning.".to_string();
                if let Some(f) = a.other.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
                    m.push_str(" Their feedback: ");
                    m.push_str(f);
                }
                deny(DecidedBy::User, m)
            }
        }
        (kind, QuestionState::Skipped) => {
            let mut m = if kind == QuestionKind::Plan {
                PLAN_DECLINED.to_string()
            } else {
                DECLINED.to_string()
            };
            if let Some(n) = req
                .message
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
            {
                m.push_str(" The user's note: ");
                m.push_str(n);
            }
            deny(DecidedBy::User, m)
        }
        (_, _) => deny(DecidedBy::Backend, withdrawn_message(req.message.as_deref())),
    }
}

fn withdrawn_message(reason: Option<&str>) -> String {
    format!(
        "The question was withdrawn before the user answered ({}). Ask again if you still need the answer.",
        reason.unwrap_or("cancelled")
    )
}

/// Ask the user (called by [`crate::permissions::request`] for question tools). Never
/// fails: errors deny with a message the agent can act on.
pub async fn ask(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    tool: &str,
    input: Value,
    tool_use_id: Option<String>,
) -> PermissionDecision {
    let proj = s.project.clone();
    let rec = s.snapshot();
    let kind = if tool == PLAN_TOOL {
        QuestionKind::Plan
    } else {
        QuestionKind::Ask
    };
    let questions = match kind {
        QuestionKind::Ask => match parse_questions(&input) {
            Ok(q) => q,
            Err(m) => return deny(DecidedBy::Rule, m),
        },
        QuestionKind::Plan => vec![plan_question()],
    };
    let (plan, plan_file) = match kind {
        QuestionKind::Plan => (
            str_field(&input, "plan").map(str::to_string),
            str_field(&input, "planFilePath").map(str::to_string),
        ),
        QuestionKind::Ask => (None, None),
    };
    let req = QuestionRequest {
        id: QuestionRequestId::new(util::short_id("q")),
        project_id: proj.id.clone(),
        session_id: s.id.clone(),
        card_id: rec.card_id.clone(),
        kind,
        tool_name: tool.to_string(),
        tool_use_id: tool_use_id.clone(),
        input,
        questions,
        plan,
        plan_file,
        state: QuestionState::Pending,
        answers: Vec::new(),
        message: None,
        created: util::now(),
        resolved: None,
    };
    let (tx, rx) = oneshot::channel();
    {
        // Registered under the gate: a cancellation or answer sees the question either
        // not at all or complete (stored, announced, in the inbox), never half-made.
        let _gate = app.questions.gate.lock().unwrap();
        app.questions.waiters.lock().unwrap().insert(
            req.id.clone(),
            Waiter {
                session: s.id.clone(),
                tool_use_id,
                tx,
            },
        );
        let summary = req.summary();
        // The session shows `waiting_answer` before the question is visible, so a client
        // that sees the question also sees the wait. Set again after the write: a
        // permission settled meanwhile may have refreshed the state without the question.
        s.set_state(app, SessionState::WaitingAnswer, Some(summary.clone()));
        if let Err(e) = proj.store.put(kind::QUESTION, req.id.as_str(), &req) {
            app.questions.take(&req.id);
            refresh_waiting(app, &proj, &s.id);
            return deny(
                DecidedBy::Rule,
                format!("Agentic Driver could not record the question: {e}"),
            );
        }
        s.set_state(app, SessionState::WaitingAnswer, Some(summary.clone()));
        app.record(
            &proj,
            Some(&s.id),
            EventData::QuestionAsked {
                request_id: req.id.clone(),
                kind,
                tool_name: tool.to_string(),
                questions: req.questions.clone(),
                plan: req.plan.clone(),
            },
        );
        app.bus
            .publish::<QuestionRequested>(Some(&proj.id), Some(&s.id), &req);
        let mut item = inbox::new_item(&proj, InboxKind::Question, &summary);
        item.detail = crate::sessions::label(&rec);
        item.session_id = Some(s.id.clone());
        item.card_id = rec.card_id.clone();
        item.question = Some(req.clone());
        inbox::add(app, &proj, item);
    }
    match rx.await {
        Ok(Ok(done)) => decision_for(&done),
        Ok(Err(reason)) => deny(DecidedBy::Backend, withdrawn_message(Some(&reason))),
        Err(_) => deny(DecidedBy::Backend, withdrawn_message(None)),
    }
}

/// Find a question in any open project.
pub fn find(app: &App, id: &QuestionRequestId) -> CoreResult<(Arc<ProjectCtx>, QuestionRequest)> {
    for p in app.open_projects() {
        if let Some(r) = p.store.get::<QuestionRequest>(kind::QUESTION, id.as_str())? {
            return Ok((p, r));
        }
    }
    Err(CoreError::not_found(format!("question {id}")))
}

/// Questions of a project, oldest first.
pub fn list(
    p: &ProjectCtx,
    session: Option<&SessionId>,
    include_resolved: bool,
) -> Vec<QuestionRequest> {
    let mut v: Vec<QuestionRequest> = p.store.all(kind::QUESTION).unwrap_or_default();
    v.retain(|r| {
        (include_resolved || r.state == QuestionState::Pending)
            && session.is_none_or(|s| &r.session_id == s)
    });
    v.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    v
}

/// Check answers against the questions; returns them trimmed.
fn validate(req: &QuestionRequest, answers: &[QuestionAnswer]) -> CoreResult<Vec<QuestionAnswer>> {
    if answers.len() != req.questions.len() {
        return Err(CoreError::invalid_params(format!(
            "expected {} answer(s), one per question, got {}",
            req.questions.len(),
            answers.len()
        )));
    }
    let mut out = Vec::new();
    for (i, (q, a)) in req.questions.iter().zip(answers).enumerate() {
        let n = i + 1;
        let mut selected: Vec<String> = Vec::new();
        for l in &a.selected {
            if !q.options.iter().any(|o| &o.label == l) {
                return Err(CoreError::invalid_params(format!(
                    "question {n}: {l:?} is not one of its options"
                )));
            }
            if !selected.contains(l) {
                selected.push(l.clone());
            }
        }
        if !q.multi_select && selected.len() > 1 {
            return Err(CoreError::invalid_params(format!(
                "question {n} takes one option, got {}",
                selected.len()
            )));
        }
        let other = a
            .other
            .as_deref()
            .map(str::trim)
            .filter(|o| !o.is_empty())
            .map(str::to_string);
        let a = QuestionAnswer { selected, other };
        if a.is_empty() {
            return Err(CoreError::invalid_params(format!(
                "question {n} has no answer: pick an option or write one (or skip)"
            )));
        }
        if req.kind == QuestionKind::Plan
            && a.selected.iter().any(|l| l == PLAN_APPROVE)
            && a.other.is_some()
        {
            return Err(CoreError::invalid_params(format!(
                "{PLAN_APPROVE} takes no note; to send feedback, pick {PLAN_KEEP:?}"
            )));
        }
        out.push(a);
    }
    Ok(out)
}

/// `question.answer`.
pub fn answer(app: &App, a: QuestionAnswerParams) -> CoreResult<QuestionRequest> {
    let _gate = app.questions.gate.lock().unwrap();
    let (proj, req) = find(app, &a.request_id)?;
    if req.state != QuestionState::Pending {
        return Err(CoreError::invalid_state(format!(
            "question {} is already {:?}",
            req.id, req.state
        )));
    }
    if a.skip {
        let note = a
            .message
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string);
        return Ok(settle(app, &proj, req, QuestionState::Skipped, Vec::new(), note));
    }
    let answers = validate(&req, &a.answers)?;
    Ok(settle(app, &proj, req, QuestionState::Answered, answers, None))
}

/// Record the outcome of a pending question and wake its waiter.
fn settle(
    app: &App,
    p: &ProjectCtx,
    mut req: QuestionRequest,
    state: QuestionState,
    answers: Vec<QuestionAnswer>,
    message: Option<String>,
) -> QuestionRequest {
    let waiter = app.questions.take(&req.id);
    req.state = state;
    req.answers = answers;
    req.message = message;
    req.resolved = Some(util::now());
    if let Err(e) = p.store.put(kind::QUESTION, req.id.as_str(), &req) {
        tracing::error!("cannot store question {}: {e}", req.id);
    }
    app.record(
        p,
        Some(&req.session_id),
        EventData::QuestionResolved {
            request_id: req.id.clone(),
            kind: req.kind,
            state,
            answers: req.answers.clone(),
            message: req.message.clone(),
        },
    );
    app.bus
        .publish::<QuestionResolved>(Some(&p.id), Some(&req.session_id), &req);
    let rid = req.id.clone();
    let resolution = match state {
        QuestionState::Answered => "answered",
        QuestionState::Skipped => "skipped",
        QuestionState::Cancelled => "cancelled",
        QuestionState::Pending => "pending",
    };
    inbox::resolve_where(app, p, resolution, |i| {
        i.question.as_ref().map(|q| &q.id) == Some(&rid)
    });
    if let Some(w) = waiter {
        let msg = if state == QuestionState::Cancelled {
            Err(req.message.clone().unwrap_or_else(|| "cancelled".into()))
        } else {
            Ok(req.clone())
        };
        let _ = w.tx.send(msg);
    }
    refresh_waiting(app, p, &req.session_id);
    req
}

/// A question or permission request ended: show what the session still waits for
/// (`waiting_answer` before `waiting_permission`), or `running` when nothing is open.
/// Only changes a waiting state, so a turn end that set `idle` / `interrupted`
/// meanwhile wins.
pub(crate) fn refresh_waiting(app: &App, p: &ProjectCtx, sid: &SessionId) {
    let Ok(s) = app.session(sid) else {
        return;
    };
    let to = if !list(p, Some(sid), false).is_empty() {
        SessionState::WaitingAnswer
    } else if !crate::permissions::list(p, Some(sid), false).is_empty() {
        SessionState::WaitingPermission
    } else {
        SessionState::Running
    };
    s.set_state_if(app, |st| st.is_waiting(), to, None);
}

/// Whether the session has a question open (then it shows `waiting_answer` even when
/// a permission request arrives meanwhile).
pub fn has_pending(p: &ProjectCtx, sid: &SessionId) -> bool {
    !list(p, Some(sid), false).is_empty()
}

fn cancel_one(app: &App, p: &ProjectCtx, id: &QuestionRequestId, reason: &str) {
    let _gate = app.questions.gate.lock().unwrap();
    let Ok(Some(req)) = p.store.get::<QuestionRequest>(kind::QUESTION, id.as_str()) else {
        drop(app.questions.take(id));
        return;
    };
    if req.state != QuestionState::Pending {
        drop(app.questions.take(id));
        return;
    }
    settle(
        app,
        p,
        req,
        QuestionState::Cancelled,
        Vec::new(),
        Some(reason.to_string()),
    );
}

/// `bridge.cancel`: the backend withdrew a call (interrupt, exit, its own timeout).
pub fn on_cancel(app: &App, p: &ProjectCtx, session: &SessionId, tool_use_id: Option<&str>) {
    let ids = app.questions.ids_where(|w| {
        &w.session == session
            && (tool_use_id.is_none() || w.tool_use_id.as_deref() == tool_use_id)
    });
    for id in ids {
        cancel_one(app, p, &id, "withdrawn by the backend");
    }
}

/// Withdraw every open question of a session (interrupt, stop, take over, exit). When
/// the core itself is going away, the session's continue prompt says the question went
/// unanswered, so the agent asks again after `session.resume`.
pub fn cancel_session(app: &App, p: &ProjectCtx, sid: &SessionId, reason: &str, note: bool) {
    for req in list(p, Some(sid), false) {
        if note {
            crate::sessions::note_unanswered_question(p, sid, &req.summary());
        }
        cancel_one(app, p, &req.id, reason);
    }
}

/// Skip a question from the inbox (`dismiss`).
pub fn dismiss(app: &App, p: &ProjectCtx, id: &QuestionRequestId) {
    let _gate = app.questions.gate.lock().unwrap();
    if let Ok(Some(req)) = p.store.get::<QuestionRequest>(kind::QUESTION, id.as_str()) {
        if req.state == QuestionState::Pending {
            settle(app, p, req, QuestionState::Skipped, Vec::new(), None);
        }
    }
}

/// After a restart nobody waits for old questions: withdraw them, and leave the
/// session a continue prompt that tells the agent to ask again.
pub fn recover(app: &App, p: &ProjectCtx) {
    for req in list(p, None, false) {
        crate::sessions::note_unanswered_question(p, &req.session_id, &req.summary());
        cancel_one(app, p, &req.id, "the core restarted");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver_proto::{ProjectId, QuestionOption};
    use serde_json::json;

    fn req(kind: QuestionKind, input: Value, questions: Vec<Question>) -> QuestionRequest {
        QuestionRequest {
            id: QuestionRequestId::new("q-1"),
            project_id: ProjectId::new("p-1"),
            session_id: SessionId::new("s-1"),
            card_id: None,
            kind,
            tool_name: ASK_TOOL.into(),
            tool_use_id: None,
            input,
            questions,
            plan: None,
            plan_file: None,
            state: QuestionState::Pending,
            answers: vec![],
            message: None,
            created: String::new(),
            resolved: None,
        }
    }

    fn colour_input() -> Value {
        json!({"questions": [
            {"question": "Which colour?", "header": "Colour", "multiSelect": false,
             "options": [{"label": "Red", "description": "warm"}, {"label": "Blue", "description": "cool"}]},
            {"question": "Which sizes?", "header": "Size", "multiSelect": true,
             "options": [{"label": "S", "description": ""}, {"label": "M", "description": ""}, {"label": "L", "description": ""}]}
        ]})
    }

    #[test]
    fn parses_the_cli_input() {
        let q = parse_questions(&colour_input()).unwrap();
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].header, "Colour");
        assert_eq!(
            q[0].options[1],
            QuestionOption {
                label: "Blue".into(),
                description: "cool".into()
            }
        );
        assert!(!q[0].multi_select);
        assert!(q[1].multi_select);
        assert!(parse_questions(&json!({})).is_err());
        assert!(parse_questions(&json!({"questions": []})).is_err());
        assert!(parse_questions(&json!({"questions": [{"question": " "}]})).is_err());
    }

    #[test]
    fn answers_go_back_keyed_by_question_text() {
        let input = colour_input();
        let mut r = req(
            QuestionKind::Ask,
            input.clone(),
            parse_questions(&input).unwrap(),
        );
        let answers = validate(
            &r,
            &[
                QuestionAnswer {
                    selected: vec!["Blue".into()],
                    other: None,
                },
                QuestionAnswer {
                    selected: vec!["S".into(), "L".into()],
                    other: Some(" and XL ".into()),
                },
            ],
        )
        .unwrap();
        r.state = QuestionState::Answered;
        r.answers = answers;
        let d = decision_for(&r);
        assert_eq!(d.behavior, Behavior::Allow);
        assert_eq!(d.decided_by, DecidedBy::User);
        let up = d.updated_input.unwrap();
        assert_eq!(up["questions"], input["questions"], "the questions are kept");
        assert_eq!(up["answers"]["Which colour?"], "Blue");
        assert_eq!(up["answers"]["Which sizes?"], "S, L, and XL");
    }

    #[test]
    fn invalid_answers_are_refused() {
        let input = colour_input();
        let r = req(
            QuestionKind::Ask,
            input.clone(),
            parse_questions(&input).unwrap(),
        );
        let one = |sel: &[&str], other: Option<&str>| QuestionAnswer {
            selected: sel.iter().map(|s| s.to_string()).collect(),
            other: other.map(str::to_string),
        };
        // Wrong count, unknown label, two picks on a single-choice question, empty.
        assert!(validate(&r, &[one(&["Red"], None)]).is_err());
        assert!(validate(&r, &[one(&["Green"], None), one(&["S"], None)]).is_err());
        assert!(validate(&r, &[one(&["Red", "Blue"], None), one(&["S"], None)]).is_err());
        assert!(validate(&r, &[one(&[], Some("  ")), one(&["S"], None)]).is_err());
        // Free text alone is an answer.
        assert!(validate(&r, &[one(&[], Some("Green")), one(&["S"], None)]).is_ok());
    }

    #[test]
    fn skip_and_withdraw_deny_with_a_clear_message() {
        let input = colour_input();
        let mut r = req(
            QuestionKind::Ask,
            input.clone(),
            parse_questions(&input).unwrap(),
        );
        r.state = QuestionState::Skipped;
        r.message = Some("busy".into());
        let d = decision_for(&r);
        assert_eq!(d.behavior, Behavior::Deny);
        let m = d.message.unwrap();
        assert!(m.starts_with("The user declined to answer."), "{m}");
        assert!(m.ends_with("The user's note: busy"), "{m}");
        r.state = QuestionState::Cancelled;
        r.message = Some("the core restarted".into());
        let m = decision_for(&r).message.unwrap();
        assert!(m.contains("withdrawn") && m.contains("the core restarted"), "{m}");
    }

    #[test]
    fn plan_approval() {
        let mut r = req(
            QuestionKind::Plan,
            json!({"plan": "1. do it"}),
            vec![plan_question()],
        );
        let approve = QuestionAnswer {
            selected: vec![PLAN_APPROVE.into()],
            other: None,
        };
        r.answers = validate(&r, std::slice::from_ref(&approve)).unwrap();
        r.state = QuestionState::Answered;
        let d = decision_for(&r);
        assert_eq!(d.behavior, Behavior::Allow);
        assert!(d.updated_input.is_none(), "the plan goes back unchanged");
        let both = QuestionAnswer {
            selected: vec![PLAN_APPROVE.into()],
            other: Some("but faster".into()),
        };
        assert!(validate(&r, &[both]).is_err());
        let feedback = QuestionAnswer {
            selected: vec![],
            other: Some("split step 1".into()),
        };
        r.answers = validate(&r, &[feedback]).unwrap();
        let d = decision_for(&r);
        assert_eq!(d.behavior, Behavior::Deny);
        let m = d.message.unwrap();
        assert!(m.contains("did not approve") && m.ends_with("split step 1"), "{m}");
    }
}
