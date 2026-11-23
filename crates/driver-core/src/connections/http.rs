//! MCP streamable HTTP transport (client side), blocking (`ureq`); callers run it on
//! `spawn_blocking`.
//!
//! Each JSON-RPC message is POSTed to the server URL with `Accept: application/json,
//! text/event-stream`. The answer is either one JSON body or an SSE stream that is read
//! until the response with our id arrives. Notifications are answered with 202 and no
//! body. `Mcp-Session-Id` from the `initialize` answer is sent with every later
//! request; a 404 on a request that carried it means the session expired: the client
//! initializes again once and repeats the request. Static headers (e.g.
//! `Authorization: Bearer <token>`) go with every request.
//!
//! Not supported: the optional GET stream for server-initiated messages (so no
//! `tools/list_changed` from HTTP servers; `mcp.reconnect` refreshes the list),
//! answering server requests (sampling, elicitation), OAuth.

use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use super::ConnError;
use crate::plugins::mcp::PROTOCOL_VERSION;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest JSON body or SSE event we accept.
const MAX_BODY: u64 = 32 * 1024 * 1024;

pub struct HttpClient {
    agent: ureq::Agent,
    url: String,
    /// Resolved values (secrets substituted). Never logged.
    headers: Vec<(String, String)>,
    session: Mutex<Option<String>>,
    next_id: AtomicI64,
    /// The `initialize` result.
    pub init: Mutex<Value>,
}

enum PostError {
    /// 404 on a request that carried a session id.
    SessionExpired,
    Other(ConnError),
}

impl From<ConnError> for PostError {
    fn from(e: ConnError) -> Self {
        PostError::Other(e)
    }
}

impl HttpClient {
    /// Connect: `initialize` + `notifications/initialized`.
    pub fn connect(
        url: &str,
        headers: Vec<(String, String)>,
        timeout: Duration,
    ) -> Result<HttpClient, ConnError> {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .user_agent("agentic-driver")
            .build();
        let c = HttpClient {
            agent: config.into(),
            url: url.to_string(),
            headers,
            session: Mutex::new(None),
            next_id: AtomicI64::new(1),
            init: Mutex::new(Value::Null),
        };
        c.initialize(timeout)?;
        Ok(c)
    }

    fn initialize(&self, timeout: Duration) -> Result<(), ConnError> {
        *self.session.lock().unwrap() = None;
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "agentic-driver", "version": env!("CARGO_PKG_VERSION")}
        });
        let r = match self.exchange("initialize", params, timeout) {
            Ok(r) => r,
            Err(PostError::SessionExpired) => {
                return Err(ConnError::Gone("the server refused the session".into()))
            }
            Err(PostError::Other(e)) => return Err(e),
        };
        *self.init.lock().unwrap() = r;
        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        match self.post(&note, None, timeout) {
            Ok(_) => Ok(()),
            Err(PostError::SessionExpired) => {
                Err(ConnError::Gone("the server refused the session".into()))
            }
            Err(PostError::Other(e)) => Err(e),
        }
    }

    /// One request. An expired session is renewed once.
    pub fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, ConnError> {
        match self.exchange(method, params.clone(), timeout) {
            Ok(v) => Ok(v),
            Err(PostError::SessionExpired) => {
                self.initialize(timeout)?;
                match self.exchange(method, params, timeout) {
                    Ok(v) => Ok(v),
                    Err(PostError::SessionExpired) => {
                        Err(ConnError::Gone("the server keeps refusing the session".into()))
                    }
                    Err(PostError::Other(e)) => Err(e),
                }
            }
            Err(PostError::Other(e)) => Err(e),
        }
    }

    fn exchange(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, PostError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let r = self.post(&msg, Some(id), timeout)?;
        let r = r.ok_or_else(|| {
            ConnError::Other("the server answered a request without a response".into())
        })?;
        if let Some(e) = r.get("error") {
            return Err(PostError::Other(ConnError::Rpc {
                code: e.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: e
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("error")
                    .to_string(),
            }));
        }
        Ok(r.get("result").cloned().unwrap_or(Value::Null))
    }

    fn post(&self, msg: &Value, id: Option<i64>, timeout: Duration) -> Result<Option<Value>, PostError> {
        let session = self.session.lock().unwrap().clone();
        let mut req = self
            .agent
            .post(&self.url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        if msg.get("method").and_then(Value::as_str) != Some("initialize") {
            req = req.header("MCP-Protocol-Version", PROTOCOL_VERSION);
        }
        if let Some(s) = &session {
            req = req.header("Mcp-Session-Id", s.as_str());
        }
        for (k, v) in &self.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req.send(msg.to_string()).map_err(|e| ConnError::from_ureq(&e))?;
        let status = resp.status().as_u16();
        if let Some(s) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session.lock().unwrap() = Some(s.to_string());
        }
        if status == 404 && session.is_some() {
            return Err(PostError::SessionExpired);
        }
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut body = resp.into_body();
        if status >= 400 {
            let text = body
                .with_config()
                .limit(4096)
                .read_to_string()
                .unwrap_or_default();
            let hint = if status == 401 || status == 403 {
                " (check the headers and their secrets; OAuth is not supported)"
            } else {
                ""
            };
            return Err(PostError::Other(ConnError::Other(format!(
                "HTTP {status}{hint}: {}",
                crate::util::one_line(&text, 200)
            ))));
        }
        let Some(id) = id else {
            // A notification: 202 Accepted, nothing to read.
            return Ok(None);
        };
        if status == 202 || status == 204 {
            return Err(PostError::Other(ConnError::Other(format!(
                "HTTP {status} without a response"
            ))));
        }
        let reader = body.with_config().limit(MAX_BODY).reader();
        if content_type.starts_with("text/event-stream") {
            read_sse(reader, id).map(Some).map_err(PostError::Other)
        } else {
            let mut text = String::new();
            BufReader::new(reader)
                .read_to_string(&mut text)
                .map_err(|e| ConnError::Gone(format!("reading the answer failed: {e}")))?;
            let v: Value = serde_json::from_str(&text).map_err(|e| {
                ConnError::Other(format!("the answer is not JSON ({e}): {}", crate::util::one_line(&text, 120)))
            })?;
            find_response(v, id)
                .map(Some)
                .ok_or_else(|| PostError::Other(ConnError::Other("no response with our id".into())))
        }
    }

    /// End the session (best effort).
    pub fn close(&self) {
        let Some(s) = self.session.lock().unwrap().take() else { return };
        let mut req = self
            .agent
            .delete(&self.url)
            .config()
            .timeout_global(Some(Duration::from_secs(3)))
            .build()
            .header("Mcp-Session-Id", s.as_str())
            .header("MCP-Protocol-Version", PROTOCOL_VERSION);
        for (k, v) in &self.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let _ = req.call();
    }
}

/// The response with `id` in a JSON body (one message or a batch).
fn find_response(v: Value, id: i64) -> Option<Value> {
    match v {
        Value::Array(items) => items.into_iter().find(|m| is_response(m, id)),
        m if is_response(&m, id) => Some(m),
        _ => None,
    }
}

fn is_response(m: &Value, id: i64) -> bool {
    m.get("id").and_then(Value::as_i64) == Some(id)
        && (m.get("result").is_some() || m.get("error").is_some())
}

/// Read SSE events until the one carrying the response with `id`.
fn read_sse(reader: impl Read, id: i64) -> Result<Value, ConnError> {
    let mut lines = BufReader::new(reader);
    let mut data = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = lines
            .read_line(&mut line)
            .map_err(|e| ConnError::Gone(format!("the event stream broke: {e}")))?;
        let eof = n == 0;
        let l = line.trim_end_matches(['\r', '\n']);
        if eof || l.is_empty() {
            if !data.is_empty() {
                if let Ok(v) = serde_json::from_str::<Value>(&data) {
                    if let Some(r) = find_response(v, id) {
                        return Ok(r);
                    }
                }
                data.clear();
            }
            if eof {
                return Err(ConnError::Gone(
                    "the event stream ended without a response".into(),
                ));
            }
            continue;
        }
        if let Some(d) = l.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(d.strip_prefix(' ').unwrap_or(d));
        }
        // `event:`, `id:`, `retry:` and comments are not needed.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::Arc;

    /// A tiny HTTP/1.1 server: answers each POST by `respond(body, session_header)`
    /// -> (status, content type, extra headers, body). Records request heads.
    fn serve(
        respond: impl Fn(&Value, Option<&str>) -> (u16, &'static str, Vec<(String, String)>, String)
            + Send
            + Sync
            + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = heads.clone();
        std::thread::spawn(move || {
            for stream in l.incoming() {
                let Ok(mut s) = stream else { break };
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut head = String::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0u8; len];
                let _ = r.read_exact(&mut body);
                seen.lock().unwrap().push(head.clone());
                let session = head
                    .lines()
                    .find_map(|l| {
                        let low = l.to_ascii_lowercase();
                        low.starts_with("mcp-session-id:")
                            .then(|| l["mcp-session-id:".len()..].trim().to_string())
                    });
                let msg: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let (status, ct, extra, text) = respond(&msg, session.as_deref());
                let mut out = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    text.len()
                );
                for (k, v) in extra {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str("\r\n");
                out.push_str(&text);
                let _ = s.write_all(out.as_bytes());
            }
        });
        (format!("http://{addr}/mcp"), heads)
    }

    fn reply(msg: &Value, result: Value) -> String {
        json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}).to_string()
    }

    #[test]
    fn json_and_sse_answers_with_session_and_headers() {
        let (url, heads) = serve(|msg, _session| {
            let method = msg["method"].as_str().unwrap_or("");
            match method {
                "initialize" => (
                    200,
                    "application/json",
                    vec![("Mcp-Session-Id".into(), "sess-1".into())],
                    reply(msg, json!({"protocolVersion": PROTOCOL_VERSION, "capabilities": {"tools": {}}})),
                ),
                "notifications/initialized" => (202, "text/plain", vec![], String::new()),
                "tools/list" => (
                    200,
                    "application/json",
                    vec![],
                    reply(msg, json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]})),
                ),
                "tools/call" => {
                    // SSE: a notification first, then the response, split over lines.
                    let note = json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {}});
                    let r = reply(msg, json!({"content": [{"type": "text", "text": "hi"}]}));
                    let (a, b) = r.split_at(r.find(',').unwrap() + 1);
                    let body = format!(": keepalive\n\nevent: message\ndata: {note}\n\ndata: {a}\ndata: {b}\n\n");
                    (200, "text/event-stream", vec![], body)
                }
                _ => (400, "text/plain", vec![], "nope".into()),
            }
        });
        let c = HttpClient::connect(
            &url,
            vec![("Authorization".into(), "Bearer tok".into())],
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(c.init.lock().unwrap()["capabilities"]["tools"], json!({}));
        let tools = c.request("tools/list", json!({}), Duration::from_secs(5)).unwrap();
        assert_eq!(tools["tools"][0]["name"], "echo");
        let r = c
            .request("tools/call", json!({"name": "echo", "arguments": {}}), Duration::from_secs(5))
            .unwrap();
        assert_eq!(r["content"][0]["text"], "hi");
        let heads = heads.lock().unwrap();
        assert!(heads.iter().all(|h| h.contains("authorization: Bearer tok") || h.contains("Authorization: Bearer tok")), "{heads:?}");
        // Every request after initialize carries the session.
        assert!(!heads[0].to_ascii_lowercase().contains("mcp-session-id"));
        assert!(heads[1..].iter().all(|h| h.to_ascii_lowercase().contains("mcp-session-id: sess-1")), "{heads:?}");
    }

    #[test]
    fn expired_session_reinitializes_once() {
        let inits = Arc::new(AtomicI64::new(0));
        let n = inits.clone();
        let (url, _) = serve(move |msg, session| {
            let method = msg["method"].as_str().unwrap_or("");
            match method {
                "initialize" => {
                    let k = n.fetch_add(1, Ordering::SeqCst) + 1;
                    (
                        200,
                        "application/json",
                        vec![("Mcp-Session-Id".into(), format!("s{k}"))],
                        reply(msg, json!({"capabilities": {}})),
                    )
                }
                "notifications/initialized" => (202, "text/plain", vec![], String::new()),
                // Only the second session is known.
                _ if session == Some("s2") => (200, "application/json", vec![], reply(msg, json!({"ok": true}))),
                _ => (404, "text/plain", vec![], "unknown session".into()),
            }
        });
        let c = HttpClient::connect(&url, vec![], Duration::from_secs(5)).unwrap();
        let r = c.request("ping", json!({}), Duration::from_secs(5)).unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(inits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn errors_are_reported() {
        let (url, _) = serve(|msg, _| match msg["method"].as_str().unwrap_or("") {
            "initialize" => (401, "text/plain", vec![], "bad token".into()),
            _ => (500, "text/plain", vec![], String::new()),
        });
        let e = match HttpClient::connect(&url, vec![], Duration::from_secs(5)) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("connected"),
        };
        assert!(e.contains("HTTP 401") && e.contains("OAuth"), "{e}");

        let (url, _) = serve(|msg, _| match msg["method"].as_str().unwrap_or("") {
            "initialize" => (200, "application/json", vec![], reply(msg, json!({}))),
            "notifications/initialized" => (202, "text/plain", vec![], String::new()),
            _ => (
                200,
                "application/json",
                vec![],
                json!({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": "no such method"}}).to_string(),
            ),
        });
        let c = HttpClient::connect(&url, vec![], Duration::from_secs(5)).unwrap();
        match c.request("x", json!({}), Duration::from_secs(5)) {
            Err(ConnError::Rpc { code, .. }) => assert_eq!(code, -32601),
            other => panic!("{other:?}"),
        }
    }
}
