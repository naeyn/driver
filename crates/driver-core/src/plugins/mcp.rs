//! A minimal MCP client for plugin servers: newline-delimited JSON-RPC over the
//! child's stdin/stdout (MCP stdio transport).
//!
//! Supported: `initialize` / `notifications/initialized`, `tools/list`,
//! `resources/list` (both paginated), `resources/read`, `tools/call`, `ping` (both
//! ways), `notifications/tools/list_changed`, `notifications/resources/list_changed`,
//! `notifications/message` (to the log) and `notifications/cancelled` after a timeout.
//! Other server requests (sampling, elicitation, roots) are answered with
//! "method not found".
//!
//! The child gets only the declared environment variables plus a minimal base; its
//! stderr goes to a per-plugin log file (rotated at 1 MB) and a short in-memory tail.
//! The process tree lives in a [`ProcessGroup`]: killed on [`Server::kill`], on drop,
//! and when the core dies (Windows job object).

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

use crate::procs::{self, ProcessGroup};
use crate::util;

pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// MCP Apps: the UI extension and the mime type of its views.
pub const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";
pub const APP_MIME: &str = "text/html;profile=mcp-app";

pub const INIT_TIMEOUT: Duration = Duration::from_secs(15);
pub const LIST_TIMEOUT: Duration = Duration::from_secs(10);
pub const READ_TIMEOUT: Duration = Duration::from_secs(15);
pub const CALL_TIMEOUT: Duration = Duration::from_secs(300);

const TAIL_LINES: usize = 40;
const LOG_ROTATE_BYTES: u64 = 1024 * 1024;
const MAX_PAGES: usize = 20;

/// Environment variables every plugin server gets (when the core has them).
pub const BASE_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "TEMP",
    "TMP",
    "TMPDIR",
    "USERPROFILE",
    "HOME",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "LANG",
    "LC_ALL",
    "USER",
    "USERNAME",
    "LOGNAME",
];

/// How to start a server.
#[derive(Clone, Debug)]
pub struct Spec {
    /// Plugin name (for logs).
    pub name: String,
    /// Plugin folder.
    pub dir: PathBuf,
    pub command: String,
    pub args: Vec<String>,
    /// Relative to `dir`.
    pub cwd: Option<String>,
    /// Declared variable names, passed through when the core has them.
    pub env: Vec<String>,
    /// Set by the core (`DRIVER_PLUGIN_DIR`, ...).
    pub extra_env: Vec<(String, String)>,
    /// stderr log file.
    pub log: PathBuf,
}

/// What the server tells the host after the handshake.
#[derive(Clone, Debug, PartialEq)]
pub enum ServerEvent {
    ToolsChanged,
    ResourcesChanged,
    /// The process ended (crash, or after [`Server::kill`]).
    Exited { status: String },
}

/// Why a request failed.
#[derive(Clone, Debug, PartialEq)]
pub enum McpError {
    /// The server answered with a JSON-RPC error.
    Rpc { code: i64, message: String },
    Timeout(Duration),
    /// The process is gone.
    Closed,
    /// Could not start.
    Spawn(String),
}

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            McpError::Rpc { code, message } => write!(f, "{message} (MCP error {code})"),
            McpError::Timeout(d) => write!(f, "no answer within {} s", d.as_secs()),
            McpError::Closed => write!(f, "the plugin's server exited"),
            McpError::Spawn(e) => write!(f, "{e}"),
        }
    }
}

type Pending = Mutex<HashMap<i64, oneshot::Sender<Result<Value, McpError>>>>;

/// A running server after a successful handshake.
pub struct Server {
    out: mpsc::UnboundedSender<String>,
    pending: Arc<Pending>,
    next_id: AtomicI64,
    group: Mutex<Option<ProcessGroup>>,
    kill_tx: watch::Sender<bool>,
    killed: AtomicBool,
    pid: Option<u32>,
    tail: Arc<Mutex<VecDeque<String>>>,
    /// The `initialize` result.
    pub init: Value,
}

impl Server {
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// The last lines of stderr.
    pub fn stderr_tail(&self) -> String {
        tail_text(&self.tail)
    }

    /// The server declared `resources`.
    pub fn has_resources(&self) -> bool {
        self.init.pointer("/capabilities/resources").is_some()
    }

    /// Kill the process tree. Idempotent.
    pub fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
        if let Some(mut g) = self.group.lock().unwrap().take() {
            g.kill();
        }
        self.kill_tx.send_replace(true);
        for (_, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(McpError::Closed));
        }
    }

    pub fn was_killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }

    fn notify(&self, method: &str, params: Value) {
        let _ = self
            .out
            .send(json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string());
    }

    /// One request with a timeout. A timed-out request is cancelled on the server.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        if self.was_killed() {
            return Err(McpError::Closed);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if self.out.send(line.to_string()).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(McpError::Closed);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(McpError::Closed),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                self.notify(
                    "notifications/cancelled",
                    json!({"requestId": id, "reason": "timeout"}),
                );
                Err(McpError::Timeout(timeout))
            }
        }
    }

    /// `tools/list`, every page.
    pub async fn list_tools(&self) -> Result<Vec<Value>, McpError> {
        self.list_all("tools/list", "tools").await
    }

    /// `resources/list`, every page (empty when the server has no resources).
    pub async fn list_resources(&self) -> Result<Vec<Value>, McpError> {
        if !self.has_resources() {
            return Ok(Vec::new());
        }
        self.list_all("resources/list", "resources").await
    }

    async fn list_all(&self, method: &str, key: &str) -> Result<Vec<Value>, McpError> {
        let mut all = Vec::new();
        let mut cursor: Option<Value> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let r = self.request(method, params, LIST_TIMEOUT).await?;
            if let Some(items) = r.get(key).and_then(Value::as_array) {
                all.extend(items.iter().cloned());
            }
            match r.get("nextCursor") {
                Some(c) if !c.is_null() => cursor = Some(c.clone()),
                _ => break,
            }
        }
        Ok(all)
    }

    pub async fn read_resource(&self, uri: &str) -> Result<Value, McpError> {
        self.request("resources/read", json!({"uri": uri}), READ_TIMEOUT)
            .await
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, McpError> {
        self.request(
            "tools/call",
            json!({"name": name, "arguments": arguments}),
            CALL_TIMEOUT,
        )
        .await
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

fn tail_text(tail: &Mutex<VecDeque<String>>) -> String {
    tail.lock()
        .unwrap()
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

/// The program to run: a command with a path separator or a leading `.` is relative to
/// the plugin folder; anything else is looked up on `PATH`.
pub fn resolve_program(dir: &Path, command: &str) -> PathBuf {
    let p = Path::new(command);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if command.contains('/') || command.contains('\\') || command.starts_with('.') {
        return dir.join(p);
    }
    p.to_path_buf()
}

/// The environment of a plugin server.
pub fn environment(spec: &Spec) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    let mut add = |k: &str| {
        if let Ok(v) = std::env::var(k) {
            if !env.iter().any(|(e, _)| e.eq_ignore_ascii_case(k)) {
                env.push((k.to_string(), v));
            }
        }
    };
    for k in BASE_ENV {
        add(k);
    }
    for k in &spec.env {
        add(k);
    }
    for (k, v) in &spec.extra_env {
        env.retain(|(e, _)| !e.eq_ignore_ascii_case(k));
        env.push((k.clone(), v.clone()));
    }
    env
}

struct Log {
    path: PathBuf,
}

impl Log {
    fn line(&self, s: &str) {
        if let Ok(m) = std::fs::metadata(&self.path) {
            if m.len() > LOG_ROTATE_BYTES {
                let old = self.path.with_extension("log.1");
                let _ = std::fs::remove_file(&old);
                let _ = std::fs::rename(&self.path, &old);
            }
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(f, "{} {s}", util::now());
        }
    }
}

/// Start the server and run the handshake. `events` receives what happens after.
pub async fn start(
    spec: &Spec,
    events: mpsc::UnboundedSender<ServerEvent>,
) -> Result<Arc<Server>, (McpError, String)> {
    let log = Arc::new(Log {
        path: spec.log.clone(),
    });
    let program = resolve_program(&spec.dir, &spec.command);
    let cwd = match &spec.cwd {
        Some(c) if !c.trim().is_empty() => spec.dir.join(c),
        _ => spec.dir.clone(),
    };
    log.line(&format!(
        "starting {} {} (in {})",
        program.display(),
        spec.args.join(" "),
        cwd.display()
    ));
    let mut cmd = util::tokio_command(&program);
    cmd.args(&spec.args)
        .current_dir(&cwd)
        .env_clear()
        .envs(environment(spec))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    procs::prepare(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("cannot start {}: {e}", program.display());
            log.line(&msg);
            return Err((McpError::Spawn(msg), String::new()));
        }
    };
    let group = ProcessGroup::attach(&child);
    let pid = group.pid();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let pending: Arc<Pending> = Arc::new(Mutex::new(HashMap::new()));
    let tail = Arc::new(Mutex::new(VecDeque::new()));
    let (kill_tx, mut kill_rx) = watch::channel(false);

    // stdin writer
    if let Some(mut stdin) = stdin {
        tokio::spawn(async move {
            while let Some(line) = out_rx.recv().await {
                let mut b = line.into_bytes();
                b.push(b'\n');
                if stdin.write_all(&b).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });
    }
    // stderr -> log + tail
    if let Some(stderr) = stderr {
        let (log, tail) = (log.clone(), tail.clone());
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                log.line(&format!("stderr: {l}"));
                let mut t = tail.lock().unwrap();
                t.push_back(util::truncate(&l, 400));
                while t.len() > TAIL_LINES {
                    t.pop_front();
                }
            }
        });
    }
    // stdout reader: responses, server requests, notifications
    let (closed_tx, closed_rx) = oneshot::channel::<()>();
    if let Some(stdout) = stdout {
        let (pending, out, log, events) =
            (pending.clone(), out_tx.clone(), log.clone(), events.clone());
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let line = String::from_utf8_lossy(&buf);
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(line) {
                    Ok(Value::Array(batch)) => {
                        for m in batch {
                            on_message(m, &pending, &out, &log, &events);
                        }
                    }
                    Ok(m) => on_message(m, &pending, &out, &log, &events),
                    Err(_) => log.line(&format!("stdout (not JSON-RPC): {}", util::truncate(line, 400))),
                }
            }
            for (_, tx) in pending.lock().unwrap().drain() {
                let _ = tx.send(Err(McpError::Closed));
            }
            let _ = closed_tx.send(());
        });
    } else {
        drop(closed_tx);
    }
    // waiter: the process's end
    {
        let (log, events) = (log.clone(), events.clone());
        tokio::spawn(async move {
            let kill = async move {
                // Ends when a kill is requested, or never when the sender is gone.
                loop {
                    if *kill_rx.borrow_and_update() {
                        return;
                    }
                    if kill_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            };
            let status = tokio::select! {
                s = child.wait() => s,
                _ = kill => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            // Let the reader drain what the server wrote last.
            let _ = tokio::time::timeout(Duration::from_secs(2), closed_rx).await;
            let status = match status {
                Ok(s) => s.to_string(),
                Err(e) => format!("unknown ({e})"),
            };
            log.line(&format!("exited: {status}"));
            let _ = events.send(ServerEvent::Exited { status });
        });
    }

    let mut server = Server {
        out: out_tx,
        pending,
        next_id: AtomicI64::new(1),
        group: Mutex::new(Some(group)),
        kill_tx,
        killed: AtomicBool::new(false),
        pid,
        tail,
        init: Value::Null,
    };
    let init = server
        .request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "extensions": {UI_EXTENSION: {"mimeTypes": [APP_MIME]}}
                },
                "clientInfo": {"name": "agentic-driver", "version": env!("CARGO_PKG_VERSION")}
            }),
            INIT_TIMEOUT,
        )
        .await;
    let init = match init {
        Ok(v) => v,
        Err(e) => {
            // Give stderr a moment so the tail shows why.
            tokio::time::sleep(Duration::from_millis(150)).await;
            let t = server.stderr_tail();
            server.kill();
            return Err((e, t));
        }
    };
    server.init = init;
    server.notify("notifications/initialized", json!({}));
    Ok(Arc::new(server))
}

fn on_message(
    m: Value,
    pending: &Pending,
    out: &mpsc::UnboundedSender<String>,
    log: &Log,
    events: &mpsc::UnboundedSender<ServerEvent>,
) {
    let method = m.get("method").and_then(Value::as_str);
    let id = m.get("id").filter(|v| !v.is_null());
    match (method, id) {
        // response
        (None, Some(id)) => {
            let Some(id) = id.as_i64() else { return };
            let Some(tx) = pending.lock().unwrap().remove(&id) else {
                return;
            };
            let r = match m.get("error") {
                Some(e) => Err(McpError::Rpc {
                    code: e.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                    message: e
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("error")
                        .to_string(),
                }),
                None => Ok(m.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = tx.send(r);
        }
        // server -> client request
        (Some(method), Some(id)) => {
            let reply = if method == "ping" {
                json!({"jsonrpc": "2.0", "id": id, "result": {}})
            } else {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("{method} is not supported by Agentic Driver")}})
            };
            let _ = out.send(reply.to_string());
        }
        (Some(method), None) => match method {
            "notifications/tools/list_changed" => {
                let _ = events.send(ServerEvent::ToolsChanged);
            }
            "notifications/resources/list_changed" => {
                let _ = events.send(ServerEvent::ResourcesChanged);
            }
            "notifications/message" => {
                let p = m.get("params").cloned().unwrap_or(Value::Null);
                log.line(&format!(
                    "log {}: {}",
                    p.get("level").and_then(Value::as_str).unwrap_or("info"),
                    util::truncate(&p.get("data").map(|d| d.to_string()).unwrap_or_default(), 800)
                ));
            }
            _ => {}
        },
        (None, None) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_resolution() {
        let dir = Path::new("/p/hello");
        assert_eq!(resolve_program(dir, "node"), PathBuf::from("node"));
        assert_eq!(
            resolve_program(dir, "server/run.cmd"),
            dir.join("server/run.cmd")
        );
        assert_eq!(resolve_program(dir, "./run.sh"), dir.join("./run.sh"));
    }

    #[test]
    fn env_is_minimal() {
        std::env::set_var("DRIVER_TEST_SECRET_X", "s3cret");
        std::env::set_var("DRIVER_TEST_DECLARED_Y", "yes");
        let spec = Spec {
            name: "t".into(),
            dir: PathBuf::from("."),
            command: "node".into(),
            args: vec![],
            cwd: None,
            env: vec!["DRIVER_TEST_DECLARED_Y".into(), "DRIVER_TEST_UNSET_Z".into()],
            extra_env: vec![("DRIVER_PLUGIN_NAME".into(), "t".into())],
            log: PathBuf::from("x.log"),
        };
        let env = environment(&spec);
        let has = |k: &str| env.iter().any(|(e, _)| e == k);
        assert!(!has("DRIVER_TEST_SECRET_X"));
        assert!(has("DRIVER_TEST_DECLARED_Y"));
        assert!(!has("DRIVER_TEST_UNSET_Z"));
        assert!(has("DRIVER_PLUGIN_NAME"));
        assert!(has("PATH"));
    }
}
