//! Permission requests routed from the backend to the user.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agreement::PermissionRule;
use crate::diff::Diff;
use crate::ids::{CardId, PermissionRequestId, ProjectId, SessionId};
use crate::Timestamp;

/// State of a permission request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionState {
    /// Waiting for the user. The agent is blocked.
    Pending,
    Allowed,
    Denied,
    /// The backend withdrew the request (interrupt, process exit, core restart).
    Cancelled,
}

/// Allow or deny.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Behavior {
    Allow,
    Deny,
}

/// Who made a decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecidedBy {
    User,
    /// A rule of the compiled agreement decided without asking.
    Rule,
    /// The backend's own baseline decided (reported after the fact, e.g. in
    /// Claude's `tool_result_meta`).
    Backend,
}

/// The decision on a request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PermissionDecision {
    pub behavior: Behavior,
    pub decided_by: DecidedBy,
    /// For deny: told to the agent. For allow: ignored.
    #[serde(default)]
    pub message: Option<String>,
    /// Rule that decided (for [`DecidedBy::Rule`]) or that was added for the rest of
    /// the session ("always allow").
    #[serde(default)]
    pub rule: Option<PermissionRule>,
    /// Tool input the user changed before allowing; `None` = unchanged.
    #[serde(default)]
    pub updated_input: Option<Value>,
}

/// A tool call the agent wants to make.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub id: PermissionRequestId,
    pub project_id: ProjectId,
    pub session_id: SessionId,
    #[serde(default)]
    pub card_id: Option<CardId>,
    /// Backend tool name, e.g. `Write`, `Bash`.
    pub tool_name: String,
    /// The backend's id for the tool call, when it reports one.
    #[serde(default)]
    pub tool_use_id: Option<String>,
    /// Tool input as the backend sent it.
    pub input: Value,
    /// One line for lists, e.g. `Write src/main.rs` or `Bash: cargo test`.
    pub summary: String,
    /// Target file for file tools, relative to the workspace when inside it.
    #[serde(default)]
    pub path: Option<String>,
    /// For Edit/Write/MultiEdit: the change as a diff against the file on disk.
    #[serde(default)]
    pub preview: Option<Diff>,
    /// Rule that sent this to the user (`ask`), if any; `None` = default action.
    #[serde(default)]
    pub matched_rule: Option<PermissionRule>,
    /// Rules the user can pick for "always allow for this session", narrowest first.
    #[serde(default)]
    pub suggestions: Vec<PermissionRule>,
    pub state: PermissionState,
    #[serde(default)]
    pub decision: Option<PermissionDecision>,
    pub created: Timestamp,
    #[serde(default)]
    pub resolved: Option<Timestamp>,
}
