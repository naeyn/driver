//! Scripted in-process backend for tests (`backend: "fake"`, enabled with
//! `driver-core serve --enable-fake-backend`).
//!
//! It behaves like the Claude adapter where the core can tell: it starts the real
//! `driver-core mcp-bridge` and asks it for permission over MCP, reports an init per
//! turn, tool calls and results, and ends every turn with usage. Each user message is
//! a script, one directive per line:
//!
//! | line                    | effect                                                    |
//! |-------------------------|-----------------------------------------------------------|
//! | `@write <path> <text>`  | `Write` tool call (path relative to the workspace); asks the bridge, writes on allow (`\n` in text becomes a newline) |
//! | `@bash <command>`       | `Bash` tool call; asks the bridge, runs the command on allow |
//! | `@blocked <command>`    | `Bash` tool call refused by the auto-mode classifier (classifier option only; otherwise like `@bash`) |
//! | `@driver <verb> <json>` | `mcp__driver__driver` call with `{"verb": <verb>, ...<json>}` (no permission prompt, as with `--allowedTools`), e.g. `@driver call {"tool":"board.create","arguments":{"title":"x"}}` |
//! | `@ask <json>`           | `AskUserQuestion` call with input `<json>` (`{"questions": [...]}`); asks the bridge (even with the classifier option) and answers with the CLI's wording: `ask: Your questions have been answered: "Q"="A". ...`, or `ask failed: <deny message>` |
//! | `@plan <text>`          | `ExitPlanMode` call with `{"plan": <text>}`; `plan approved: ...` on allow, `plan not approved: <message>` on deny |
//! | `@todo <text>`          | `TodoWrite` tool call (plan for the handoff brief)        |
//! | `@image [<path>]`       | `Read` tool call whose result carries one 1x1 PNG image block |
//! | `@sleep <ms>`           | waits; an interrupt ends the turn here                    |
//! | `@fail <message>`       | ends the turn with an error                               |
//! | `@bg`                   | starts a background task that finishes 300 ms after the turn, followed by a second turn |
//! | `@limit <rfc3339>`      | `rate_limit` with status `rejected` resetting at the time, then the turn fails with a usage-limit error |
//! | `@exit <code>`          | the "process" exits with `code`                           |
//! | `/goal [<condition>\|clear]` | (whole message) answers like Claude Code's `/goal`: `Goal set: <c>`, `Goal active: <c> (<n> turns)`, `Goal cleared: <c>` or `No goal set...`, as assistant text and [`AdapterEvent::CommandOutput`] |
//! | anything else           | answered with `ack: <line>`                               |
//!
//! Images sent with a message arrive as one more line, `[<n> image(s)]` (answered with
//! `ack`).
//!
//! Before each line it reports the running turn usage (10 input tokens, one output
//! token per line done) as [`AdapterEvent::TurnUsage`].
//!
//! With the classifier option (`SessionSpec::permission_classifier`) it imitates
//! `--permission-mode auto`: init reports `auto`, and a call no agreement rule covers
//! (other than an edit, which the CLI rules always ask about) runs without asking the
//! bridge, reported as `accept/classifier`. Calls a rule covers still go to the bridge.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use driver_proto::{
    BackendCapabilities, BackendId, BackendInfo, EventData, McpServerStatus, TurnOutcome, Usage,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, watch};

use crate::adapter::{
    AdapterEvent, BackendAdapter, BackendSession, OneShot, SessionSpec, SideAnswer, SideQuestion, StartedSession,
};
use crate::error::{CoreError, CoreResult};
use crate::util;

pub const FAKE_BACKEND: &str = "fake";
/// Cost the fake reports per turn.
pub const FAKE_TURN_COST: f64 = 0.0001;

pub struct FakeAdapter;

#[async_trait]
impl BackendAdapter for FakeAdapter {
    fn id(&self) -> BackendId {
        BackendId::new(FAKE_BACKEND)
    }

    fn info(&self) -> BackendInfo {
        BackendInfo {
            id: self.id(),
            name: "Fake backend (tests)".into(),
            available: true,
            problem: None,
            version: Some("fake".into()),
            capabilities: BackendCapabilities {
                resume: true,
                interrupt: true,
                send_while_running: true,
                permission_routing: true,
                permission_rules: false,
                subagents: true,
                usage: true,
                cost: true,
                model_selection: true,
                effort_selection: true,
                advisor_selection: true,
                system_prompt: true,
                plans: true,
                notes: vec!["Scripted backend for tests; see adapter::fake.".into()],
            },
            models: vec!["fake-model".into()],
            efforts: driver_proto::Effort::ALL.to_vec(),
            advisor_models: vec!["fake-advisor".into()],
        }
    }

    fn answers_side_questions(&self) -> bool {
        true
    }

    /// `/btw`: answers `btw (<model>) <conversation>: <question>` after 50 ms, or
    /// fails when the question starts with `@fail`.
    async fn side_question(&self, q: SideQuestion) -> CoreResult<SideAnswer> {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Some(why) = q.question.trim().strip_prefix("@fail") {
            return Err(CoreError::backend(why.trim().to_string()));
        }
        Ok(SideAnswer {
            text: format!(
                "btw ({}) {}: {}",
                q.model.as_deref().unwrap_or("default"),
                q.backend_session_id,
                q.question.trim()
            ),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 1,
                cost_usd: FAKE_TURN_COST,
                turns: 1,
                ..Usage::default()
            },
        })
    }

    fn answers_one_shots(&self) -> bool {
        true
    }

    fn reports_plan_limits(&self) -> bool {
        true
    }

    /// Fixed limits: the session window 42 % used, the week 7 %.
    async fn plan_limits(&self) -> CoreResult<driver_proto::methods::UsageLimits> {
        use driver_proto::methods::{PlanLimit, UsageLimits};
        tokio::time::sleep(Duration::from_millis(20)).await;
        let limit = |kind: &str, label: &str, percent: f64, days: i64| PlanLimit {
            kind: kind.into(),
            label: label.into(),
            percent,
            resets_at: Some(util::days_from_now(days)),
            severity: Some("normal".into()),
        };
        Ok(UsageLimits {
            backend: self.id(),
            available: true,
            reason: None,
            plan: Some("test".into()),
            limits: vec![
                limit("session", "Current session", 42.0, 0),
                limit("weekly_all", "This week, all models", 7.0, 3),
            ],
            fetched_at: util::now(),
        })
    }

    /// A review guide made from the prompt's diff: one stop per added or changed file
    /// (`+++ b/<path>`), lines 1-1, with a note on line 1, and one question. A prompt with
    /// `GUIDE_GARBAGE` gets text that is not JSON; one with `GUIDE_ONCE` gets it only
    /// until the prompt says the previous answer was rejected. `@fail` fails.
    async fn one_shot(&self, q: OneShot) -> CoreResult<SideAnswer> {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Some(why) = q.prompt.lines().find_map(|l| l.trim().strip_prefix("@fail")) {
            return Err(CoreError::backend(why.trim().to_string()));
        }
        let retry = q.prompt.contains("was rejected");
        let text = if q.prompt.contains("GUIDE_GARBAGE") || (q.prompt.contains("GUIDE_ONCE") && !retry) {
            "Here is the guide you asked for, in prose.".to_string()
        } else {
            let stops: Vec<serde_json::Value> = q
                .prompt
                .lines()
                .filter_map(|l| l.strip_prefix("+++ b/"))
                .map(|path| {
                    serde_json::json!({
                        "title": format!("Change in {path}"),
                        "summary": format!("What changed in `{path}`."),
                        "attention": "none",
                        "mechanical": false,
                        "excerpts": [{"path": path, "start_line": 1, "end_line": 1,
                                      "notes": [{"line": 1, "note": "first line"}]}],
                    })
                })
                .collect();
            format!(
                "```json\n{}\n```",
                serde_json::json!({"stops": stops, "questions": ["Is this tested?"]})
            )
        };
        Ok(SideAnswer {
            text,
            usage: Usage { input_tokens: 10, output_tokens: 1, cost_usd: FAKE_TURN_COST, turns: 1, ..Usage::default() },
        })
    }

    async fn start(&self, spec: SessionSpec) -> CoreResult<StartedSession> {
        if !spec.workspace.is_dir() {
            return Err(CoreError::backend(format!(
                "workspace {} does not exist",
                spec.workspace.display()
            )));
        }
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();
        let (int_tx, int_rx) = watch::channel(0u64);
        let (exit_tx, exit_rx) = watch::channel(false);
        let resumed = spec.resume.is_some();
        let classifier = spec.permission_classifier;
        let args = vec![
            "fake".to_string(),
            format!(
                "--session {}",
                spec.resume
                    .clone()
                    .unwrap_or_else(|| spec.session_id.to_string())
            ),
            format!("--resumed {resumed}"),
        ];
        // Model and effort as the Claude adapter passes them, so tests can assert them.
        let mut args = args;
        if let Some(m) = spec.model.as_deref().filter(|m| !m.is_empty()) {
            args.push(format!("--model {m}"));
        }
        if let Some(e) = spec.effort {
            args.push(format!("--effort {}", e.as_str()));
        }
        if let Some(a) = spec.advisor_model.as_deref().filter(|a| !a.is_empty()) {
            args.push(format!("--advisor {a}"));
        }
        // The conversation pin of "Edit from here", echoed so tests can assert it.
        if let Some(at) = spec.resume_at.as_deref().filter(|_| resumed) {
            args.push(format!("--resume-at {at}"));
        }
        let task = tokio::spawn(run(spec, ev_tx.clone(), in_rx, int_rx, exit_tx));
        let handle = FakeSession {
            input: Mutex::new(Some(in_tx)),
            interrupts: int_tx,
            exited: exit_rx,
            task: Mutex::new(Some(task)),
            events: ev_tx,
        };
        Ok(StartedSession {
            handle: Box::new(handle),
            events: ev_rx,
            pid: None,
            args,
            classifier,
            notices: Vec::new(),
        })
    }
}

struct FakeSession {
    input: Mutex<Option<mpsc::UnboundedSender<String>>>,
    interrupts: watch::Sender<u64>,
    exited: watch::Receiver<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    events: mpsc::UnboundedSender<AdapterEvent>,
}

#[async_trait]
impl BackendSession for FakeSession {
    async fn send(&self, text: &str, images: &[crate::blobs::ImageData]) -> CoreResult<()> {
        // The fake script sees images as a note after the text.
        let text = match images.len() {
            0 => text.to_string(),
            n => format!("{text}\n[{n} image(s)]"),
        };
        let text = text.as_str();
        let g = self.input.lock().unwrap();
        match g.as_ref() {
            Some(tx) => tx
                .send(text.to_string())
                .map_err(|_| CoreError::backend("fake backend exited")),
            None => Err(CoreError::backend("fake backend is shutting down")),
        }
    }

    async fn interrupt(&self) -> CoreResult<()> {
        self.interrupts.send_modify(|g| *g += 1);
        Ok(())
    }

    async fn shutdown(&self, grace: Duration) {
        self.input.lock().unwrap().take();
        let mut rx = self.exited.clone();
        let wait = async {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        };
        if tokio::time::timeout(grace, wait).await.is_err() {
            self.kill();
        }
    }

    fn kill(&self) {
        self.input.lock().unwrap().take();
        if let Some(t) = self.task.lock().unwrap().take() {
            if !t.is_finished() {
                t.abort();
                let _ = self.events.send(AdapterEvent::Exited {
                    code: None,
                    error: Some("killed".into()),
                });
            }
        }
    }
}

/// MCP client side of `driver-core mcp-bridge`.
struct Bridge {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: i64,
}

impl Bridge {
    async fn start(spec: &SessionSpec) -> CoreResult<Bridge> {
        let mut cmd = util::tokio_command(&spec.bridge.exe);
        cmd.args([
            "mcp-bridge",
            "--session",
            spec.session_id.as_str(),
            "--socket",
            &spec.bridge.socket,
        ])
        .env(
            driver_proto::transport::BRIDGE_SECRET_ENV,
            spec.bridge.secret.expose(),
        )
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| CoreError::backend(format!("cannot start the bridge: {e}")))?;
        let stdin = child.stdin.take().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut b = Bridge {
            child,
            stdin,
            lines,
            next_id: 0,
        };
        let init = b
            .call("initialize", json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "fake", "version": "0"}}))
            .await?;
        if init.get("capabilities").is_none() {
            return Err(CoreError::backend(format!("bad initialize result {init}")));
        }
        b.notify("notifications/initialized", json!({})).await?;
        let tools = b.call("tools/list", json!({})).await?;
        // Exactly the permission tool and the gateway.
        let mut names: Vec<&str> = tools["tools"]
            .as_array()
            .map(|t| t.iter().filter_map(|t| t["name"].as_str()).collect())
            .unwrap_or_default();
        names.sort_unstable();
        if names != ["driver", "permission_prompt"] {
            return Err(CoreError::backend(format!(
                "bridge should list permission_prompt and driver: {tools}"
            )));
        }
        Ok(b)
    }

    async fn write(&mut self, v: Value) -> CoreResult<()> {
        let mut line = v.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn notify(&mut self, method: &str, params: Value) -> CoreResult<()> {
        self.write(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }

    fn reserve_id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }

    async fn call(&mut self, method: &str, params: Value) -> CoreResult<Value> {
        let id = self.reserve_id();
        self.call_with_id(id, method, params).await
    }

    /// Cancel-safe for the reader: stale responses of abandoned calls are skipped.
    async fn call_with_id(&mut self, id: i64, method: &str, params: Value) -> CoreResult<Value> {
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        self.wait_for(id).await
    }

    async fn wait_for(&mut self, id: i64) -> CoreResult<Value> {
        loop {
            let line = self
                .lines
                .next_line()
                .await?
                .ok_or_else(|| CoreError::backend("bridge closed its output"))?;
            let v: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if v.get("id").and_then(Value::as_i64) != Some(id) {
                continue;
            }
            if let Some(e) = v.get("error") {
                return Err(CoreError::backend(format!("bridge error: {e}")));
            }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

struct Ctx {
    spec: SessionSpec,
    tx: mpsc::UnboundedSender<AdapterEvent>,
    bridge: Option<Bridge>,
    bridge_error: Option<String>,
    interrupts: watch::Receiver<u64>,
    tool_seq: u32,
}

enum LineOutcome {
    Text(String),
    Fail(String),
    Exit(i32),
    Background,
}

/// A 1x1 PNG, the image `@image` reads.
const FAKE_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0xfc, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x05, 0x02, 0x00, 0x5f, 0xc8, 0xf1, 0xd2, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

impl Ctx {
    fn emit(&self, d: EventData) {
        let _ = self.tx.send(AdapterEvent::Record(d));
    }

    fn tool_id(&mut self) -> String {
        self.tool_seq += 1;
        format!("toolu_fake_{:04}", self.tool_seq)
    }

    /// Ask the bridge. Returns (allowed, effective input, deny message).
    async fn ask(&mut self, tool: &str, input: &Value, tool_use_id: &str) -> (bool, Value, String) {
        let Some(b) = self.bridge.as_mut() else {
            return (
                false,
                input.clone(),
                format!(
                    "no permission bridge: {}",
                    self.bridge_error.clone().unwrap_or_default()
                ),
            );
        };
        let id = b.reserve_id();
        let params = json!({"name": "permission_prompt", "arguments": {"tool_name": tool, "input": input, "tool_use_id": tool_use_id}});
        let mut ints = self.interrupts.clone();
        let res = {
            let call = b.call_with_id(id, "tools/call", params);
            tokio::select! {
                r = call => Some(r),
                _ = ints.changed() => None,
            }
        };
        let Some(res) = res else {
            // Like Claude: tell the MCP server the request is cancelled.
            let _ = b
                .notify(
                    "notifications/cancelled",
                    json!({"requestId": id, "reason": "interrupted"}),
                )
                .await;
            return (false, input.clone(), "[Request interrupted by user]".into());
        };
        match res {
            Ok(r) => {
                let text = r["content"][0]["text"].as_str().unwrap_or("{}");
                let body: Value = serde_json::from_str(text).unwrap_or(json!({}));
                if body["behavior"] == "allow" {
                    let input = body
                        .get("updatedInput")
                        .cloned()
                        .filter(|v| v.is_object())
                        .unwrap_or_else(|| input.clone());
                    (true, input, String::new())
                } else {
                    (
                        false,
                        input.clone(),
                        body["message"].as_str().unwrap_or("denied").to_string(),
                    )
                }
            }
            Err(e) => (false, input.clone(), e.to_string()),
        }
    }

    fn interrupted(&self, gen: u64) -> bool {
        *self.interrupts.borrow() != gen
    }

    /// `@driver <verb> <json>`: a call of the gateway tool (`mcp__driver__driver`),
    /// allowed without a permission prompt like the CLI does with `--allowedTools`.
    async fn gateway(&mut self, verb: &str, args: &str) -> (String, bool) {
        let mut input = if args.is_empty() {
            json!({})
        } else {
            match serde_json::from_str::<Value>(args) {
                Ok(v @ Value::Object(_)) => v,
                _ => return (format!("@driver: not a JSON object: {args}"), true),
            }
        };
        input["verb"] = json!(verb);
        let id = self.tool_id();
        self.emit(EventData::ToolCall {
            tool_use_id: id.clone(),
            name: crate::gateway::GATEWAY_TOOL_CLI.into(),
            input: input.clone(),
            parent_tool_use_id: None,
        });
        let (content, is_error) = match self.bridge.as_mut() {
            None => ("no bridge".to_string(), true),
            Some(b) => {
                let mut args = input.clone();
                // The CLI passes `_meta.claudecode/toolUseId`; the bridge reads it.
                let params = json!({
                    "name": crate::gateway::GATEWAY_TOOL,
                    "arguments": args.take(),
                    "_meta": {"claudecode/toolUseId": id},
                });
                match b.call("tools/call", params).await {
                    Ok(r) => (
                        r["content"]
                            .as_array()
                            .map(|c| {
                                c.iter()
                                    .filter_map(|x| x["text"].as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_default(),
                        r["isError"].as_bool().unwrap_or(false),
                    ),
                    Err(e) => (e.to_string(), true),
                }
            }
        };
        self.emit(EventData::ToolResult {
            tool_use_id: id,
            content: content.clone(),
            is_error,
            parent_tool_use_id: None,
            permission: None,
            images: Vec::new(),
        });
        (content, is_error)
    }

    async fn tool(&mut self, name: &str, input: Value) -> (String, bool) {
        let id = self.tool_id();
        self.emit(EventData::ToolCall {
            tool_use_id: id.clone(),
            name: name.into(),
            input: input.clone(),
            parent_tool_use_id: None,
        });
        let by_classifier = self.classifier_accepts(name, &input);
        let (allowed, input, msg) = if by_classifier {
            (true, input, String::new())
        } else {
            self.ask(name, &input, &id).await
        };
        let (content, is_error) = if !allowed {
            (msg, true)
        } else {
            match name {
                "Write" => {
                    let p = PathBuf::from(input["file_path"].as_str().unwrap_or_default());
                    let content = input["content"].as_str().unwrap_or_default();
                    match write_file(&p, content) {
                        Ok(()) => (
                            format!("File created successfully at: {}", p.display()),
                            false,
                        ),
                        Err(e) => (format!("write failed: {e}"), true),
                    }
                }
                "Bash" => {
                    run_shell(
                        input["command"].as_str().unwrap_or_default(),
                        &self.spec.workspace,
                    )
                    .await
                }
                // Worded like Claude Code 2.1.302 (see docs/claude-adapter-notes.md).
                "AskUserQuestion" => match input.get("answers").and_then(Value::as_object) {
                    Some(a) if !a.is_empty() => {
                        let pairs: Vec<String> = a
                            .iter()
                            .map(|(q, v)| format!("\"{q}\"=\"{}\"", v.as_str().unwrap_or_default()))
                            .collect();
                        (
                            format!(
                                "Your questions have been answered: {}. You can now continue with these answers in mind.",
                                pairs.join(", ")
                            ),
                            false,
                        )
                    }
                    _ => ("The user did not answer the questions.".into(), false),
                },
                "ExitPlanMode" => (
                    "User has approved exiting plan mode. You can now proceed.".into(),
                    false,
                ),
                _ => ("ok".into(), false),
            }
        };
        self.emit(EventData::ToolResult {
            tool_use_id: id,
            content: content.clone(),
            is_error,
            parent_tool_use_id: None,
            permission: Some(if by_classifier {
                "accept/classifier".into()
            } else if allowed {
                "allow/bridge".into()
            } else {
                "deny/bridge".into()
            }),
            images: Vec::new(),
        });
        (content, is_error)
    }

    /// Classifier option: would the CLI leave this call to its classifier (and the
    /// classifier accept it)? Only calls no agreement rule covers, except edits.
    fn classifier_accepts(&self, tool: &str, input: &Value) -> bool {
        // Questions to the user always reach the prompt tool, in every mode (observed).
        if !self.spec.permission_classifier
            || crate::agreement::is_edit_tool(tool)
            || crate::questions::is_question_tool(tool)
        {
            return false;
        }
        let cmd = input
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        if crate::agreement::CLASSIFIER_SHELL_ASKS
            .iter()
            .any(|m| cmd.contains(m))
        {
            return false;
        }
        let ctx = crate::agreement::DecideCtx {
            workspace: &self.spec.workspace,
            project_root: &self.spec.project_root,
            appdata: &self.spec.app_data,
        };
        crate::agreement::decide(&self.spec.compiled, &[], &ctx, tool, input)
            .rule
            .is_none()
    }

    /// `@blocked <command>`: a `Bash` call the classifier refuses (in-band, like the CLI:
    /// the bridge is never asked).
    fn blocked(&mut self, command: &str) -> String {
        let id = self.tool_id();
        let input = json!({ "command": command });
        self.emit(EventData::ToolCall {
            tool_use_id: id.clone(),
            name: "Bash".into(),
            input: input.clone(),
            parent_tool_use_id: None,
        });
        let content = "Permission for this action was denied by the Claude Code auto mode classifier. Reason: [Fake Policy]. Get as much of the rest of the task done as you can.".to_string();
        self.emit(EventData::ToolResult {
            tool_use_id: id.clone(),
            content: content.clone(),
            is_error: true,
            parent_tool_use_id: None,
            permission: Some("reject/classifier".into()),
            images: Vec::new(),
        });
        self.emit(EventData::ClassifierDenied {
            tool_use_id: id,
            tool_name: "Bash".into(),
            summary: crate::agreement::summarize_call("Bash", &input, None),
            reason: Some("Fake Policy".into()),
        });
        content
    }

    async fn line(&mut self, line: &str, gen: u64) -> Option<LineOutcome> {
        let (cmd, rest) = match line.split_once(' ') {
            Some((c, r)) => (c, r.trim()),
            None => (line, ""),
        };
        let out = match cmd {
            "@write" => {
                let (path, text) = rest.split_once(' ').unwrap_or((rest, ""));
                let abs = self.spec.workspace.join(path);
                let input = json!({"file_path": abs.to_string_lossy(), "content": text.replace("\\n", "\n")});
                let (c, err) = self.tool("Write", input).await;
                LineOutcome::Text(if err {
                    format!("write {path} failed: {c}")
                } else {
                    format!("wrote {path}")
                })
            }
            "@driver" => {
                let (verb, args) = rest.split_once(' ').unwrap_or((rest, ""));
                let (c, err) = self.gateway(verb, args.trim()).await;
                LineOutcome::Text(if err {
                    format!("driver {verb} failed: {c}")
                } else {
                    format!("driver {verb}: {c}")
                })
            }
            "@bash" => {
                let (c, err) = self.tool("Bash", json!({"command": rest})).await;
                LineOutcome::Text(if err {
                    format!("bash failed: {c}")
                } else {
                    c.trim().to_string()
                })
            }
            "@blocked" if self.spec.permission_classifier => {
                let c = self.blocked(rest);
                LineOutcome::Text(format!("blocked: {c}"))
            }
            "@blocked" => {
                let (c, err) = self.tool("Bash", json!({"command": rest})).await;
                LineOutcome::Text(if err {
                    format!("bash failed: {c}")
                } else {
                    c.trim().to_string()
                })
            }
            "@ask" => match serde_json::from_str::<Value>(rest) {
                Ok(input @ Value::Object(_)) => {
                    let (c, err) = self.tool(crate::questions::ASK_TOOL, input).await;
                    LineOutcome::Text(if err {
                        format!("ask failed: {c}")
                    } else {
                        format!("ask: {c}")
                    })
                }
                _ => LineOutcome::Text(format!("@ask: not a JSON object: {rest}")),
            },
            "@plan" => {
                let input = json!({ "plan": rest.replace("\\n", "\n") });
                let (c, err) = self.tool(crate::questions::PLAN_TOOL, input).await;
                LineOutcome::Text(if err {
                    format!("plan not approved: {c}")
                } else {
                    format!("plan approved: {c}")
                })
            }
            "@todo" => {
                let id = self.tool_id();
                let input = json!({"todos": [{"content": rest, "status": "in_progress", "activeForm": rest}]});
                self.emit(EventData::ToolCall {
                    tool_use_id: id.clone(),
                    name: "TodoWrite".into(),
                    input,
                    parent_tool_use_id: None,
                });
                self.emit(EventData::ToolResult {
                    tool_use_id: id,
                    content: "Todos updated".into(),
                    is_error: false,
                    parent_tool_use_id: None,
                    permission: None,
                    images: Vec::new(),
                });
                LineOutcome::Text(format!("plan: {rest}"))
            }
            "@image" => {
                // A `Read` of a picture: the result carries one image block.
                let id = self.tool_id();
                let bytes = FAKE_PNG.to_vec();
                self.emit(EventData::ToolCall {
                    tool_use_id: id.clone(),
                    name: "Read".into(),
                    input: json!({"file_path": if rest.is_empty() { "shot.png" } else { rest }}),
                    parent_tool_use_id: None,
                });
                let r = driver_proto::ImageRef {
                    sha256: crate::blobs::sha256_hex(&bytes),
                    media_type: "image/png".into(),
                    size: bytes.len() as u64,
                };
                let _ = self.tx.send(AdapterEvent::Image { media_type: "image/png".into(), bytes });
                self.emit(EventData::ToolResult {
                    tool_use_id: id,
                    content: "[image]".into(),
                    is_error: false,
                    parent_tool_use_id: None,
                    permission: None,
                    images: vec![r],
                });
                LineOutcome::Text("image read".into())
            }
            "@sleep" => {
                let ms: u64 = rest.parse().unwrap_or(100);
                let mut ints = self.interrupts.clone();
                if self.interrupted(gen) {
                    return None;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
                    _ = ints.changed() => return None,
                }
                LineOutcome::Text(format!("slept {ms}ms"))
            }
            "@fail" => LineOutcome::Fail(if rest.is_empty() {
                "scripted failure".into()
            } else {
                rest.to_string()
            }),
            "@limit" => {
                // A usage limit: `rejected` status, then the turn fails.
                self.emit(EventData::RateLimit {
                    status: "rejected".into(),
                    resets_at: Some(rest.to_string()),
                    limit_type: Some("five_hour".into()),
                    utilization: None,
                });
                LineOutcome::Fail("Claude AI usage limit reached".into())
            }
            "@exit" => LineOutcome::Exit(rest.parse().unwrap_or(1)),
            "@bg" => LineOutcome::Background,
            _ => LineOutcome::Text(format!("ack: {line}")),
        };
        if self.interrupted(gen) {
            return None;
        }
        Some(out)
    }

    fn init(&self) {
        let backend_session_id = self
            .spec
            .resume
            .clone()
            .unwrap_or_else(|| self.spec.session_id.to_string());
        self.emit(EventData::BackendInit {
            backend_session_id,
            model: Some(
                self.spec
                    .model
                    .clone()
                    .unwrap_or_else(|| "fake-model".into()),
            ),
            tools: vec![
                "Write".into(),
                "Bash".into(),
                "TodoWrite".into(),
                crate::questions::ASK_TOOL.into(),
                crate::questions::PLAN_TOOL.into(),
                crate::gateway::GATEWAY_TOOL_CLI.into(),
            ],
            mcp_servers: vec![McpServerStatus {
                name: "driver".into(),
                status: if self.bridge.is_some() {
                    "connected".into()
                } else {
                    "failed".into()
                },
            }],
            permission_mode: Some(if self.spec.permission_classifier {
                "auto".into()
            } else {
                format!("{:?}", self.spec.compiled.baseline)
            }),
            cwd: Some(util::slash(&self.spec.workspace)),
            version: Some("fake".into()),
            skills: placed_skills(&self.spec.workspace),
        });
    }

    fn turn_end(
        &self,
        outcome: TurnOutcome,
        result: Option<String>,
        error: Option<String>,
        background_pending: u32,
    ) {
        let cost = if outcome == TurnOutcome::Interrupted {
            0.0
        } else {
            FAKE_TURN_COST
        };
        // Where the conversation could be resumed (Claude: the last assistant uuid).
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let _ = self.tx.send(AdapterEvent::ResumePoint(format!("fake-msg-{nanos}")));
        self.emit(EventData::TurnEnded {
            outcome,
            result,
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                cost_usd: cost,
                turns: 1,
                partial_turns: 0,
            },
            duration_ms: Some(1),
            stop_reason: Some(if outcome == TurnOutcome::Completed {
                "end_turn".into()
            } else {
                "stop".into()
            }),
            terminal_reason: Some(match outcome {
                TurnOutcome::Completed => "completed".into(),
                TurnOutcome::Interrupted => "aborted_streaming".into(),
                TurnOutcome::Error => "error".into(),
            }),
            denials: 0,
            background_pending,
            error,
            partial: false,
            wakeup: false,
        });
    }

    /// Running usage like the Claude stream reports it: 10 input tokens per turn, one
    /// output token per script line done so far, no cost.
    fn progress(&self, lines_done: u64) {
        let _ = self.tx.send(AdapterEvent::TurnUsage(Usage {
            input_tokens: 10,
            output_tokens: lines_done,
            ..Usage::default()
        }));
    }
}

/// Skills Claude Code would list: the folders under `<workspace>/.claude/skills/`
/// that hold a `SKILL.md`.
fn placed_skills(workspace: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(workspace.join(".claude").join("skills"))
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().join("SKILL.md").is_file())
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn write_file(p: &Path, content: &str) -> std::io::Result<()> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(p, content)
}

async fn run_shell(cmd: &str, cwd: &Path) -> (String, bool) {
    let mut c = if cfg!(windows) {
        let mut c = util::tokio_command("cmd");
        c.arg("/C").arg(cmd);
        c
    } else {
        let mut c = util::tokio_command("sh");
        c.arg("-c").arg(cmd);
        c
    };
    c.current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    match c.output().await {
        Ok(o) => {
            let mut s = String::from_utf8_lossy(&o.stdout).to_string();
            s.push_str(&String::from_utf8_lossy(&o.stderr));
            (s, !o.status.success())
        }
        Err(e) => (e.to_string(), true),
    }
}

async fn run(
    spec: SessionSpec,
    tx: mpsc::UnboundedSender<AdapterEvent>,
    mut input: mpsc::UnboundedReceiver<String>,
    interrupts: watch::Receiver<u64>,
    exit_tx: watch::Sender<bool>,
) {
    let (bridge, bridge_error) = match Bridge::start(&spec).await {
        Ok(b) => (Some(b), None),
        Err(e) => {
            let _ = tx.send(AdapterEvent::Stderr(format!("bridge: {e}")));
            (None, Some(e.to_string()))
        }
    };
    let mut ctx = Ctx {
        spec,
        tx: tx.clone(),
        bridge,
        bridge_error,
        interrupts,
        tool_seq: 0,
    };
    let mut exit: (Option<i32>, Option<String>) = (Some(0), None);
    // `/goal`: the condition and the turns since it was set.
    let mut goal: Option<(String, u32)> = None;
    'outer: while let Some(msg) = input.recv().await {
        let gen = *ctx.interrupts.borrow_and_update();
        ctx.init();
        if let Some(args) = msg.trim().strip_prefix("/goal") {
            let args = args.trim();
            let text = match (args, goal.take()) {
                ("", Some((c, n))) => {
                    let t = format!("Goal active: {c} ({n} turns)");
                    goal = Some((c, n));
                    t
                }
                ("", None) | ("clear", None) => "No goal set. Usage: `/goal <condition>`".to_string(),
                ("clear", Some((c, _))) => format!("Goal cleared: {c}"),
                (c, _) => {
                    goal = Some((c.to_string(), 0));
                    format!("Goal set: {c}")
                }
            };
            ctx.emit(EventData::AssistantText {
                text: text.clone(),
                parent_tool_use_id: None,
            });
            let _ = ctx.tx.send(AdapterEvent::CommandOutput {
                command: "goal".into(),
                text: text.clone(),
            });
            ctx.turn_end(TurnOutcome::Completed, Some(text), None, 0);
            continue;
        }
        if let Some((_, n)) = goal.as_mut() {
            *n += 1;
        }
        let mut outputs = Vec::new();
        let mut background = false;
        let mut ended = false;
        for (done, line) in msg
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .enumerate()
        {
            ctx.progress(done as u64);
            match ctx.line(line, gen).await {
                None => {
                    ctx.turn_end(TurnOutcome::Interrupted, None, None, 0);
                    ended = true;
                    break;
                }
                Some(LineOutcome::Text(t)) => outputs.push(t),
                Some(LineOutcome::Fail(m)) => {
                    ctx.turn_end(TurnOutcome::Error, Some(m.clone()), Some(m), 0);
                    ended = true;
                    break;
                }
                Some(LineOutcome::Exit(code)) => {
                    exit = (
                        Some(code),
                        if code == 0 {
                            None
                        } else {
                            Some(format!("fake backend exited with {code}"))
                        },
                    );
                    break 'outer;
                }
                Some(LineOutcome::Background) => {
                    background = true;
                    let id = ctx.tool_id();
                    ctx.emit(EventData::ToolCall {
                        tool_use_id: id.clone(),
                        name: "Agent".into(),
                        input: json!({"description": "background work", "run_in_background": true}),
                        parent_tool_use_id: None,
                    });
                    ctx.emit(EventData::TaskStarted {
                        task_id: "task-bg".into(),
                        tool_use_id: Some(id),
                        description: "background work".into(),
                        kind: Some("local_agent".into()),
                        background: true,
                    });
                    outputs.push("started background work".into());
                }
            }
        }
        if ended {
            continue;
        }
        let result = outputs.join("\n");
        ctx.emit(EventData::AssistantText {
            text: result.clone(),
            parent_tool_use_id: None,
        });
        ctx.turn_end(
            TurnOutcome::Completed,
            Some(result),
            None,
            background as u32,
        );
        if background {
            tokio::time::sleep(Duration::from_millis(300)).await;
            ctx.emit(EventData::TaskFinished {
                task_id: "task-bg".into(),
                status: "completed".into(),
                summary: Some("background work done".into()),
            });
            ctx.init();
            ctx.emit(EventData::AssistantText {
                text: "background work finished".into(),
                parent_tool_use_id: None,
            });
            ctx.turn_end(
                TurnOutcome::Completed,
                Some("background work finished".into()),
                None,
                0,
            );
        }
    }
    if let Some(mut b) = ctx.bridge.take() {
        let _ = b.child.kill().await;
    }
    let _ = tx.send(AdapterEvent::Exited {
        code: exit.0,
        error: exit.1,
    });
    let _ = exit_tx.send(true);
}
