//! `driver-core mcp-bridge --session <id> [--socket <name>]`: a stdio MCP server that
//! the backend (Claude Code: `--mcp-config` + `--permission-prompt-tool
//! mcp__driver__permission_prompt`) calls for every tool use its own rules do not
//! settle. Each call is forwarded to the core as `bridge.permission`, which blocks
//! until a rule or the user decides.
//!
//! Wire behaviour (observed with Claude Code 2.1.x, see `docs/claude-adapter-notes.md`):
//! * the client probes with `server/discover` first, then `initialize`
//!   (protocol `2025-11-25`), `notifications/initialized`, `tools/list`;
//! * `tools/call` arguments are `{tool_name, input, tool_use_id}`; the result's first
//!   text content must be JSON `{"behavior":"allow","updatedInput":{..}}` or
//!   `{"behavior":"deny","message":".."}`;
//! * on interrupt the client sends `notifications/cancelled {requestId}`; the bridge
//!   tells the core (`bridge.cancel`) and does not answer the request;
//! * long waits: the per-server `timeout` in the MCP config is set to a day, and the
//!   bridge sends `notifications/progress` every few minutes while the user decides.
//!
//! The bridge never decides anything itself: when the core is unreachable it denies.
//! Logs go to stderr (the CLI ignores them).
//!
//! The bridge also serves the gateway tool `driver` (Claude Code: `mcp__driver__driver`,
//! see [`crate::gateway`]): `{verb: find|describe|call, ...}` is forwarded as
//! `bridge.gateway.*` for this bridge's session only. Errors come back as `isError`
//! results so the agent can read them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use driver_proto::methods::{
    BridgeCancel, BridgeCancelParams, BridgeGatewayCall, BridgeGatewayDescribe,
    BridgeGatewayFind, BridgeGatewayServed, BridgePermission, BridgePermissionParams,
};
use driver_proto::{
    Behavior, GatewayCallParams, GatewayDescribeParams, GatewayFindParams, GatewayServedParams,
    SessionId,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::auth::Secret;
use crate::client::Client;
use driver_proto::methods::CallerRole;
use driver_proto::transport::BRIDGE_SECRET_ENV;

/// MCP server name and tool name (see [`crate::adapter::claude::args`]).
pub const TOOL_NAME: &str = "permission_prompt";
const DEFAULT_PROTOCOL: &str = "2025-06-18";
/// Interval of `notifications/progress` while a request waits for the user.
pub const PROGRESS_EVERY: Duration = Duration::from_secs(5 * 60);

type Out = mpsc::UnboundedSender<String>;

struct State {
    session: SessionId,
    socket: String,
    /// Per-session secret from the core (`DRIVER_BRIDGE_SECRET`).
    secret: Secret,
    client: tokio::sync::Mutex<Option<Arc<Client>>>,
    /// MCP request id (as JSON text) -> tool_use_id of calls in flight.
    inflight: Mutex<HashMap<String, Option<String>>>,
    out: Out,
}

impl State {
    async fn client(&self) -> Option<Arc<Client>> {
        let mut g = self.client.lock().await;
        if let Some(c) = g.as_ref() {
            return Some(c.clone());
        }
        for attempt in 0..5u64 {
            match Client::connect_bridge(&self.socket, self.secret.expose()).await {
                Ok((c, init)) => {
                    if init.role != CallerRole::Bridge {
                        eprintln!(
                            "mcp-bridge: the core did not accept the bridge secret of session {}",
                            self.session
                        );
                    }
                    let c = Arc::new(c);
                    *g = Some(c.clone());
                    return Some(c);
                }
                Err(e) => {
                    eprintln!("mcp-bridge: cannot reach the core on {}: {e}", self.socket);
                    tokio::time::sleep(Duration::from_millis(200 * (attempt + 1))).await;
                }
            }
        }
        None
    }

    async fn reset_client(&self) {
        *self.client.lock().await = None;
    }

    fn send(&self, v: Value) {
        let _ = self.out.send(v.to_string());
    }

    fn reply(&self, id: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn error(&self, id: &Value, code: i64, message: &str) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}));
    }
}

/// Server instructions (part of the standing cost; kept to one line).
pub const INSTRUCTIONS: &str =
    "Agentic Driver. permission_prompt is internal; use the driver tool for board cards, plugins and session info.";

/// The permission-prompt tool as listed.
pub fn tool_schema() -> Value {
    json!({
        "name": TOOL_NAME,
        "description": "Ask the Agentic Driver user (or the project's working agreement) whether a tool call may run.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "tool_name": {"type": "string", "description": "Tool that wants to run"},
                "input": {"type": "object", "description": "Its input"},
                "tool_use_id": {"type": "string"}
            },
            "required": ["tool_name", "input"]
        }
    })
}

/// The `tools/list` answer. Both tools carry `_meta: {"anthropic/alwaysLoad": true}`:
/// when tool search is on, Claude Code defers MCP tools (the model sees only their
/// names until it searches for them) unless a tool asks to be loaded up front. The
/// permission tool must never be deferred, and the driver tool is the session's way
/// to its card. The standing cost estimate (`bridge.gateway.served`) uses the schemas
/// without it: `_meta` is read by the CLI, not part of the model's tool definition.
pub fn listed_tools() -> Value {
    let always = |mut t: Value| {
        t["_meta"] = json!({"anthropic/alwaysLoad": true});
        t
    };
    json!({"tools": [always(tool_schema()), always(crate::gateway::driver_tool_schema())]})
}

/// The text payload Claude Code expects from a permission-prompt tool.
pub fn decision_text(behavior: Behavior, message: Option<&str>, updated_input: &Value) -> String {
    match behavior {
        Behavior::Allow => json!({"behavior": "allow", "updatedInput": updated_input}).to_string(),
        Behavior::Deny => json!({
            "behavior": "deny",
            "message": message.filter(|m| !m.is_empty()).unwrap_or("The user denied this tool call."),
        })
        .to_string(),
    }
}

async fn permission(state: Arc<State>, id: Value, params: Value) {
    let key = id.to_string();
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let tool_name = args
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let input = args.get("input").cloned().unwrap_or(json!({}));
    let tool_use_id = args
        .get("tool_use_id")
        .and_then(Value::as_str)
        .or_else(|| {
            params
                .pointer("/_meta/claudecode~1toolUseId")
                .and_then(Value::as_str)
        })
        .map(str::to_string);
    let progress_token = params.pointer("/_meta/progressToken").cloned();
    state
        .inflight
        .lock()
        .unwrap()
        .insert(key.clone(), tool_use_id.clone());

    // Keep the client's per-call idle timer alive while the user decides.
    let ticker = progress_token.map(|tok| {
        let st = state.clone();
        tokio::spawn(async move {
            let mut n = 0u64;
            loop {
                tokio::time::sleep(PROGRESS_EVERY).await;
                n += 1;
                st.send(json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/progress",
                    "params": {"progressToken": tok, "progress": n, "message": "waiting for the user"}
                }));
            }
        })
    });

    let (behavior, message, updated) = if tool_name.is_empty() {
        (
            Behavior::Deny,
            Some("permission_prompt called without tool_name".to_string()),
            input.clone(),
        )
    } else {
        match state.client().await {
            None => (
                Behavior::Deny,
                Some("Agentic Driver core is not reachable; tool call denied.".into()),
                input.clone(),
            ),
            Some(c) => {
                let p = BridgePermissionParams {
                    session_id: state.session.clone(),
                    tool_name: tool_name.clone(),
                    input: input.clone(),
                    tool_use_id: tool_use_id.clone(),
                };
                match c.call::<BridgePermission>(p).await {
                    Ok(r) => {
                        let upd = r.updated_input.unwrap_or_else(|| input.clone());
                        (r.behavior, r.message, upd)
                    }
                    Err(e) => {
                        if e.rpc().is_none() {
                            state.reset_client().await;
                        }
                        (
                            Behavior::Deny,
                            Some(format!("Agentic Driver could not decide: {e}")),
                            input.clone(),
                        )
                    }
                }
            }
        }
    };
    if let Some(t) = ticker {
        t.abort();
    }
    // A cancelled request gets no answer.
    if state.inflight.lock().unwrap().remove(&key).is_none() {
        return;
    }
    let text = decision_text(behavior, message.as_deref(), &updated);
    state.reply(&id, json!({"content": [{"type": "text", "text": text}]}));
}

fn text_result(text: impl Into<String>, is_error: bool) -> Value {
    let mut r = json!({"content": [{"type": "text", "text": text.into()}]});
    if is_error {
        r["isError"] = json!(true);
    }
    r
}

/// The `driver` tool: forward a verb to the core.
async fn gateway(state: Arc<State>, id: Value, params: Value) {
    let key = id.to_string();
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let tool_use_id = params
        .pointer("/_meta/claudecode~1toolUseId")
        .and_then(Value::as_str)
        .map(str::to_string);
    state
        .inflight
        .lock()
        .unwrap()
        .insert(key.clone(), tool_use_id.clone());
    let verb = args.get("verb").and_then(Value::as_str).unwrap_or("");
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let result = match state.client().await {
        None => text_result("Agentic Driver core is not reachable.", true),
        Some(c) => {
            let session_id = state.session.clone();
            let r = match verb {
                "find" => c
                    .call::<BridgeGatewayFind>(GatewayFindParams {
                        session_id,
                        query: s("query"),
                        limit: args.get("limit").and_then(Value::as_u64).map(|n| n as u32),
                    })
                    .await
                    .map(|r| text_result(crate::gateway::render_find(&s("query"), &r), false)),
                "describe" if !s("tool").is_empty() => c
                    .call::<BridgeGatewayDescribe>(GatewayDescribeParams {
                        session_id,
                        tool: s("tool"),
                    })
                    .await
                    .map(|d| text_result(crate::gateway::render_describe(&d), false)),
                "call" if !s("tool").is_empty() => c
                    .call::<BridgeGatewayCall>(GatewayCallParams {
                        session_id,
                        tool: s("tool"),
                        arguments: args.get("arguments").cloned().unwrap_or(json!({})),
                        tool_use_id: tool_use_id.clone(),
                    })
                    .await
                    .map(|r| {
                        let mut v = json!({"content": r.content});
                        if r.is_error {
                            v["isError"] = json!(true);
                        }
                        if let Some(sc) = r.structured_content {
                            v["structuredContent"] = sc;
                        }
                        v
                    }),
                "describe" | "call" => Ok(text_result(
                    format!("verb {verb:?} needs `tool` (a name from verb \"find\")."),
                    true,
                )),
                other => Ok(text_result(
                    format!(
                        "Unknown verb {other:?}. Use find {{query}}, describe {{tool}} or call {{tool, arguments}}."
                    ),
                    true,
                )),
            };
            match r {
                Ok(v) => v,
                Err(e) => {
                    if e.rpc().is_none() {
                        state.reset_client().await;
                    }
                    let msg = e.rpc().map(|r| r.message.clone()).unwrap_or_else(|| e.to_string());
                    text_result(msg, true)
                }
            }
        }
    };
    // A cancelled request gets no answer.
    if state.inflight.lock().unwrap().remove(&key).is_none() {
        return;
    }
    state.reply(&id, result);
}

/// Tell the core what this bridge listed (standing-cost accounting).
async fn served(state: Arc<State>, tools: Vec<String>) {
    if let Some(c) = state.client().await {
        let p = GatewayServedParams {
            session_id: state.session.clone(),
            tools,
        };
        if let Err(e) = c.call::<BridgeGatewayServed>(p).await {
            eprintln!("mcp-bridge: bridge.gateway.served failed: {e}");
        }
    }
}

async fn cancel(state: Arc<State>, params: Value) {
    let Some(req) = params.get("requestId") else {
        return;
    };
    let removed = state.inflight.lock().unwrap().remove(&req.to_string());
    let Some(tool_use_id) = removed else { return };
    if let Some(c) = state.client().await {
        let p = BridgeCancelParams {
            session_id: state.session.clone(),
            tool_use_id,
        };
        if let Err(e) = c.call::<BridgeCancel>(p).await {
            eprintln!("mcp-bridge: bridge.cancel failed: {e}");
        }
    }
}

fn handle(state: &Arc<State>, msg: Value) {
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let id = msg.get("id").cloned();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    match (method.as_str(), id) {
        ("initialize", Some(id)) => {
            let version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL);
            state.reply(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "agentic-driver", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS
                }),
            );
        }
        ("tools/list", Some(id)) => {
            state.reply(&id, listed_tools());
            tokio::spawn(served(
                state.clone(),
                vec![TOOL_NAME.to_string(), crate::gateway::GATEWAY_TOOL.to_string()],
            ));
        }
        ("tools/call", Some(id)) => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            if name == crate::gateway::GATEWAY_TOOL {
                tokio::spawn(gateway(state.clone(), id, params));
                return;
            }
            if name != TOOL_NAME {
                state.error(&id, -32602, &format!("unknown tool {name}"));
                return;
            }
            tokio::spawn(permission(state.clone(), id, params));
        }
        ("ping", Some(id)) | ("server/discover", Some(id)) => state.reply(&id, json!({})),
        ("resources/list", Some(id)) => state.reply(&id, json!({"resources": []})),
        ("prompts/list", Some(id)) => state.reply(&id, json!({"prompts": []})),
        ("notifications/cancelled", None) => {
            tokio::spawn(cancel(state.clone(), params));
        }
        (_, None) => {} // other notifications
        (m, Some(id)) => state.error(&id, -32601, &format!("method {m} not found")),
    }
}

/// Run the bridge on stdin/stdout until stdin closes.
pub async fn run(session: SessionId, socket: String) -> anyhow::Result<()> {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let secret = std::env::var(BRIDGE_SECRET_ENV).unwrap_or_default();
    if secret.is_empty() {
        eprintln!("mcp-bridge: {BRIDGE_SECRET_ENV} is not set; the core will refuse this bridge");
    }
    let state = Arc::new(State {
        session,
        socket,
        secret: Secret::new(secret),
        client: tokio::sync::Mutex::new(None),
        inflight: Mutex::new(HashMap::new()),
        out: out_tx,
    });
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            let mut b = line.into_bytes();
            b.push(b'\n');
            if stdout.write_all(&b).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    // Connect early so the first prompt does not pay for it (failure is retried).
    {
        let st = state.clone();
        tokio::spawn(async move {
            let _ = st.client().await;
        });
    }
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Array(batch)) => batch.into_iter().for_each(|m| handle(&state, m)),
            Ok(m) => handle(&state, m),
            Err(e) => {
                eprintln!("mcp-bridge: bad message: {e}");
                state.send(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}}));
            }
        }
    }
    // stdin closed: the backend is gone. Withdraw what is still waiting.
    let pending: Vec<Option<String>> = state
        .inflight
        .lock()
        .unwrap()
        .drain()
        .map(|(_, v)| v)
        .collect();
    if !pending.is_empty() {
        if let Some(c) = state.client.lock().await.clone() {
            for tool_use_id in pending {
                let _ = c
                    .call::<BridgeCancel>(BridgeCancelParams {
                        session_id: state.session.clone(),
                        tool_use_id,
                    })
                    .await;
            }
        }
    }
    drop(state);
    let _ = tokio::time::timeout(Duration::from_secs(1), writer).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_tools_are_always_loaded() {
        let list = listed_tools();
        let tools = list["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, [TOOL_NAME, crate::gateway::GATEWAY_TOOL]);
        for t in tools {
            assert_eq!(t["_meta"], json!({"anthropic/alwaysLoad": true}), "{t}");
        }
        assert!(tool_schema().get("_meta").is_none());
    }

    #[test]
    fn decision_payloads() {
        let input = json!({"file_path": "a.txt", "content": "x"});
        let a: Value = serde_json::from_str(&decision_text(Behavior::Allow, None, &input)).unwrap();
        assert_eq!(a["behavior"], "allow");
        assert_eq!(a["updatedInput"], input);
        let d: Value =
            serde_json::from_str(&decision_text(Behavior::Deny, Some("no"), &input)).unwrap();
        assert_eq!(d, json!({"behavior": "deny", "message": "no"}));
        let d: Value = serde_json::from_str(&decision_text(Behavior::Deny, None, &input)).unwrap();
        assert!(d["message"].as_str().unwrap().contains("denied"));
    }
}
