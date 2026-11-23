//! External MCP servers ("connections", spec milestone M2).
//!
//! A server is defined once, globally or for one project ([`config`]), and served to
//! every backend through the core's single `driver` gateway tool as
//! `mcp.<server>.<tool>`: its tools stay out of the context until an agent finds and
//! describes them, and the gateway's result budget (spill) and `tool_usage`
//! accounting (source `mcp:<server>`) apply like for any other tool.
//!
//! Transports: stdio (the plugin client, [`crate::plugins::mcp`]) and streamable HTTP
//! ([`http`]) with static headers. OAuth is not supported (deferred): servers that
//! need it can only be used with a token in a header.
//!
//! Lifecycle per project ([`Host`]): on open, every enabled server's tools are
//! registered from the cache of its last connection (`mcp-cache/<name>.json`, keyed by
//! the definition's fingerprint) without starting anything; a server without a cache
//! connects in the background. Otherwise a server connects on its first call. A
//! server that exits or drops the connection is reconnected by the next call; a
//! `tools/list_changed` notification (stdio) refreshes the list. Closing the project
//! or the core stops every server.
//!
//! Secrets: env and header values may contain `${secret:NAME}`, resolved from the OS
//! keychain ([`crate::secrets`]) when connecting. Values never reach a client, an
//! event, a log or an agent.
//!
//! Trust: servers added by an agent (`mcp.add`) wait as *pending* with an inbox item
//! (`mcp_approval`) until the user approves the exact definition (fingerprint); a
//! pending server never starts and offers no tools. Agents name secrets, never
//! values.

pub mod config;
pub mod http;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use driver_proto::methods::Empty;
use driver_proto::notifications::{McpRemoved, McpUpdated};
use driver_proto::{
    ErrorCode, InboxAction, InboxKind, McpApproveParams, McpRef, McpSaveParams, McpScope,
    McpSecret, McpSecretRef, McpSecretSetParams, McpSecretStatusParams, McpSecretStatusResult,
    McpServerInfo, McpServerRequest, McpSetEnabledParams, McpState, McpToolInfo, McpTransport,
    SessionId,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::gateway::{self, Access, CallCtx, ToolDef, ToolOutput, ToolSource};
use crate::plugins::mcp::{self, ServerEvent};
use crate::{inbox, secrets, util};

pub use config::Server;

const MAX_PAGES: usize = 20;

/// Variables a stdio server gets from the core's environment on top of
/// [`mcp::BASE_ENV`] (package runners such as `npx` and `uvx` need them).
const PASS_ENV: &[&str] = &[
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "HOMEDRIVE",
    "HOMEPATH",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "OS",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "SSL_CERT_FILE",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
];

/// Why talking to a server failed.
#[derive(Clone, Debug, PartialEq)]
pub enum ConnError {
    /// The server answered with a JSON-RPC error.
    Rpc { code: i64, message: String },
    Timeout(Duration),
    /// The connection is gone (process exited, network error); the next call
    /// reconnects.
    Gone(String),
    Other(String),
}

impl std::fmt::Display for ConnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnError::Rpc { code, message } => write!(f, "{message} (MCP error {code})"),
            ConnError::Timeout(d) => write!(f, "no answer within {} s", d.as_secs()),
            ConnError::Gone(e) | ConnError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl ConnError {
    pub fn from_mcp(e: mcp::McpError) -> ConnError {
        match e {
            mcp::McpError::Rpc { code, message } => ConnError::Rpc { code, message },
            mcp::McpError::Timeout(d) => ConnError::Timeout(d),
            mcp::McpError::Closed => ConnError::Gone("the server exited".into()),
            mcp::McpError::Spawn(e) => ConnError::Other(e),
        }
    }

    pub fn from_ureq(e: &ureq::Error) -> ConnError {
        match e {
            ureq::Error::Timeout(_) => ConnError::Other(format!("no answer in time ({e})")),
            ureq::Error::Io(_) | ureq::Error::ConnectionFailed | ureq::Error::HostNotFound => {
                ConnError::Gone(format!("cannot reach the server: {e}"))
            }
            _ => ConnError::Other(e.to_string()),
        }
    }

    fn is_gone(&self) -> bool {
        matches!(self, ConnError::Gone(_))
    }
}

/// A live connection.
#[derive(Clone)]
enum Client {
    Stdio(Arc<mcp::Server>),
    Http(Arc<http::HttpClient>),
}

impl Client {
    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, ConnError> {
        match self {
            Client::Stdio(s) => s
                .request(method, params, timeout)
                .await
                .map_err(ConnError::from_mcp),
            Client::Http(h) => {
                let (h, m) = (h.clone(), method.to_string());
                tokio::task::spawn_blocking(move || h.request(&m, params, timeout))
                    .await
                    .map_err(|e| ConnError::Other(e.to_string()))?
            }
        }
    }

    /// `tools/list`, every page.
    async fn list_tools(&self) -> Result<Vec<Value>, ConnError> {
        if let Client::Stdio(s) = self {
            return s.list_tools().await.map_err(ConnError::from_mcp);
        }
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let r = self.request("tools/list", params, mcp::LIST_TIMEOUT).await?;
            if let Some(items) = r.get("tools").and_then(Value::as_array) {
                out.extend(items.iter().cloned());
            }
            cursor = r
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    fn close(&self) {
        match self {
            Client::Stdio(s) => s.kill(),
            Client::Http(h) => {
                let h = h.clone();
                if tokio::runtime::Handle::try_current().is_ok() {
                    tokio::task::spawn_blocking(move || h.close());
                }
            }
        }
    }

    fn pid(&self) -> Option<u32> {
        match self {
            Client::Stdio(s) => s.pid(),
            Client::Http(_) => None,
        }
    }
}

/// Runtime state of one active (enabled, approved) server.
#[derive(Default)]
struct Conn {
    /// The definition this state belongs to.
    fingerprint: String,
    client: Option<Client>,
    connecting: bool,
    error: Option<String>,
    /// Raw MCP tool definitions (live, or from the cache).
    tools: Vec<Value>,
    tools_cached: bool,
    /// Unique per connection attempt series; results of an older one are dropped.
    gen: u64,
    /// stderr of a stdio server that exited.
    tail: Option<String>,
}

static GEN: AtomicU64 = AtomicU64::new(1);

fn next_gen() -> u64 {
    GEN.fetch_add(1, Ordering::Relaxed)
}

/// The project's external servers.
#[derive(Default)]
pub struct Host {
    conns: Mutex<BTreeMap<String, Conn>>,
    /// Serializes connecting per server.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    closed: AtomicBool,
}

impl Host {
    pub fn new() -> Host {
        Host::default()
    }

    /// Stop every server (project or core closing).
    pub fn stop_all(&self, p: &ProjectCtx) {
        self.closed.store(true, Ordering::SeqCst);
        let mut g = self.conns.lock().unwrap();
        for (name, c) in g.iter_mut() {
            if let Some(cl) = c.client.take() {
                cl.close();
            }
            p.tools.unregister_source(&source(name));
        }
        g.clear();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

fn source(name: &str) -> ToolSource {
    ToolSource::Mcp(name.to_string())
}

fn active(s: &Server) -> bool {
    s.enabled && !s.entry.pending
}

// ---------------------------------------------------------------------------
// tools

/// `mcp.<server>.<tool>`; characters a gateway name cannot have become `_`.
pub fn tool_name(server: &str, tool: &str) -> String {
    let t: String = tool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut n = format!("mcp.{server}.{t}");
    n.truncate(128);
    n
}

/// Gateway definitions of a server's tools, with the server's own tool names.
fn defs(server: &str, tools: &[Value]) -> Vec<(String, ToolDef)> {
    let mut out = Vec::new();
    for raw in tools {
        let Some(tool) = raw.get("name").and_then(Value::as_str) else {
            continue;
        };
        let read_only = raw
            .pointer("/annotations/readOnlyHint")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let description = raw
            .get("description")
            .and_then(Value::as_str)
            .filter(|d| !d.trim().is_empty())
            .or_else(|| raw.get("title").and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| format!("Tool {tool} of the MCP server {server}."));
        let schema = raw
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object"}));
        let (srv, t) = (server.to_string(), tool.to_string());
        let mut def = ToolDef::new(
            &tool_name(server, tool),
            &description,
            schema,
            gateway::handler(move |cx, args| call_tool(cx, srv.clone(), t.clone(), args)),
        )
        .source(source(server))
        .access(if read_only { Access::Any } else { Access::Editing });
        if read_only {
            def = def.read_only();
        }
        out.push((tool.to_string(), def));
    }
    out
}

pub fn tool_defs(server: &str, tools: &[Value]) -> Vec<ToolDef> {
    defs(server, tools).into_iter().map(|(_, d)| d).collect()
}

fn register(p: &ProjectCtx, name: &str, tools: &[Value]) {
    p.tools.replace_source(&source(name), tool_defs(name, tools));
}

fn failed(server: &str, e: &str) -> CoreError {
    CoreError::new(ErrorCode::McpFailed, format!("MCP server {server}: {e}"))
}

/// A gateway call of an external tool.
async fn call_tool(cx: CallCtx, server: String, tool: String, args: Value) -> CoreResult<ToolOutput> {
    let (client, gen) = connect(&cx.app, &cx.project, &server)
        .await
        // Only the first line: a stderr tail (which may echo anything) stays with the user.
        .map_err(|e| failed(&server, e.lines().next().unwrap_or("")))?;
    let r = client
        .request(
            "tools/call",
            json!({"name": tool, "arguments": args}),
            mcp::CALL_TIMEOUT,
        )
        .await;
    match r {
        Ok(r) => Ok(ToolOutput {
            content: r
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            is_error: r.get("isError").and_then(Value::as_bool).unwrap_or(false),
            structured: r.get("structuredContent").cloned(),
        }),
        Err(e) => {
            if e.is_gone() {
                // Not retried (the call may have run); the next call reconnects.
                drop_client(&cx.app, &cx.project, &server, gen, Some(e.to_string()));
            }
            Err(failed(&server, &e.to_string()))
        }
    }
}

// ---------------------------------------------------------------------------
// cache

fn cache_path(app: &App, p: &ProjectCtx, name: &str) -> PathBuf {
    app.paths.mcp_cache(&p.id).join(format!("{name}.json"))
}

fn read_cache(app: &App, p: &ProjectCtx, name: &str, fingerprint: &str) -> Option<Vec<Value>> {
    let text = std::fs::read_to_string(cache_path(app, p, name)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    if v.get("fingerprint").and_then(Value::as_str) != Some(fingerprint) {
        return None;
    }
    v.get("tools").and_then(Value::as_array).cloned()
}

fn write_cache(app: &App, p: &ProjectCtx, name: &str, fingerprint: &str, tools: &[Value]) {
    let path = cache_path(app, p, name);
    let text = json!({"fingerprint": fingerprint, "tools": tools}).to_string();
    if let Err(e) = crate::project::write_atomic(&path, &text) {
        tracing::warn!("cannot write {}: {e}", path.display());
    }
}

// ---------------------------------------------------------------------------
// lifecycle

/// Project opened: register cached tools, connect servers without a cache.
pub fn open(app: &Arc<App>, p: &Arc<ProjectCtx>) {
    sync(app, p);
}

/// Bring the runtime state in line with the definitions: stop servers that are gone,
/// switched off or changed; register (cached) tools of new ones. Publishes
/// `mcp.updated` for every server and `mcp.removed` for vanished ones.
pub fn sync(app: &Arc<App>, p: &Arc<ProjectCtx>) {
    if p.mcp.is_closed() {
        return;
    }
    let servers = config::servers(app, p);
    let mut connect_now = Vec::new();
    let mut gone = Vec::new();
    {
        let mut g = p.mcp.conns.lock().unwrap();
        let names: Vec<String> = g.keys().cloned().collect();
        for name in names {
            let keep = servers.iter().any(|s| {
                s.name == name && active(s) && g.get(&name).is_some_and(|c| c.fingerprint == s.fingerprint())
            });
            if keep {
                continue;
            }
            if let Some(mut c) = g.remove(&name) {
                if let Some(cl) = c.client.take() {
                    cl.close();
                }
            }
            p.tools.unregister_source(&source(&name));
            if !servers.iter().any(|s| s.name == name) {
                gone.push(name);
            }
        }
        for s in servers.iter().filter(|s| active(s)) {
            if g.contains_key(&s.name) {
                continue;
            }
            let fp = s.fingerprint();
            let mut c = Conn {
                fingerprint: fp.clone(),
                gen: next_gen(),
                ..Default::default()
            };
            match read_cache(app, p, &s.name, &fp) {
                Some(tools) => {
                    register(p, &s.name, &tools);
                    c.tools = tools;
                    c.tools_cached = true;
                }
                None => {
                    c.connecting = true;
                    connect_now.push(s.name.clone());
                }
            }
            g.insert(s.name.clone(), c);
        }
    }
    for name in gone {
        app.bus.publish::<McpRemoved>(
            Some(&p.id),
            None,
            &McpRef {
                project_id: p.id.clone(),
                name,
                scope: None,
            },
        );
    }
    let usage = usage(p);
    for s in &servers {
        let i = info(app, p, s, &usage);
        app.bus.publish::<McpUpdated>(Some(&p.id), None, &i);
    }
    for name in connect_now {
        let (app, p) = (app.clone(), p.clone());
        tokio::spawn(async move {
            if let Err(e) = connect(&app, &p, &name).await {
                tracing::info!(project = %p.id, "MCP server {name}: {e}");
            }
        });
    }
}

/// [`sync`] in every open project (a global definition changed).
pub fn sync_all(app: &Arc<App>) {
    for p in app.open_projects() {
        sync(app, &p);
    }
}

/// The live client, connecting first when there is none.
async fn connect(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str) -> Result<(Client, u64), String> {
    let lock = p
        .mcp
        .locks
        .lock()
        .unwrap()
        .entry(name.to_string())
        .or_default()
        .clone();
    let _guard = lock.lock().await;
    let (gen, fp) = {
        let mut g = p.mcp.conns.lock().unwrap();
        let Some(c) = g.get_mut(name) else {
            return Err("not enabled in this project".into());
        };
        if let Some(cl) = &c.client {
            return Ok((cl.clone(), c.gen));
        }
        c.connecting = true;
        (c.gen, c.fingerprint.clone())
    };
    if p.mcp.is_closed() {
        return Err("the project is closing".into());
    }
    publish(app, p, name);
    let result = match config::server(app, p, name) {
        Some(s) if active(&s) && s.fingerprint() == fp => start_client(app, p, &s, gen).await,
        _ => Err("the definition changed; try again".to_string()),
    };
    let result = match result {
        Ok(client) => match client.list_tools().await {
            Ok(tools) => Ok((client, tools)),
            Err(e) => {
                client.close();
                Err(format!("listing tools failed: {e}"))
            }
        },
        Err(e) => Err(e),
    };
    let out = {
        let mut g = p.mcp.conns.lock().unwrap();
        let closed = p.mcp.is_closed();
        match (g.get_mut(name), result) {
            (Some(c), Ok((client, tools))) if c.gen == gen && !closed => {
                c.client = Some(client.clone());
                c.connecting = false;
                c.error = None;
                c.tail = None;
                register(p, name, &tools);
                write_cache(app, p, name, &c.fingerprint, &tools);
                c.tools = tools;
                c.tools_cached = false;
                Ok((client, gen))
            }
            (_, Ok((client, _))) => {
                client.close();
                Err("switched off or changed while connecting".to_string())
            }
            (Some(c), Err(e)) if c.gen == gen => {
                c.connecting = false;
                c.error = Some(e.clone());
                Err(e)
            }
            (_, Err(e)) => Err(e),
        }
    };
    publish(app, p, name);
    out
}

/// Start the process or open the HTTP session, with secrets substituted.
async fn start_client(app: &Arc<App>, p: &Arc<ProjectCtx>, s: &Server, gen: u64) -> Result<Client, String> {
    let lookup = |n: &str| secrets::store().get(n);
    match &s.entry.transport {
        McpTransport::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            let mut extra = Vec::new();
            for (k, v) in env {
                extra.push((k.clone(), secrets::resolve(v, &lookup)?));
            }
            let dir = match cwd {
                Some(c) if !c.trim().is_empty() => {
                    let c = Path::new(c.trim());
                    if c.is_absolute() {
                        c.to_path_buf()
                    } else {
                        p.root.join(c)
                    }
                }
                _ => p.root.clone(),
            };
            let program = find_program(command.trim(), &dir);
            let spec = mcp::Spec {
                name: format!("mcp:{}", s.name),
                dir,
                command: program.to_string_lossy().to_string(),
                args: args.clone(),
                cwd: None,
                env: PASS_ENV.iter().map(|v| v.to_string()).collect(),
                extra_env: extra,
                log: log_path(app, p, &s.name),
            };
            let (tx, rx) = mpsc::unbounded_channel();
            let server = mcp::start(&spec, tx).await.map_err(|(e, tail)| {
                let tail = tail.trim();
                if tail.is_empty() {
                    e.to_string()
                } else {
                    format!("{e}\n{}", util::truncate(tail, 1500))
                }
            })?;
            watch_events(app, p, &s.name, gen, rx);
            Ok(Client::Stdio(server))
        }
        McpTransport::Http { url, headers } => {
            let mut hs = Vec::new();
            for (k, v) in headers {
                hs.push((k.clone(), secrets::resolve(v, &lookup)?));
            }
            let url = url.trim().to_string();
            let c = tokio::task::spawn_blocking(move || {
                http::HttpClient::connect(&url, hs, mcp::INIT_TIMEOUT)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            Ok(Client::Http(Arc::new(c)))
        }
    }
}

fn log_path(app: &App, p: &ProjectCtx, name: &str) -> PathBuf {
    app.paths.mcp_logs(&p.id).join(format!("{name}.log"))
}

/// A bare command is looked up on `PATH`, on Windows with every `PATHEXT` extension
/// (so `npx` finds `npx.cmd`); a relative path is relative to `dir`.
pub fn find_program(command: &str, dir: &Path) -> PathBuf {
    let p = Path::new(command);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if command.contains('/') || command.contains('\\') || command.starts_with('.') {
        return dir.join(p);
    }
    let exts: Vec<String> = if cfg!(windows) {
        let mut v = vec![String::new()];
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        v.extend(pathext.split(';').filter(|e| !e.is_empty()).map(str::to_string));
        // A name without extension is only taken when it already has one.
        if p.extension().is_none() {
            v.remove(0);
        }
        v
    } else {
        vec![String::new()]
    };
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            for e in &exts {
                let c = d.join(format!("{command}{e}"));
                if c.is_file() {
                    return c;
                }
            }
        }
    }
    p.to_path_buf()
}

fn watch_events(
    app: &Arc<App>,
    p: &Arc<ProjectCtx>,
    name: &str,
    gen: u64,
    mut rx: mpsc::UnboundedReceiver<ServerEvent>,
) {
    let (wa, wp, name) = (Arc::downgrade(app), Arc::downgrade(p), name.to_string());
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            let (Some(app), Some(p)) = (wa.upgrade(), wp.upgrade()) else {
                break;
            };
            match ev {
                ServerEvent::ToolsChanged => refresh_tools(&app, &p, &name, gen).await,
                ServerEvent::ResourcesChanged => {}
                ServerEvent::Exited { status } => {
                    on_exit(&app, &p, &name, gen, &status);
                    break;
                }
            }
        }
    });
}

async fn refresh_tools(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str, gen: u64) {
    let client = {
        let g = p.mcp.conns.lock().unwrap();
        match g.get(name) {
            Some(c) if c.gen == gen => c.client.clone(),
            _ => None,
        }
    };
    let Some(client) = client else { return };
    let tools = match client.list_tools().await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(project = %p.id, "MCP server {name}: refreshing tools failed: {e}");
            return;
        }
    };
    {
        let mut g = p.mcp.conns.lock().unwrap();
        let Some(c) = g.get_mut(name) else { return };
        if c.gen != gen || c.client.is_none() {
            return;
        }
        register(p, name, &tools);
        write_cache(app, p, name, &c.fingerprint, &tools);
        c.tools = tools;
        c.tools_cached = false;
    }
    publish(app, p, name);
}

fn on_exit(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str, gen: u64, status: &str) {
    let changed = {
        let mut g = p.mcp.conns.lock().unwrap();
        match g.get_mut(name) {
            Some(c) if c.gen == gen => match c.client.take() {
                Some(Client::Stdio(s)) => {
                    if !s.was_killed() {
                        c.error = Some(format!("the server exited ({status})"));
                        let t = s.stderr_tail();
                        c.tail = (!t.trim().is_empty()).then_some(t);
                    }
                    true
                }
                Some(other) => {
                    c.client = Some(other);
                    false
                }
                None => false,
            },
            _ => false,
        }
    };
    if changed {
        publish(app, p, name);
    }
}

fn drop_client(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str, gen: u64, error: Option<String>) {
    {
        let mut g = p.mcp.conns.lock().unwrap();
        let Some(c) = g.get_mut(name) else { return };
        if c.gen != gen {
            return;
        }
        if let Some(cl) = c.client.take() {
            cl.close();
        }
        c.error = error;
    }
    publish(app, p, name);
}

// ---------------------------------------------------------------------------
// views

/// `(calls, result tokens)` per `mcp:<server>` source.
fn usage(p: &ProjectCtx) -> HashMap<String, (u64, u64)> {
    match p.store.call_usage("mcp:") {
        Ok(rows) => rows.into_iter().map(|(s, c, t)| (s, (c, t))).collect(),
        Err(e) => {
            tracing::warn!("MCP usage: {e}");
            HashMap::new()
        }
    }
}

fn info(app: &App, p: &ProjectCtx, s: &Server, usage: &HashMap<String, (u64, u64)>) -> McpServerInfo {
    let fp = s.fingerprint();
    let (state, error, raw, cached, pid, tail) = {
        let g = p.mcp.conns.lock().unwrap();
        let c = g.get(&s.name).filter(|_| active(s));
        let state = if s.entry.pending {
            McpState::Pending
        } else if !s.enabled {
            McpState::Disabled
        } else {
            match c {
                Some(c) if c.client.is_some() => McpState::Connected,
                Some(c) if c.connecting => McpState::Connecting,
                Some(c) if c.error.is_some() => McpState::Error,
                _ => McpState::Idle,
            }
        };
        match c {
            Some(c) => {
                let tail = match &c.client {
                    Some(Client::Stdio(sv)) => {
                        let t = sv.stderr_tail();
                        (!t.trim().is_empty()).then_some(t)
                    }
                    _ => c.tail.clone(),
                };
                (
                    state,
                    c.error.clone(),
                    c.tools.clone(),
                    c.tools_cached,
                    c.client.as_ref().and_then(Client::pid),
                    tail,
                )
            }
            None => {
                let raw = read_cache(app, p, &s.name, &fp);
                let cached = raw.is_some();
                (state, None, raw.unwrap_or_default(), cached, None, None)
            }
        }
    };
    let tools: Vec<McpToolInfo> = defs(&s.name, &raw)
        .into_iter()
        .map(|(tool, d)| McpToolInfo {
            name: d.name.clone(),
            tool,
            summary: d.summary(),
            est_tokens: d.est_tokens(),
            read_only: d.read_only,
        })
        .collect();
    let (calls, result_tokens) = usage
        .get(&source(&s.name).label())
        .copied()
        .unwrap_or((0, 0));
    let stdio = matches!(s.entry.transport, McpTransport::Stdio { .. });
    McpServerInfo {
        project_id: p.id.clone(),
        name: s.name.clone(),
        scope: s.scope,
        description: s.entry.description.clone(),
        transport: s.entry.transport.clone(),
        enabled: s.enabled,
        state,
        error,
        est_tokens: tools.iter().map(|t| t.est_tokens).sum(),
        tools,
        tools_cached: cached,
        calls,
        result_tokens,
        secrets: s.secrets(),
        requested_by: s.entry.requested_by.clone(),
        fingerprint: fp,
        pid,
        stderr_tail: tail,
        log: stdio.then(|| util::slash(&log_path(app, p, &s.name))),
        updated: util::now(),
    }
}

/// Every server the project sees.
pub fn list(app: &App, p: &ProjectCtx) -> Vec<McpServerInfo> {
    let usage = usage(p);
    config::servers(app, p)
        .iter()
        .map(|s| info(app, p, s, &usage))
        .collect()
}

pub fn get(app: &App, p: &ProjectCtx, name: &str) -> CoreResult<McpServerInfo> {
    let s = config::server(app, p, name).ok_or_else(|| not_found(name))?;
    Ok(info(app, p, &s, &usage(p)))
}

fn publish(app: &App, p: &ProjectCtx, name: &str) {
    match config::server(app, p, name) {
        Some(s) => {
            let i = info(app, p, &s, &usage(p));
            app.bus.publish::<McpUpdated>(Some(&p.id), None, &i);
        }
        None => app.bus.publish::<McpRemoved>(
            Some(&p.id),
            None,
            &McpRef {
                project_id: p.id.clone(),
                name: name.to_string(),
                scope: None,
            },
        ),
    }
}

fn not_found(name: &str) -> CoreError {
    CoreError::not_found(format!("MCP server {name}"))
}

fn is_request_for(i: &driver_proto::InboxItem, name: &str) -> bool {
    i.kind == InboxKind::McpApproval && i.mcp.as_ref().is_some_and(|r| r.name == name)
}

// ---------------------------------------------------------------------------
// user operations (RPC)

/// `mcp.save`: add or replace a definition. Saved by the user = approved.
pub fn save(app: &Arc<App>, params: McpSaveParams) -> CoreResult<McpServerInfo> {
    let p = app.project(&params.project_id)?;
    let s = params.server;
    let name = s.name.trim().to_string();
    config::validate(&name, &s.transport, &[])?;
    let mut e = config::Entry::new(s.transport);
    e.description = s.description.trim().to_string();
    e.enabled = s.enabled;
    {
        let _f = config::FILES.lock().unwrap();
        match params.scope {
            McpScope::Global => {
                let mut g = config::load_global(app)?;
                g.mcp.insert(name.clone(), e);
                config::save_global(app, &g)?;
            }
            McpScope::Project => {
                let mut f = config::load_project(app, &p);
                f.mcp.insert(name.clone(), e);
                config::save_project(app, &p, &f)?;
            }
        }
    }
    inbox::resolve_where(app, &p, "saved by the user", |i| is_request_for(i, &name));
    match params.scope {
        McpScope::Global => sync_all(app),
        McpScope::Project => sync(app, &p),
    }
    get(app, &p, &name)
}

/// `mcp.remove`: delete a definition (default: the project's, else the global one).
pub fn remove(app: &Arc<App>, r: McpRef) -> CoreResult<Empty> {
    let p = app.project(&r.project_id)?;
    let name = r.name.trim().to_string();
    {
        let _f = config::FILES.lock().unwrap();
        let mut local = config::load_project(app, &p);
        let scope = r.scope.unwrap_or(if local.mcp.contains_key(&name) {
            McpScope::Project
        } else {
            McpScope::Global
        });
        match scope {
            McpScope::Project => {
                local.mcp.remove(&name).ok_or_else(|| not_found(&name))?;
                config::save_project(app, &p, &local)?;
            }
            McpScope::Global => {
                let mut g = config::load_global(app)?;
                g.mcp.remove(&name).ok_or_else(|| not_found(&name))?;
                config::save_global(app, &g)?;
            }
        }
    }
    let _ = std::fs::remove_file(cache_path(app, &p, &name));
    inbox::resolve_where(app, &p, "removed", |i| is_request_for(i, &name));
    sync_all(app);
    Ok(Empty {})
}

/// `mcp.set_enabled`: on or off in this project. Never approves a pending server.
pub fn set_enabled(app: &Arc<App>, params: McpSetEnabledParams) -> CoreResult<McpServerInfo> {
    let p = app.project(&params.project_id)?;
    let name = params.name.trim().to_string();
    {
        let _f = config::FILES.lock().unwrap();
        let s = config::server(app, &p, &name).ok_or_else(|| not_found(&name))?;
        let mut f = config::load_project(app, &p);
        match s.scope {
            McpScope::Project => {
                if let Some(e) = f.mcp.get_mut(&name) {
                    e.enabled = params.enabled;
                }
            }
            McpScope::Global => {
                f.globals.insert(name.clone(), params.enabled);
            }
        }
        config::save_project(app, &p, &f)?;
    }
    sync(app, &p);
    get(app, &p, &name)
}

/// `mcp.approve`: approve an agent-added server as the user saw it.
pub fn approve(app: &Arc<App>, params: McpApproveParams) -> CoreResult<McpServerInfo> {
    let p = app.project(&params.project_id)?;
    let name = params.name.trim().to_string();
    {
        let _f = config::FILES.lock().unwrap();
        let s = config::server(app, &p, &name).ok_or_else(|| not_found(&name))?;
        if !s.entry.pending {
            drop(_f);
            return get(app, &p, &name);
        }
        let fp = s.fingerprint();
        if let Some(want) = &params.fingerprint {
            if want != &fp {
                return Err(CoreError::with_data(
                    ErrorCode::McpChanged,
                    format!("the definition of {name} changed since; review it again"),
                    json!({"fingerprint": fp}),
                ));
            }
        }
        let mut f = config::load_project(app, &p);
        if let Some(e) = f.mcp.get_mut(&name) {
            e.pending = false;
        }
        config::save_project(app, &p, &f)?;
    }
    inbox::resolve_where(app, &p, "approved", |i| is_request_for(i, &name));
    sync(app, &p);
    get(app, &p, &name)
}

/// `mcp.reconnect`: drop the connection and connect now (the "test" button). A
/// failure is reported in the result's `state` and `error`.
pub async fn reconnect(app: &Arc<App>, r: McpRef) -> CoreResult<McpServerInfo> {
    let p = app.project(&r.project_id)?;
    let name = r.name.trim().to_string();
    let s = config::server(app, &p, &name).ok_or_else(|| not_found(&name))?;
    if s.entry.pending {
        return Err(CoreError::invalid_state(format!(
            "{name} waits for approval"
        )));
    }
    if !s.enabled {
        return Err(CoreError::invalid_state(format!(
            "{name} is switched off in this project"
        )));
    }
    {
        let mut g = p.mcp.conns.lock().unwrap();
        if let Some(c) = g.get_mut(&name) {
            if let Some(cl) = c.client.take() {
                cl.close();
            }
            c.gen = next_gen();
            c.connecting = false;
            c.error = None;
            c.tail = None;
        }
    }
    sync(app, &p);
    let _ = connect(app, &p, &name).await;
    get(app, &p, &name)
}

fn check_secret_name(name: &str) -> CoreResult<()> {
    if secrets::valid_name(name) {
        Ok(())
    } else {
        Err(CoreError::invalid_params(format!(
            "invalid secret name {name:?}: letters, digits, _, - and . (at most 64)"
        )))
    }
}

/// A secret changed: servers using it drop their connection and reconnect on their
/// next call; one without a tool list yet (or that failed) connects right away, so
/// setting a missing secret after saving or approving a server is enough.
fn secret_changed(app: &Arc<App>, name: &str) {
    for p in app.open_projects() {
        let users: Vec<String> = config::servers(app, &p)
            .into_iter()
            .filter(|s| s.secret_names().iter().any(|n| n == name))
            .map(|s| s.name)
            .collect();
        for server in users {
            let connect_now = {
                let mut g = p.mcp.conns.lock().unwrap();
                match g.get_mut(&server) {
                    Some(c) => {
                        if let Some(cl) = c.client.take() {
                            cl.close();
                        }
                        let now = c.tools.is_empty() || c.error.is_some();
                        c.gen = next_gen();
                        c.error = None;
                        c.tail = None;
                        c.connecting = now;
                        now
                    }
                    None => false,
                }
            };
            publish(app, &p, &server);
            if connect_now {
                let (app, p) = (app.clone(), p.clone());
                tokio::spawn(async move {
                    if let Err(e) = connect(&app, &p, &server).await {
                        tracing::info!(project = %p.id, "MCP server {server}: {e}");
                    }
                });
            }
        }
    }
}

/// `mcp.secret_set`: into the keychain. The value is never returned or logged.
pub fn secret_set(app: &Arc<App>, params: McpSecretSetParams) -> CoreResult<McpSecret> {
    check_secret_name(&params.name)?;
    if params.value.is_empty() {
        return Err(CoreError::invalid_params("the value is empty"));
    }
    secrets::store()
        .set(&params.name, &params.value)
        .map_err(|e| CoreError::new(ErrorCode::McpFailed, e))?;
    secret_changed(app, &params.name);
    Ok(McpSecret {
        name: params.name,
        set: true,
    })
}

pub fn secret_delete(app: &Arc<App>, r: McpSecretRef) -> CoreResult<McpSecret> {
    check_secret_name(&r.name)?;
    secrets::store()
        .delete(&r.name)
        .map_err(|e| CoreError::new(ErrorCode::McpFailed, e))?;
    secret_changed(app, &r.name);
    Ok(McpSecret {
        name: r.name,
        set: false,
    })
}

pub fn secret_status(params: McpSecretStatusParams) -> CoreResult<McpSecretStatusResult> {
    let mut out = Vec::new();
    for name in params.names {
        check_secret_name(&name)?;
        let set = secrets::store()
            .exists(&name)
            .map_err(|e| CoreError::new(ErrorCode::McpFailed, e))?;
        out.push(McpSecret { name, set });
    }
    Ok(McpSecretStatusResult { secrets: out })
}

// ---------------------------------------------------------------------------
// agent operations (gateway builtins)

/// `mcp.add`: a project server, pending until the user approves it.
pub fn agent_add(
    app: &Arc<App>,
    p: &Arc<ProjectCtx>,
    session: &SessionId,
    name: &str,
    description: &str,
    transport: McpTransport,
    declared: Vec<String>,
) -> CoreResult<McpServerInfo> {
    let name = name.trim().to_string();
    config::validate(&name, &transport, &declared)?;
    let server = {
        let _f = config::FILES.lock().unwrap();
        if config::server(app, p, &name).is_some() {
            return Err(CoreError::invalid_state(format!(
                "a server named {name} exists already"
            )));
        }
        let mut f = config::load_project(app, p);
        let mut e = config::Entry::new(transport);
        e.description = description.trim().to_string();
        e.secrets = declared;
        e.pending = true;
        e.requested_by = Some(session.clone());
        f.mcp.insert(name.clone(), e.clone());
        config::save_project(app, p, &f)?;
        Server {
            name: name.clone(),
            scope: McpScope::Project,
            entry: e,
            enabled: true,
        }
    };
    let secrets = server.secrets();
    let mut detail = format!(
        "An agent asked to connect the MCP server {name} for this project. It {}.",
        match &server.entry.transport {
            McpTransport::Stdio { .. } => format!("runs `{}`", server.entry.transport.summary()),
            McpTransport::Http { url, .. } => format!("connects to {url}"),
        }
    );
    if !server.entry.description.is_empty() {
        detail.push_str(&format!("\n{}", server.entry.description));
    }
    if !secrets.is_empty() {
        let list: Vec<String> = secrets
            .iter()
            .map(|s| format!("{} ({})", s.name, if s.set { "set" } else { "missing" }))
            .collect();
        detail.push_str(&format!("\nSecrets: {}. Set them in Connections.", list.join(", ")));
    }
    detail.push_str("\nAccept to start it; its tools then appear as mcp.");
    detail.push_str(&name);
    detail.push_str(".<tool>.");
    let mut item = inbox::new_item(p, InboxKind::McpApproval, &format!("Connect MCP server {name}?"));
    item.detail = detail;
    item.session_id = Some(session.clone());
    item.mcp = Some(McpServerRequest {
        name: name.clone(),
        scope: McpScope::Project,
        description: server.entry.description.clone(),
        transport: server.entry.transport.clone(),
        secrets,
        fingerprint: server.fingerprint(),
    });
    item.actions = vec![InboxAction::Accept, InboxAction::Reject];
    inbox::add(app, p, item);
    sync(app, p);
    get(app, p, &name)
}

/// `mcp.remove` (agent): only project servers.
pub fn agent_remove(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str) -> CoreResult<()> {
    let s = config::server(app, p, name.trim()).ok_or_else(|| not_found(name))?;
    if s.scope == McpScope::Global {
        return Err(CoreError::forbidden(format!(
            "{} is a global server; only the user can remove it (mcp.disable switches it off here)",
            s.name
        )));
    }
    remove(
        app,
        McpRef {
            project_id: p.id.clone(),
            name: s.name,
            scope: Some(McpScope::Project),
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_are_valid_gateway_names() {
        assert_eq!(tool_name("gh", "create_issue"), "mcp.gh.create_issue");
        let n = tool_name("gh", "weird name/with:chars");
        assert_eq!(n, "mcp.gh.weird_name_with_chars");
        assert!(gateway::valid_tool_name(&n));
        assert!(tool_name("gh", &"x".repeat(300)).len() <= 128);
    }

    #[test]
    fn defs_follow_the_plugin_rules() {
        let tools = vec![
            json!({"name": "read", "description": "Read it.\nMore.", "annotations": {"readOnlyHint": true}}),
            json!({"name": "write", "title": "Write it", "inputSchema": {"type": "object", "properties": {"x": {}}}}),
            json!({"description": "no name"}),
        ];
        let d = defs("srv", &tools);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].1.name, "mcp.srv.read");
        assert!(d[0].1.read_only);
        assert_eq!(d[0].1.access, Access::Any);
        assert_eq!(d[0].1.source, ToolSource::Mcp("srv".into()));
        assert_eq!(d[1].1.description, "Write it");
        assert_eq!(d[1].1.access, Access::Editing);
        assert_eq!(d[1].0, "write");
    }

    #[test]
    fn programs_are_found_on_path() {
        let dir = std::env::temp_dir();
        assert_eq!(find_program("./x", &dir), dir.join("./x"));
        let abs = dir.join("abs-prog");
        assert_eq!(find_program(&abs.to_string_lossy(), &dir), abs);
        // Unknown names stay as they are (the spawn reports the error).
        assert_eq!(
            find_program("surely-not-a-program-xyz", &dir),
            PathBuf::from("surely-not-a-program-xyz")
        );
    }
}
