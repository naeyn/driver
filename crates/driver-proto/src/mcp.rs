//! External MCP servers ("connections", spec "External MCP servers"): configured once,
//! globally or per project, and served to every backend through the `driver` gateway
//! tool as `mcp.<server>.<tool>`.
//!
//! Secret values never cross the wire towards a client or the agent: env and header
//! values reference them as `${secret:NAME}`, `mcp.secret_set` writes one into the OS
//! keychain and nothing reads one back.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ids::{ProjectId, SessionId};
use crate::Timestamp;

/// Where a server definition lives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpScope {
    /// `<appdata>/connections.toml`: every project (each can switch it off).
    Global,
    /// `<appdata>/projects/<id>/connections.toml`: this project only.
    #[default]
    Project,
}

/// How to reach a server. Values of `env` and `headers` may contain `${secret:NAME}`
/// placeholders, resolved from the keychain when connecting (never in `command`,
/// `args` or `url`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpTransport {
    /// A local process speaking newline-delimited JSON-RPC on stdin/stdout.
    Stdio {
        /// Looked up on `PATH` (with `PATHEXT` on Windows, so `npx` finds `npx.cmd`).
        command: String,
        #[serde(default)]
        args: Vec<String>,
        /// Extra environment variables (on top of a minimal base environment).
        #[serde(default)]
        env: BTreeMap<String, String>,
        /// Working directory; relative paths are relative to the project root.
        /// Default: the project root.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    /// MCP streamable HTTP: JSON-RPC POSTed to `url`, answered with JSON or an SSE
    /// stream. `headers` are sent with every request (e.g.
    /// `Authorization: Bearer ${secret:GITHUB_TOKEN}`). No OAuth.
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

impl McpTransport {
    /// Short form for lists: the command line or the URL.
    pub fn summary(&self) -> String {
        match self {
            McpTransport::Stdio { command, args, .. } => {
                let mut s = command.clone();
                for a in args {
                    s.push(' ');
                    s.push_str(a);
                }
                s
            }
            McpTransport::Http { url, .. } => url.clone(),
        }
    }
}

/// A server definition as stored and as `mcp.save` takes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Lowercase letters, digits, `-` and `_`; at most 64 characters.
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub transport: McpTransport,
    /// Global servers: on by default in every project (a project can still switch it
    /// off). Project servers: on or off in this project.
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

/// Where a server stands in one project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpState {
    /// Running (stdio) or handshake done (HTTP); calls go straight through.
    Connected,
    /// Starting or handshaking.
    Connecting,
    /// Configured and enabled but not running: connects on the first call. Its tools
    /// are findable from the cached list.
    Idle,
    /// The last connect or call failed (`error`); the next call tries again.
    Error,
    /// Added by an agent and waiting for the user (`mcp.approve` or the inbox item).
    /// Never started, its tools are not offered.
    Pending,
    /// Switched off in this project.
    Disabled,
}

impl McpState {
    pub fn as_str(self) -> &'static str {
        match self {
            McpState::Connected => "connected",
            McpState::Connecting => "connecting",
            McpState::Idle => "idle",
            McpState::Error => "error",
            McpState::Pending => "pending",
            McpState::Disabled => "disabled",
        }
    }
}

/// One tool of a server as the gateway offers it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolInfo {
    /// Gateway name, `mcp.<server>.<tool>`.
    pub name: String,
    /// The server's own name for it.
    pub tool: String,
    /// First line of the description.
    #[serde(default)]
    pub summary: String,
    /// Estimated tokens of the full definition (`describe`).
    pub est_tokens: u32,
    #[serde(default)]
    pub read_only: bool,
}

/// Whether a secret is in the keychain. The value is never returned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSecret {
    pub name: String,
    pub set: bool,
}

/// A server as seen from one project (`mcp.list`, `mcp.updated`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub project_id: ProjectId,
    pub name: String,
    pub scope: McpScope,
    #[serde(default)]
    pub description: String,
    /// As configured: placeholders, never secret values.
    pub transport: McpTransport,
    /// On in this project (global servers: not switched off here).
    pub enabled: bool,
    pub state: McpState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Tools offered through the gateway (live list, else the cached one).
    #[serde(default)]
    pub tools: Vec<McpToolInfo>,
    /// `tools` came from the cache of an earlier connection.
    #[serde(default)]
    pub tools_cached: bool,
    /// Estimated tokens of all tool definitions (what `describe` of every tool costs;
    /// nothing enters a context until the agent finds and describes a tool).
    #[serde(default)]
    pub est_tokens: u32,
    /// Calls of this server's tools in this project (`tool_usage` events).
    #[serde(default)]
    pub calls: u64,
    /// Estimated tokens of the results those calls returned into contexts.
    #[serde(default)]
    pub result_tokens: u64,
    /// Every `${secret:NAME}` the definition references, and whether it is set.
    #[serde(default)]
    pub secrets: Vec<McpSecret>,
    /// Added by an agent (that session); needs the user's approval until approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<SessionId>,
    /// Hash over the definition (transport, env and header names, referenced
    /// secrets). `mcp.approve` takes the one the user saw.
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Last stderr lines of a stdio server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_tail: Option<String>,
    /// stderr log of a stdio server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    #[serde(default)]
    pub updated: Timestamp,
}

/// Payload of an `mcp_approval` inbox item: what the user approves.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpServerRequest {
    pub name: String,
    pub scope: McpScope,
    #[serde(default)]
    pub description: String,
    pub transport: McpTransport,
    /// Secrets the definition references (by name; the agent never sees values).
    #[serde(default)]
    pub secrets: Vec<McpSecret>,
    pub fingerprint: String,
}

// ---------------------------------------------------------------------------
// method params

/// One server of a project. `scope` picks the definition when a project server and a
/// global one share the name (default: the project's, else the global one).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpRef {
    pub project_id: ProjectId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<McpScope>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct McpListResult {
    pub servers: Vec<McpServerInfo>,
}

/// Add or replace a server definition (by name, in `scope`). A user-saved definition
/// is approved as saved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpSaveParams {
    /// The project the result is seen from (global servers are saved for all).
    pub project_id: ProjectId,
    pub scope: McpScope,
    pub server: McpServerConfig,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpSetEnabledParams {
    pub project_id: ProjectId,
    pub name: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpApproveParams {
    pub project_id: ProjectId,
    pub name: String,
    /// The fingerprint the user saw; refused with `McpChanged` when the definition
    /// changed since. `None` approves the current definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

/// Write a secret into the OS keychain (`driver/mcp/<name>`). The value is write-only.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct McpSecretSetParams {
    /// Letters, digits, `_`, `-`, `.`; at most 64 characters.
    pub name: String,
    pub value: String,
}

impl std::fmt::Debug for McpSecretSetParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpSecretSetParams")
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpSecretRef {
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct McpSecretStatusParams {
    pub names: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct McpSecretStatusResult {
    pub secrets: Vec<McpSecret>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_round_trips() {
        let t = McpTransport::Http {
            url: "https://example.test/mcp".into(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer ${secret:TOKEN}".into())]),
        };
        let j = serde_json::to_value(&t).unwrap();
        assert_eq!(j["type"], "http");
        assert_eq!(serde_json::from_value::<McpTransport>(j).unwrap(), t);
        let s: McpTransport =
            serde_json::from_str(r#"{"type":"stdio","command":"npx"}"#).unwrap();
        assert_eq!(s.summary(), "npx");
    }

    #[test]
    fn secret_value_is_redacted_in_debug() {
        let p = McpSecretSetParams {
            name: "TOKEN".into(),
            value: "hunter2".into(),
        };
        assert!(!format!("{p:?}").contains("hunter2"));
    }
}
