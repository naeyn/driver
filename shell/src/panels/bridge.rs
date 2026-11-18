//! The host side of the MCP Apps bridge ("2026-01-26"), without any web view: classifying what a
//! panel sends, the answers, the host context, and the "nothing before `initialized`" gate.
//!
//! Messages travel view -> proxy frame -> host page -> native IPC -> here, and back the same way.
//! Everything a view asks for is scoped to the panel's own plugin by the caller (`PanelHost`):
//! this module has no notion of other plugins at all.

use serde_json::{Value, json};

pub const PROTOCOL_VERSION: &str = "2026-01-26";

/// JSON-RPC error codes used towards views.
pub mod code {
    /// MCP Apps "denied / policy violation / invalid".
    pub const DENIED: i64 = -32000;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL: i64 = -32603;
}

/// One message from a view (through the proxy), classified.
#[derive(Clone, Debug, PartialEq)]
pub enum FromView {
    Initialize { id: Value, protocol_version: Option<String>, app_name: Option<String> },
    Initialized,
    CallTool { id: Value, name: String, arguments: Value },
    ReadResource { id: Value, uri: String },
    /// `ui/message`: the text parts, joined. Becomes a draft, never a sent message.
    Message { id: Value, text: String },
    OpenLink { id: Value, url: String },
    RequestDisplayMode { id: Value, mode: String },
    Ping { id: Value },
    SizeChanged { width: Option<f64>, height: Option<f64> },
    Log { level: String, logger: Option<String>, data: Value },
    /// The proxy page is ready for the panel's HTML.
    ProxyReady,
    /// The proxy saw the panel's frame leave its document (a blocked navigation shows an error
    /// page there).
    PanelNavigated,
    /// An answer to a request the host sent (`ui/resource-teardown`).
    Response { id: Value, ok: bool },
    /// A request this host does not implement: answered "method not found".
    UnknownRequest { id: Value, method: String },
    UnknownNotification { method: String },
    /// A request with bad params: answered with `INVALID_PARAMS` (`id` is `None` for broken
    /// notifications, which get no answer).
    Invalid { id: Option<Value>, reason: String },
}

fn str_param(params: &Value, key: &str) -> Option<String> {
    params.get(key).and_then(Value::as_str).map(str::to_string)
}

/// The text of a `ui/message` content list (or single block): text parts joined by blank lines.
pub fn message_text(content: &Value) -> Option<String> {
    let blocks: Vec<&Value> = match content {
        Value::Array(v) => v.iter().collect(),
        Value::Object(_) => vec![content],
        _ => return None,
    };
    let parts: Vec<&str> = blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

pub fn classify(msg: &Value) -> FromView {
    if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return FromView::Invalid { id: None, reason: "not JSON-RPC 2.0".into() };
    }
    let id = msg.get("id").filter(|v| !v.is_null()).cloned();
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return match id {
            Some(id) => FromView::Response { ok: msg.get("result").is_some() && msg.get("error").is_none(), id },
            None => FromView::Invalid { id: None, reason: "neither a method nor an id".into() },
        };
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let bad = |id: Option<Value>, why: &str| FromView::Invalid { id, reason: format!("{method}: {why}") };
    match (method, id) {
        ("ui/initialize", Some(id)) => FromView::Initialize {
            id,
            protocol_version: str_param(&params, "protocolVersion"),
            app_name: params.pointer("/appInfo/name").or(params.pointer("/clientInfo/name")).and_then(Value::as_str).map(str::to_string),
        },
        ("tools/call", Some(id)) => match str_param(&params, "name") {
            Some(name) if !name.is_empty() => {
                let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                if !arguments.is_object() {
                    return bad(Some(id), "arguments must be an object");
                }
                FromView::CallTool { id, name, arguments }
            }
            _ => bad(Some(id), "missing tool name"),
        },
        ("resources/read", Some(id)) => match str_param(&params, "uri") {
            Some(uri) if !uri.is_empty() => FromView::ReadResource { id, uri },
            _ => bad(Some(id), "missing uri"),
        },
        ("ui/message", Some(id)) => {
            if params.get("role").and_then(Value::as_str).is_some_and(|r| r != "user") {
                return bad(Some(id), "only role \"user\"");
            }
            match params.get("content").and_then(message_text) {
                Some(text) => FromView::Message { id, text },
                None => bad(Some(id), "no text content"),
            }
        }
        ("ui/open-link", Some(id)) => match str_param(&params, "url") {
            Some(url) => FromView::OpenLink { id, url },
            None => bad(Some(id), "missing url"),
        },
        ("ui/request-display-mode", Some(id)) => FromView::RequestDisplayMode { id, mode: str_param(&params, "mode").unwrap_or_default() },
        ("ping", Some(id)) => FromView::Ping { id },
        ("ui/notifications/initialized", None) => FromView::Initialized,
        ("ui/notifications/size-changed", None) => FromView::SizeChanged {
            width: params.get("width").and_then(Value::as_f64),
            height: params.get("height").and_then(Value::as_f64),
        },
        ("notifications/message", None) => FromView::Log {
            level: str_param(&params, "level").unwrap_or_else(|| "info".into()),
            logger: str_param(&params, "logger"),
            data: params.get("data").cloned().unwrap_or(Value::Null),
        },
        ("ui/notifications/sandbox-proxy-ready", None) => FromView::ProxyReady,
        // Sent by the proxy only (it drops `sandbox-*` messages coming from the panel).
        ("ui/notifications/sandbox-panel-navigated", None) => FromView::PanelNavigated,
        (m, Some(id)) => FromView::UnknownRequest { id, method: m.to_string() },
        (m, None) => FromView::UnknownNotification { method: m.to_string() },
    }
}

/// The error code a view gets for a failed core call (`CoreError.code`, or `None` for transport
/// failures). Policy refusals become MCP Apps "denied"; the rest is not the view's business.
pub fn view_error_code(core_code: Option<i64>) -> i64 {
    match core_code {
        // Not app-visible, plugin not active, plugin changed, needs approval; mock: policy.
        Some(1050 | 1070 | 1071 | 1072 | code::DENIED) => code::DENIED,
        // Not this plugin's tool / unknown tool.
        Some(1004 | code::INVALID_PARAMS) => code::INVALID_PARAMS,
        Some(code::METHOD_NOT_FOUND) => code::METHOD_NOT_FOUND,
        _ => code::INTERNAL,
    }
}

pub fn response(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub fn error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

/// `ui/open-link`: only web links, with a host; everything else is refused before asking.
pub fn checked_link(url: &str) -> Result<String, &'static str> {
    let u = url.trim();
    let lower = u.to_ascii_lowercase();
    let rest = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://")).ok_or("only http and https links")?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() || host.contains('@') {
        return Err("not a plain web address");
    }
    if u.chars().any(|c| c.is_control() || c == ' ') {
        return Err("not a plain web address");
    }
    Ok(u.to_string())
}

/// What the host tells a view about itself and where it is shown.
#[derive(Clone, Debug, PartialEq)]
pub struct HostContext {
    pub dark: bool,
    /// MCP Apps style variables (`--color-background-primary`, ...), from the app theme.
    pub variables: Vec<(&'static str, String)>,
    pub width: f64,
    pub height: f64,
    pub locale: Option<String>,
    pub time_zone: Option<String>,
    /// Driver extension: run the panel's own checks on start (bridge-test fixture).
    pub selftest: bool,
}

impl HostContext {
    pub fn to_json(&self) -> Value {
        let vars: serde_json::Map<String, Value> = self.variables.iter().map(|(k, v)| (k.to_string(), Value::String(v.clone()))).collect();
        let mut v = json!({
            "theme": if self.dark { "dark" } else { "light" },
            "styles": { "variables": vars },
            "displayMode": "inline",
            "availableDisplayModes": ["inline"],
            "containerDimensions": { "width": self.width.round(), "height": self.height.round() },
            "platform": "desktop",
            "userAgent": format!("agentic-driver/{}", env!("CARGO_PKG_VERSION")),
            "deviceCapabilities": { "touch": false, "hover": true },
            "safeAreaInsets": { "top": 0, "right": 0, "bottom": 0, "left": 0 },
        });
        if let Some(l) = &self.locale {
            v["locale"] = json!(l);
        }
        if let Some(t) = &self.time_zone {
            v["timeZone"] = json!(t);
        }
        if self.selftest {
            v["driver"] = json!({ "selftest": true });
        }
        v
    }

    /// The fields that differ from `old` (for `host-context-changed`), or `None` if nothing did.
    pub fn changes_since(&self, old: &HostContext) -> Option<Value> {
        let (new, old) = (self.to_json(), old.to_json());
        let mut out = serde_json::Map::new();
        for (k, v) in new.as_object()? {
            if old.get(k) != Some(v) {
                out.insert(k.clone(), v.clone());
            }
        }
        (!out.is_empty()).then_some(Value::Object(out))
    }
}

pub fn initialize_result(ctx: &HostContext) -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "hostInfo": { "name": "Agentic Driver", "version": env!("CARGO_PKG_VERSION") },
        "hostCapabilities": {
            "openLinks": {},
            "serverTools": {},
            "serverResources": {},
            "logging": {},
            "message": {},
            "sandbox": { "csp": {} },
        },
        "hostContext": ctx.to_json(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Host page loaded; waiting for the proxy to say it is ready.
    AwaitingProxy,
    /// HTML handed to the proxy; waiting for `ui/initialize` and then `initialized`.
    AwaitingInit,
    Initialized,
    /// `ui/resource-teardown` sent; nothing else goes out.
    TearingDown,
}

/// Per-panel bridge state: the phase and the notifications held back until `initialized`.
#[derive(Debug)]
pub struct Bridge {
    pub phase: Phase,
    held: Vec<Value>,
    next_id: i64,
    teardown_id: Option<i64>,
    /// The last context sent (initialize result or a change), to send only differences.
    pub sent_context: Option<HostContext>,
    pub last_size: Option<(Option<f64>, Option<f64>)>,
}

impl Default for Bridge {
    fn default() -> Self {
        Self { phase: Phase::AwaitingProxy, held: Vec::new(), next_id: 1, teardown_id: None, sent_context: None, last_size: None }
    }
}

/// Notifications held while not initialized; older ones are dropped beyond this.
const MAX_HELD: usize = 64;

impl Bridge {
    /// A reload starts over (the page and its view are new).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// A host -> view notification: returned to send now, or held until `initialized`.
    pub fn notify(&mut self, method: &str, params: Value) -> Option<Value> {
        let msg = notification(method, params);
        match self.phase {
            Phase::Initialized => Some(msg),
            Phase::TearingDown => None,
            Phase::AwaitingProxy | Phase::AwaitingInit => {
                if self.held.len() >= MAX_HELD {
                    self.held.remove(0);
                }
                self.held.push(msg);
                None
            }
        }
    }

    /// `ui/notifications/initialized`: the gate opens; held notifications go out in order.
    pub fn initialized(&mut self) -> Vec<Value> {
        if self.phase != Phase::AwaitingInit {
            return Vec::new();
        }
        self.phase = Phase::Initialized;
        std::mem::take(&mut self.held)
    }

    /// The `ui/resource-teardown` request, or `None` if the view never initialized (nothing to
    /// tell it) or teardown already started.
    pub fn teardown(&mut self, reason: &str) -> Option<Value> {
        let was = self.phase;
        self.phase = Phase::TearingDown;
        if was != Phase::Initialized {
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.teardown_id = Some(id);
        Some(json!({ "jsonrpc": "2.0", "id": id, "method": "ui/resource-teardown", "params": { "reason": reason } }))
    }

    /// Whether a view response answers the teardown request.
    pub fn is_teardown_answer(&self, id: &Value) -> bool {
        self.teardown_id.is_some_and(|t| id.as_i64() == Some(t))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(id: i64, method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    #[test]
    fn classifies_view_requests() {
        assert!(matches!(
            classify(&req(1, "ui/initialize", json!({ "protocolVersion": "2026-01-26", "appInfo": { "name": "x" } }))),
            FromView::Initialize { protocol_version: Some(v), app_name: Some(n), .. } if v == "2026-01-26" && n == "x"
        ));
        assert_eq!(
            classify(&req(2, "tools/call", json!({ "name": "echo", "arguments": { "a": 1 } }))),
            FromView::CallTool { id: json!(2), name: "echo".into(), arguments: json!({ "a": 1 }) }
        );
        assert_eq!(classify(&req(3, "tools/call", json!({ "name": "echo" }))), FromView::CallTool { id: json!(3), name: "echo".into(), arguments: json!({}) });
        assert!(matches!(classify(&req(4, "tools/call", json!({ "name": "echo", "arguments": [1] }))), FromView::Invalid { id: Some(_), .. }));
        assert!(matches!(classify(&req(5, "tools/call", json!({}))), FromView::Invalid { id: Some(_), .. }));
        assert_eq!(classify(&req(6, "resources/read", json!({ "uri": "ui://p/x" }))), FromView::ReadResource { id: json!(6), uri: "ui://p/x".into() });
        assert_eq!(classify(&req(7, "ping", json!({}))), FromView::Ping { id: json!(7) });
        assert_eq!(classify(&req(8, "tools/list", json!({}))), FromView::UnknownRequest { id: json!(8), method: "tools/list".into() });
    }

    #[test]
    fn message_takes_text_parts_only() {
        let m = req(1, "ui/message", json!({ "role": "user", "content": [{ "type": "text", "text": "a" }, { "type": "image", "data": "..." }, { "type": "text", "text": " b " }] }));
        assert_eq!(classify(&m), FromView::Message { id: json!(1), text: "a\n\nb".into() });
        let single = req(2, "ui/message", json!({ "role": "user", "content": { "type": "text", "text": "one" } }));
        assert_eq!(classify(&single), FromView::Message { id: json!(2), text: "one".into() });
        assert!(matches!(classify(&req(3, "ui/message", json!({ "role": "user", "content": [] }))), FromView::Invalid { .. }));
        assert!(matches!(classify(&req(4, "ui/message", json!({ "role": "assistant", "content": [{ "type": "text", "text": "x" }] }))), FromView::Invalid { .. }));
    }

    #[test]
    fn classifies_notifications_and_responses() {
        let n = |m: &str, p: Value| json!({ "jsonrpc": "2.0", "method": m, "params": p });
        assert_eq!(classify(&n("ui/notifications/initialized", json!({}))), FromView::Initialized);
        assert_eq!(classify(&n("ui/notifications/sandbox-proxy-ready", json!({}))), FromView::ProxyReady);
        assert_eq!(classify(&n("ui/notifications/sandbox-panel-navigated", json!({}))), FromView::PanelNavigated);
        assert_eq!(classify(&n("ui/notifications/size-changed", json!({ "width": 300, "height": 200.5 }))), FromView::SizeChanged { width: Some(300.0), height: Some(200.5) });
        assert!(matches!(classify(&n("notifications/message", json!({ "level": "error", "data": { "x": 1 } }))), FromView::Log { level, .. } if level == "error"));
        assert_eq!(classify(&n("x/y", json!({}))), FromView::UnknownNotification { method: "x/y".into() });
        assert_eq!(classify(&json!({ "jsonrpc": "2.0", "id": 9, "result": {} })), FromView::Response { id: json!(9), ok: true });
        assert_eq!(classify(&json!({ "jsonrpc": "2.0", "id": 9, "error": { "code": 1 } })), FromView::Response { id: json!(9), ok: false });
        assert!(matches!(classify(&json!({ "id": 1, "method": "ping" })), FromView::Invalid { id: None, .. }));
        assert!(matches!(classify(&json!("hello")), FromView::Invalid { .. }));
    }

    #[test]
    fn nothing_reaches_the_view_before_initialized() {
        let mut b = Bridge::default();
        assert_eq!(b.notify("ui/notifications/tool-input", json!({ "arguments": {} })), None);
        b.phase = Phase::AwaitingInit;
        assert_eq!(b.notify("ui/notifications/tool-result", json!({ "content": [] })), None);
        let flushed = b.initialized();
        assert_eq!(flushed.len(), 2);
        assert_eq!(flushed[0]["method"], "ui/notifications/tool-input");
        assert_eq!(flushed[1]["method"], "ui/notifications/tool-result");
        // Open now: straight through, and a second `initialized` does nothing.
        assert!(b.notify("ui/notifications/host-context-changed", json!({ "theme": "dark" })).is_some());
        assert!(b.initialized().is_empty());
    }

    #[test]
    fn held_notifications_are_bounded() {
        let mut b = Bridge::default();
        for i in 0..(MAX_HELD + 10) {
            b.notify("n", json!({ "i": i }));
        }
        b.phase = Phase::AwaitingInit;
        let flushed = b.initialized();
        assert_eq!(flushed.len(), MAX_HELD);
        assert_eq!(flushed[0]["params"]["i"], 10);
    }

    #[test]
    fn teardown_only_for_initialized_views_and_closes_the_gate() {
        let mut b = Bridge::default();
        assert_eq!(b.teardown("closed"), None);
        let mut b = Bridge { phase: Phase::Initialized, ..Default::default() };
        let t = b.teardown("closed").unwrap();
        assert_eq!(t["method"], "ui/resource-teardown");
        assert!(b.is_teardown_answer(&t["id"]));
        assert_eq!(b.notify("ui/notifications/tool-result", json!({})), None);
        assert_eq!(b.teardown("again"), None);
    }

    #[test]
    fn core_errors_map_to_view_codes() {
        for c in [1050, 1070, 1071, 1072, -32000] {
            assert_eq!(view_error_code(Some(c)), code::DENIED, "{c}");
        }
        assert_eq!(view_error_code(Some(1004)), code::INVALID_PARAMS);
        assert_eq!(view_error_code(Some(-32602)), code::INVALID_PARAMS);
        assert_eq!(view_error_code(Some(-32601)), code::METHOD_NOT_FOUND);
        assert_eq!(view_error_code(Some(1073)), code::INTERNAL);
        assert_eq!(view_error_code(None), code::INTERNAL);
    }

    #[test]
    fn links_must_be_web_addresses() {
        assert_eq!(checked_link("https://example.com/docs"), Ok("https://example.com/docs".into()));
        assert!(checked_link("http://example.com").is_ok());
        for bad in ["file:///C:/x", "javascript:alert(1)", "drv://host/host.html", "https://", "https://user@evil.com", "ms-settings:", "https://a b.com"] {
            assert!(checked_link(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn host_context_and_changes() {
        let ctx = HostContext {
            dark: false,
            variables: vec![("--color-background-primary", "#fff".into())],
            width: 400.4,
            height: 300.0,
            locale: Some("en-US".into()),
            time_zone: Some("Europe/Berlin".into()),
            selftest: false,
        };
        let init = initialize_result(&ctx);
        assert_eq!(init["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(init["hostInfo"]["name"], "Agentic Driver");
        assert_eq!(init["hostContext"]["theme"], "light");
        assert_eq!(init["hostContext"]["containerDimensions"]["width"], 400.0);
        assert_eq!(init["hostContext"]["styles"]["variables"]["--color-background-primary"], "#fff");
        assert!(init["hostContext"].get("driver").is_none());
        let dark = HostContext { dark: true, variables: vec![("--color-background-primary", "#000".into())], ..ctx.clone() };
        let ch = dark.changes_since(&ctx).unwrap();
        assert_eq!(ch["theme"], "dark");
        assert!(ch.get("styles").is_some());
        assert!(ch.get("locale").is_none());
        assert_eq!(ctx.changes_since(&ctx), None);
    }
}
