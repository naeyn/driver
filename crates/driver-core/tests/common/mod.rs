//! Test harness: a temp git repository with isolated git configuration, a core on a
//! test socket (in-process, on its own runtime thread, like a separate process), and a
//! JSON-RPC client with helpers that poll for conditions.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use driver_core::app::AppConfig;
use driver_core::client::{Client, ClientError};
use driver_core::server;
use driver_proto::{Notification, RpcError};
use serde_json::{json, Value};

/// Upper bound for anything a test waits for.
pub const WAIT: Duration = Duration::from_secs(60);
pub const CORE_EXE: &str = env!("CARGO_BIN_EXE_driver-core");
pub const CTL_EXE: &str = env!("CARGO_BIN_EXE_driverctl");

static ISOLATE: Once = Once::new();

/// No system or global git config (no identity, no autocrlf, no hooks path), no
/// repository discovery above the temp dir, no socket/data dir from the developer's
/// environment. Child processes (git, the core's bridge) inherit this.
pub fn isolate() {
    ISOLATE.call_once(|| {
        let dir = std::env::temp_dir().join("driver-core-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty-gitconfig");
        if !empty.exists() {
            std::fs::write(&empty, b"").unwrap();
        }
        let tmp = std::env::temp_dir();
        let ceiling = tmp
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_string();
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("GIT_CONFIG_GLOBAL", &empty);
        std::env::set_var("GIT_CEILING_DIRECTORIES", ceiling);
        // MCP secrets in memory, never the real keychain.
        std::env::set_var("DRIVER_SECRET_STORE", "memory");
        for v in [
            "DRIVER_SOCKET",
            "DRIVER_DATA_DIR",
            "DRIVER_CLAUDE_BIN",
            "GIT_DIR",
            "GIT_WORK_TREE",
        ] {
            std::env::remove_var(v);
        }
    });
}

/// Run git in `dir` with a fixed identity; panics on failure; returns trimmed stdout.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_raw(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub fn git_raw(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test User",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap()
}

pub fn commit_all(dir: &Path, msg: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", msg]);
}

/// Git marks object files read-only; clear that so the temp dir can be deleted.
pub fn make_writable(p: &Path) {
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let path = e.path();
            if let Ok(md) = std::fs::symlink_metadata(&path) {
                if md.is_dir() {
                    make_writable(&path);
                } else {
                    let mut perm = md.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    perm.set_readonly(false);
                    let _ = std::fs::set_permissions(&path, perm);
                }
            }
        }
    }
}

/// A temp dir with `repo/` (git, `main`, one commit with README.md) and `data/`
/// (the core's app data), plus a unique socket name.
pub struct Fixture {
    pub base: tempfile::TempDir,
    pub repo: PathBuf,
    pub data: PathBuf,
    pub socket: String,
}

impl Fixture {
    pub fn new() -> Fixture {
        isolate();
        let base = tempfile::Builder::new()
            .prefix("drvcore-")
            .tempdir()
            .unwrap();
        let repo = base.path().join("repo");
        let data = base.path().join("data");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        commit_all(&repo, "initial");
        let socket = format!("driver-test-{}", uuid::Uuid::new_v4().simple());
        Fixture {
            base,
            repo,
            data,
            socket,
        }
    }

    pub fn config(&self, enable_fake: bool) -> AppConfig {
        AppConfig {
            socket: self.socket.clone(),
            data_dir: self.data.clone(),
            core_exe: PathBuf::from(CORE_EXE),
            enable_fake,
            claude_bin: None,
        }
    }

    pub fn repo_str(&self) -> String {
        self.repo.to_string_lossy().replace('\\', "/")
    }

    /// Branches named `driver/*` in the repository.
    pub fn driver_branches(&self) -> Vec<String> {
        git(
            &self.repo,
            &["branch", "--list", "--format=%(refname:short)", "driver/*"],
        )
        .lines()
        .map(str::to_string)
        .filter(|l| !l.is_empty())
        .collect()
    }

    /// File content on `main` (committed), if any.
    pub fn show_main(&self, path: &str) -> Option<String> {
        let out = git_raw(&self.repo, &["show", &format!("main:{path}")]);
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).to_string())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        make_writable(self.base.path());
    }
}

/// A running core plus a subscribed client.
pub struct Core {
    pub c: Client,
    pub notes: Arc<Mutex<Vec<Notification>>>,
    thread: Option<std::thread::JoinHandle<i32>>,
}

/// Start a core for the fixture on its own runtime thread and connect to it.
pub async fn start_core(f: &Fixture) -> Core {
    start_core_with(f, f.config(true)).await
}

pub async fn start_core_with(f: &Fixture, cfg: AppConfig) -> Core {
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let code = rt.block_on(server::run(cfg, false));
        rt.shutdown_timeout(Duration::from_secs(2));
        code
    });
    let deadline = Instant::now() + WAIT;
    let c = loop {
        match Client::connect_user(&f.socket, "driver-core-tests", Some(&f.data)).await {
            Ok((c, _)) => break c,
            Err(e) => {
                assert!(
                    !thread.is_finished(),
                    "the core exited before accepting connections"
                );
                assert!(Instant::now() < deadline, "cannot connect to the core: {e}");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    };
    let notes = Arc::new(Mutex::new(Vec::new()));
    let mut rx = c.take_notifications().expect("notification receiver");
    let sink = notes.clone();
    tokio::spawn(async move {
        while let Some(n) = rx.recv().await {
            sink.lock().unwrap().push(n);
        }
    });
    let core = Core {
        c,
        notes,
        thread: Some(thread),
    };
    core.call("subscribe", json!({"events": true})).await;
    core
}

/// Connect a user client (token from `data`), retrying until a core answers.
pub async fn connect_retry(socket: &str, data: &std::path::Path) -> Client {
    let deadline = Instant::now() + WAIT;
    loop {
        match Client::connect_user(socket, "driver-core-tests", Some(data)).await {
            Ok((c, _)) => return c,
            Err(e) => {
                assert!(Instant::now() < deadline, "cannot connect to {socket}: {e}");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }
}

/// Poll `$body` (an `Option`) until it is `Some`, or panic after [`WAIT`].
#[macro_export]
macro_rules! wait_until {
    ($what:expr, $body:expr) => {{
        let deadline = std::time::Instant::now() + $crate::common::WAIT;
        loop {
            if let Some(v) = $body {
                break v;
            }
            if std::time::Instant::now() > deadline {
                panic!("timed out waiting for {}", $what);
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
    }};
}

impl Core {
    pub async fn call(&self, method: &str, params: Value) -> Value {
        match self.c.call_value(method, params.clone()).await {
            Ok(v) => v,
            Err(e) => panic!("{method} {params} failed: {e}"),
        }
    }

    pub async fn call_err(&self, method: &str, params: Value) -> RpcError {
        match self.c.call_value(method, params.clone()).await {
            Ok(v) => panic!("{method} {params} unexpectedly succeeded: {v}"),
            Err(ClientError::Rpc(e)) => e,
            Err(e) => panic!("{method}: {e}"),
        }
    }

    pub async fn open_project(&self, f: &Fixture) -> Value {
        self.call("project.open", json!({"path": f.repo_str()}))
            .await
    }

    pub async fn card(&self, pid: &str, title: &str) -> Value {
        self.call("card.create", json!({"project_id": pid, "title": title, "description": "made by a test", "state": "ready"}))
            .await
    }

    pub async fn card_get(&self, pid: &str, cid: &str) -> Value {
        self.call("card.get", json!({"project_id": pid, "card_id": cid}))
            .await
    }

    /// The card moves just after its changeset is published (`card.updated` follows
    /// `changeset.updated`), so wait for it.
    pub async fn wait_card(&self, pid: &str, cid: &str, state: &str) -> Value {
        wait_until!(format!("card {cid} in {state}"), {
            let c = self.card_get(pid, cid).await;
            (c["state"] == state).then_some(c)
        })
    }

    /// Start a fake implementer; returns the session.
    pub async fn start(&self, pid: &str, card: Option<&str>, prompt: &str) -> Value {
        self.call(
            "session.start",
            json!({"project_id": pid, "card_id": card, "backend": "fake", "preset": "implementer", "prompt": prompt}),
        )
        .await
    }

    pub async fn session(&self, sid: &str) -> Value {
        self.call("session.get", json!({"session_id": sid})).await
    }

    /// Wait until the session is in one of `states`; panics early when it failed.
    pub async fn wait_state(&self, sid: &str, states: &[&str]) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let s = self.session(sid).await;
            let st = s["state"].as_str().unwrap_or_default().to_string();
            if states.contains(&st.as_str()) {
                return s;
            }
            if st == "failed" {
                panic!("session {sid} failed: {s}");
            }
            if Instant::now() > deadline {
                panic!("session {sid} never reached {states:?}; last: {s}");
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    /// Wait until a background stop / take-over finished (`stopping` cleared).
    pub async fn wait_stopped(&self, sid: &str) -> Value {
        wait_until!("the stop to finish", {
            let s = self.session(sid).await;
            (s["stopping"] == false).then_some(s)
        })
    }

    /// `session.stop`, then wait for the background part; returns the final session.
    pub async fn stop(&self, sid: &str) -> Value {
        self.call("session.stop", json!({"session_id": sid})).await;
        self.wait_stopped(sid).await
    }

    /// All recorded events of a session (their `data`).
    pub async fn transcript(&self, sid: &str) -> Vec<Value> {
        let mut out = Vec::new();
        let mut after: Option<i64> = None;
        loop {
            let page = self
                .call(
                    "session.transcript",
                    json!({"session_id": sid, "after_seq": after, "limit": 500}),
                )
                .await;
            for e in page["events"].as_array().unwrap() {
                out.push(e["data"].clone());
            }
            if page["more"].as_bool() != Some(true) {
                return out;
            }
            after = page["last_seq"].as_i64();
        }
    }

    pub async fn events_of(&self, sid: &str, ty: &str) -> Vec<Value> {
        self.transcript(sid)
            .await
            .into_iter()
            .filter(|d| d["type"] == ty)
            .collect()
    }

    /// Wait for an assistant text containing `needle`.
    pub async fn wait_text(&self, sid: &str, needle: &str) -> String {
        wait_until!(format!("assistant text {needle:?} in {sid}"), {
            self.events_of(sid, "assistant_text")
                .await
                .into_iter()
                .filter_map(|d| d["text"].as_str().map(str::to_string))
                .find(|t| t.contains(needle))
        })
    }

    /// Number of ended turns.
    pub async fn turns(&self, sid: &str) -> usize {
        self.events_of(sid, "turn_ended").await.len()
    }

    pub async fn queue(&self, pid: &str, include_final: bool) -> Vec<Value> {
        let q = self
            .call(
                "review.queue",
                json!({"project_id": pid, "include_final": include_final}),
            )
            .await;
        q["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["changeset"].clone())
            .collect()
    }

    /// Wait for the session's changeset to satisfy `pred`.
    pub async fn wait_changeset(
        &self,
        pid: &str,
        sid: &str,
        what: &str,
        pred: impl Fn(&Value) -> bool,
    ) -> Value {
        wait_until!(format!("changeset of {sid}: {what}"), {
            self.queue(pid, true)
                .await
                .into_iter()
                .find(|c| c["session_id"] == sid && pred(c))
        })
    }

    pub async fn pending_permissions(&self, pid: &str) -> Vec<Value> {
        let r = self
            .call("permission.list", json!({"project_id": pid}))
            .await;
        r["requests"].as_array().unwrap().clone()
    }

    /// Wait until `n` requests are pending in the project.
    pub async fn wait_pending(&self, pid: &str, n: usize) -> Vec<Value> {
        wait_until!(format!("{n} pending permission request(s)"), {
            let v = self.pending_permissions(pid).await;
            (v.len() == n).then_some(v)
        })
    }

    pub async fn inbox(&self, pid: &str) -> Vec<Value> {
        let r = self.call("inbox.list", json!({"project_id": pid})).await;
        r["items"].as_array().unwrap().clone()
    }

    pub fn saw_notification(&self, method: &str) -> bool {
        self.notes
            .lock()
            .unwrap()
            .iter()
            .any(|n| n.method == method)
    }

    /// `shutdown`, then wait for the server to return; returns its exit code.
    pub async fn shutdown(mut self) -> i32 {
        self.call("shutdown", json!({})).await;
        let t = self.thread.take().unwrap();
        tokio::time::timeout(WAIT, tokio::task::spawn_blocking(move || t.join().unwrap()))
            .await
            .expect("the core did not stop")
            .unwrap()
    }
}

/// Run a command line tool and return (exit code, stdout, stderr).
pub async fn run_tool(exe: &str, args: &[&str]) -> (Option<i32>, String, String) {
    let out = tokio::process::Command::new(exe)
        .args(args)
        .output()
        .await
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

pub fn path_of(v: &Value) -> PathBuf {
    PathBuf::from(v.as_str().expect("a path string"))
}

pub fn file_paths(diff: &Value) -> Vec<String> {
    let mut v: Vec<String> = diff["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            f["new_path"]
                .as_str()
                .or(f["old_path"].as_str())
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    v.sort();
    v
}
