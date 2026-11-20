//! Questions the agent asks the user: Claude Code's `AskUserQuestion` tool and plan
//! approval (`ExitPlanMode`).
//!
//! A question is not a permission. No rule, "always allow for this session" or the
//! backend's classifier ever answers one: it always waits for the user, and the
//! session shows [`crate::SessionState::WaitingAnswer`] meanwhile. Answering hands the
//! answers back to the agent in the form its backend expects; skipping tells the agent
//! the user declined to answer.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::{CardId, ProjectId, QuestionRequestId, SessionId};
use crate::Timestamp;

/// What kind of question.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionKind {
    /// `AskUserQuestion`: one or more multiple-choice questions.
    #[default]
    Ask,
    /// `ExitPlanMode`: the agent presents a plan and waits for approval. One question
    /// with the options `Approve` and `Keep planning`; the free text is feedback.
    Plan,
}

/// State of a question request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionState {
    /// Waiting for the user. The agent is blocked.
    Pending,
    /// The user answered; the answers went to the agent.
    Answered,
    /// The user declined to answer (skip / dismiss); the agent was told so.
    Skipped,
    /// The backend withdrew the question (interrupt, stop, process exit, core
    /// restart). Nobody answered.
    Cancelled,
}

impl QuestionState {
    pub fn is_final(self) -> bool {
        !matches!(self, QuestionState::Pending)
    }
}

/// One choice of a question.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    /// What the user picks, e.g. `Red`. Sent back to the agent verbatim.
    pub label: String,
    /// What the choice means, shown under the label.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// One question, as the agent asked it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    /// The full question, e.g. `Which colour should we use?`. Answers are keyed by it.
    pub question: String,
    /// A short tag for the question, e.g. `Colour` (shown as a chip).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub header: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    /// More than one option may be picked.
    #[serde(default)]
    pub multi_select: bool,
}

/// The user's answer to one question.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    /// Labels of the picked options (at most one unless the question is
    /// `multi_select`).
    #[serde(default)]
    pub selected: Vec<String>,
    /// Free text ("Other"), alone or in addition to the picked options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
}

impl QuestionAnswer {
    /// The answer as one string, the way it goes to the agent: the picked labels and
    /// the free text, joined with `, `.
    pub fn text(&self) -> String {
        let mut parts: Vec<&str> = self
            .selected
            .iter()
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .collect();
        if let Some(o) = self.other.as_deref().map(str::trim) {
            if !o.is_empty() {
                parts.push(o);
            }
        }
        parts.join(", ")
    }

    pub fn is_empty(&self) -> bool {
        self.text().is_empty()
    }
}

/// A question the agent asked, pending or settled.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuestionRequest {
    pub id: QuestionRequestId,
    pub project_id: ProjectId,
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_id: Option<CardId>,
    #[serde(default)]
    pub kind: QuestionKind,
    /// Backend tool name, e.g. `AskUserQuestion`, `ExitPlanMode`.
    pub tool_name: String,
    /// The backend's id for the tool call, when it reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    /// Tool input as the backend sent it.
    pub input: Value,
    /// The questions, in order. Always one for [`QuestionKind::Plan`].
    pub questions: Vec<Question>,
    /// For [`QuestionKind::Plan`]: the plan (markdown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// For [`QuestionKind::Plan`]: where the backend saved the plan, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_file: Option<String>,
    pub state: QuestionState,
    /// One per question, in order, once answered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<QuestionAnswer>,
    /// Skipped: the user's note, if any. Cancelled: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub created: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<Timestamp>,
}

impl QuestionRequest {
    /// One line for lists: the header and question of the first question, or
    /// `Approve the plan?`.
    pub fn summary(&self) -> String {
        match self.kind {
            QuestionKind::Plan => "Approve the plan?".to_string(),
            QuestionKind::Ask => {
                let Some(q) = self.questions.first() else {
                    return "Question".to_string();
                };
                let more = match self.questions.len() {
                    0 | 1 => String::new(),
                    n => format!(" (+{} more)", n - 1),
                };
                format!("{}{more}", q.question.trim())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn answer_text_joins_labels_and_other() {
        let a = QuestionAnswer {
            selected: vec!["Red".into(), "Blue".into()],
            other: Some("  and green ".into()),
        };
        assert_eq!(a.text(), "Red, Blue, and green");
        assert!(!a.is_empty());
        let empty = QuestionAnswer {
            selected: vec![],
            other: Some("   ".into()),
        };
        assert!(empty.is_empty());
    }

    #[test]
    fn request_round_trips_and_summarises() {
        let r = QuestionRequest {
            id: QuestionRequestId::new("q-1"),
            project_id: ProjectId::new("p-1"),
            session_id: SessionId::new("s-1"),
            card_id: None,
            kind: QuestionKind::Ask,
            tool_name: "AskUserQuestion".into(),
            tool_use_id: Some("toolu_1".into()),
            input: json!({"questions": []}),
            questions: vec![
                Question {
                    question: "Which colour?".into(),
                    header: "Colour".into(),
                    options: vec![QuestionOption {
                        label: "Red".into(),
                        description: String::new(),
                    }],
                    multi_select: false,
                },
                Question::default(),
            ],
            plan: None,
            plan_file: None,
            state: QuestionState::Pending,
            answers: vec![],
            message: None,
            created: "2026-11-18T00:00:00.000Z".into(),
            resolved: None,
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["kind"], "ask");
        assert_eq!(v["state"], "pending");
        assert!(v["questions"][0]["options"][0].get("description").is_none());
        assert_eq!(v["questions"][0]["multi_select"], false);
        let back: QuestionRequest = serde_json::from_value(v).unwrap();
        assert_eq!(back, r);
        assert_eq!(r.summary(), "Which colour? (+1 more)");
    }
}
