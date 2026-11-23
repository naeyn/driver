//! JSON-RPC 2.0 envelope.
//!
//! Each line on the socket is exactly one [`Message`]. Batches are not used.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The literal `"2.0"` every message carries.
pub const JSONRPC_VERSION: &str = "2.0";

/// Request id. The core echoes whatever the client sent.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Num(i64),
    Str(String),
}

impl From<i64> for RequestId {
    fn from(n: i64) -> Self {
        RequestId::Num(n)
    }
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestId::Num(n) => write!(f, "{n}"),
            RequestId::Str(s) => f.write_str(s),
        }
    }
}

/// A call that expects a [`Response`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: RequestId,
    pub method: String,
    /// Params object. Methods without params accept `{}`, `null` or a missing field.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

impl Request {
    pub fn new(id: impl Into<RequestId>, method: impl Into<String>, params: Value) -> Self {
        Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }
}

/// A one-way message. The core sends these to subscribed clients.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

impl Notification {
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Notification {
            jsonrpc: JSONRPC_VERSION.into(),
            method: method.into(),
            params,
        }
    }
}

/// Answer to a [`Request`]. Exactly one of `result` and `error` is set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    /// `None` only when the request could not be parsed far enough to read its id.
    pub id: Option<RequestId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: RequestId, result: Value) -> Self {
        Response {
            jsonrpc: JSONRPC_VERSION.into(),
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }
    pub fn err(id: Option<RequestId>, error: RpcError) -> Self {
        Response {
            jsonrpc: JSONRPC_VERSION.into(),
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// JSON-RPC error object.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    /// One of [`ErrorCode`] as an integer.
    pub code: i64,
    pub message: String,
    /// Structured detail. For [`ErrorCode::NotAGitRepo`] this is
    /// [`crate::project::NotAGitRepoData`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        RpcError {
            code: code as i64,
            message: message.into(),
            data: None,
        }
    }
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
    /// The typed code, if it is one this contract defines.
    pub fn kind(&self) -> Option<ErrorCode> {
        ErrorCode::from_i64(self.code)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

/// Error codes. The negative ones are the JSON-RPC standard codes; positive ones are
/// specific to this contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(i64)]
pub enum ErrorCode {
    ParseError = -32700,
    InvalidRequest = -32600,
    MethodNotFound = -32601,
    InvalidParams = -32602,
    InternalError = -32603,
    /// `initialize` was called with a different [`crate::PROTOCOL_VERSION`].
    VersionMismatch = 1001,
    /// The referenced project, card, session, changeset, request or inbox item does
    /// not exist.
    NotFound = 1004,
    /// The folder passed to `project.open` is not inside a git repository. `data` is a
    /// [`crate::project::NotAGitRepoData`]; the client may offer `project.init_git`.
    NotAGitRepo = 1010,
    /// The project is not open in this core. Call `project.open` first.
    ProjectNotOpen = 1011,
    /// The operation is not allowed in the object's current state, e.g. approving a
    /// changeset whose session is still running.
    InvalidState = 1020,
    /// Starting a session would exceed the project's session cap.
    SessionCapReached = 1021,
    /// A Pair session already edits this checkout (one Pair session per checkout).
    CheckoutBusy = 1022,
    /// The changeset no longer merges cleanly; resume its session to update it.
    NotMergeable = 1030,
    /// A git command failed. `message` carries git's output.
    GitError = 1031,
    /// The session worktree has uncommitted changes the operation cannot include.
    /// `data` is a [`crate::review::GitRefusal`] (`paths`, `worktree`).
    WorktreeDirty = 1032,
    /// The changeset conflicts with the target branch; `data.paths` lists the files.
    /// Send it back to its session (`review.resolve_conflicts`) to resolve.
    MergeConflicts = 1033,
    /// Uncommitted changes in the user's checkout touch files the merge would rewrite;
    /// `data.paths`, `data.worktree`. Nothing was changed.
    DirtyOverlap = 1034,
    /// A merge, rebase, cherry-pick or bisect is in progress in `data.worktree`.
    OperationInProgress = 1035,
    /// The target branch moved while merging; nothing was changed, retry.
    ConcurrentUpdate = 1036,
    /// Git could not update the checked-out target (a file is locked or an untracked
    /// file is in the way); `data.worktree`, `data.detail`. Nothing was changed.
    CheckoutBlocked = 1037,
    /// The target already contains the changeset.
    NothingToMerge = 1038,
    /// Removing a branch or worktree would lose work that is not merged.
    UnmergedWork = 1039,
    /// The backend (e.g. the `claude` CLI) failed to start or crashed.
    BackendError = 1040,
    /// A line-level review edit no longer matches the file (it changed since the
    /// client fetched the diff). `data` is a [`crate::review::GitRefusal`] with kind
    /// `stale_edit`, `paths: [path]` and the reason in `detail`. Refetch `review.diff`.
    StaleEdit = 1041,
    /// The caller may not do this (e.g. the agent side trying to set a card Done).
    Forbidden = 1050,
    /// The core is shutting down.
    ShuttingDown = 1060,
    /// The plugin is not active (pending, starting, failed, disabled or invalid);
    /// `data.state` says which.
    PluginNotActive = 1070,
    /// `plugin.toml` is missing or invalid, or the name is not a valid plugin name.
    PluginInvalid = 1071,
    /// `plugin.activate` with a `fingerprint` that no longer matches the folder: the
    /// code changed after the user looked at it. `data.fingerprint` is the current one.
    PluginChanged = 1072,
    /// The plugin's server failed the call: crashed, timed out or answered with a
    /// JSON-RPC error (`message` carries it).
    PluginCallFailed = 1073,
    /// `mcp.approve` with a `fingerprint` that no longer matches the definition.
    /// `data.fingerprint` is the current one.
    McpChanged = 1074,
    /// An external MCP server could not be reached or failed the call (`message`).
    McpFailed = 1075,
    /// A proposal, init output or check/skill/manual write failed validation (bad
    /// target name, size limits, evidence that does not exist, an edit that changes
    /// nothing). `data.problems` is the list of reasons.
    ProposalInvalid = 1080,
    /// The proposal's target changed since it was made (its `base_hash` no longer
    /// matches, the file appeared or disappeared). Nothing was written.
    ProposalStale = 1081,
}

impl ErrorCode {
    pub fn from_i64(code: i64) -> Option<ErrorCode> {
        use ErrorCode::*;
        Some(match code {
            -32700 => ParseError,
            -32600 => InvalidRequest,
            -32601 => MethodNotFound,
            -32602 => InvalidParams,
            -32603 => InternalError,
            1001 => VersionMismatch,
            1004 => NotFound,
            1010 => NotAGitRepo,
            1011 => ProjectNotOpen,
            1020 => InvalidState,
            1021 => SessionCapReached,
            1022 => CheckoutBusy,
            1030 => NotMergeable,
            1031 => GitError,
            1032 => WorktreeDirty,
            1033 => MergeConflicts,
            1034 => DirtyOverlap,
            1035 => OperationInProgress,
            1036 => ConcurrentUpdate,
            1037 => CheckoutBlocked,
            1038 => NothingToMerge,
            1039 => UnmergedWork,
            1040 => BackendError,
            1041 => StaleEdit,
            1050 => Forbidden,
            1060 => ShuttingDown,
            1070 => PluginNotActive,
            1071 => PluginInvalid,
            1072 => PluginChanged,
            1073 => PluginCallFailed,
            1074 => McpChanged,
            1075 => McpFailed,
            1080 => ProposalInvalid,
            1081 => ProposalStale,
            _ => return None,
        })
    }
}

/// Any line on the wire, classified.
#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    Request(Request),
    Notification(Notification),
    Response(Response),
}

/// Loose shape used to classify an incoming line.
#[derive(Deserialize)]
struct RawMessage {
    #[serde(default)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<RequestId>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Value,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    error: Option<RpcError>,
}

impl Message {
    /// Parse one line. A message with `method` is a request (with `id`) or a
    /// notification (without); anything else is a response.
    pub fn parse(line: &str) -> Result<Message, serde_json::Error> {
        let raw: RawMessage = serde_json::from_str(line)?;
        let jsonrpc = raw.jsonrpc.unwrap_or_else(|| JSONRPC_VERSION.into());
        Ok(match (raw.method, raw.id) {
            (Some(method), Some(id)) => Message::Request(Request {
                jsonrpc,
                id,
                method,
                params: raw.params,
            }),
            (Some(method), None) => Message::Notification(Notification {
                jsonrpc,
                method,
                params: raw.params,
            }),
            (None, id) => match raw.error {
                Some(error) => Message::Response(Response {
                    jsonrpc,
                    id,
                    result: None,
                    error: Some(error),
                }),
                None => Message::Response(Response {
                    jsonrpc,
                    id,
                    result: Some(raw.result),
                    error: None,
                }),
            },
        })
    }

    /// Serialize to one line without the trailing newline.
    pub fn to_line(&self) -> String {
        let r = match self {
            Message::Request(m) => serde_json::to_string(m),
            Message::Notification(m) => serde_json::to_string(m),
            Message::Response(m) => serde_json::to_string(m),
        };
        r.expect("JSON-RPC messages always serialize")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classify() {
        let m = Message::parse(
            r#"{"jsonrpc":"2.0","id":1,"method":"card.list","params":{"project_id":"p"}}"#,
        )
        .unwrap();
        assert!(
            matches!(m, Message::Request(ref r) if r.method == "card.list" && r.id == RequestId::Num(1))
        );
        let m = Message::parse(r#"{"jsonrpc":"2.0","method":"event","params":{}}"#).unwrap();
        assert!(matches!(m, Message::Notification(_)));
        let m = Message::parse(r#"{"jsonrpc":"2.0","id":"a","result":null}"#).unwrap();
        assert!(matches!(
            m,
            Message::Response(Response {
                result: Some(Value::Null),
                error: None,
                ..
            })
        ));
        let m = Message::parse(r#"{"jsonrpc":"2.0","id":2,"error":{"code":1004,"message":"no"}}"#)
            .unwrap();
        match m {
            Message::Response(r) => assert_eq!(r.error.unwrap().kind(), Some(ErrorCode::NotFound)),
            _ => panic!(),
        }
    }

    #[test]
    fn roundtrip_line() {
        let r = Request::new(7, "session.send", json!({"session_id": "s", "text": "hi"}));
        let line = Message::Request(r.clone()).to_line();
        assert_eq!(Message::parse(&line).unwrap(), Message::Request(r));
    }
}
