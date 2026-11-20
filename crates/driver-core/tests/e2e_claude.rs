//! End-to-end tests against the real Claude Code CLI. Ignored by default: they need a
//! logged-in `claude` and cost a little money. Run with
//!
//! ```text
//! cargo test -p driver-core --test e2e_claude -- --ignored --test-threads 1
//! ```
//!
//! The executable is `DRIVER_E2E_CLAUDE_BIN`, else `claude` on `PATH`, else the WinGet
//! install location. Every session uses `haiku` with tiny prompts in a temp repo.

#[macro_use]
mod common;

use std::path::PathBuf;

use common::*;
use driver_core::app::AppConfig;
use serde_json::{json, Value};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

fn claude_bin() -> PathBuf {
    if let Some(p) = std::env::var_os("DRIVER_E2E_CLAUDE_BIN") {
        return PathBuf::from(p);
    }
    if let Some(p) = driver_core::adapter::claude::find_on_path() {
        return p;
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let winget = PathBuf::from(local)
            .join("Microsoft")
            .join("WinGet")
            .join("Packages");
        if let Ok(rd) = std::fs::read_dir(&winget) {
            for e in rd.flatten() {
                let exe = e.path().join("claude.exe");
                if e.file_name()
                    .to_string_lossy()
                    .starts_with("Anthropic.ClaudeCode")
                    && exe.exists()
                {
                    return exe;
                }
            }
        }
    }
    panic!("claude executable not found: set DRIVER_E2E_CLAUDE_BIN");
}

fn config(f: &Fixture) -> AppConfig {
    AppConfig {
        claude_bin: Some(claude_bin()),
        ..f.config(false)
    }
}

async fn start_claude(
    core: &Core,
    pid: &str,
    card: Option<&str>,
    preset: &str,
    prompt: &str,
) -> Value {
    core.call(
        "session.start",
        json!({"project_id": pid, "card_id": card, "backend": "claude-code", "preset": preset, "model": "haiku", "prompt": prompt}),
    )
    .await
}

/// Answer a request, ignoring "already resolved" races.
async fn answer(core: &Core, r: &Value, behavior: &str) {
    let mut p = json!({"request_id": r["id"], "behavior": behavior});
    if behavior == "deny" {
        p["message"] = json!("not now");
    }
    if let Err(e) = core.c.call_value("permission.answer", p).await {
        eprintln!("answer {}: {e}", r["id"]);
    }
}

/// Wait for a pending request of `sid` for `tool` and return it (still pending).
/// Requests for other tools (a model may look around first) get `others`.
async fn wait_request_for(core: &Core, pid: &str, sid: &str, tool: &str, others: &str) -> Value {
    loop {
        let reqs = core.wait_pending(pid, 1).await;
        let r = reqs[0].clone();
        assert_eq!(r["session_id"], sid);
        if r["tool_name"] == tool {
            return r;
        }
        eprintln!(
            "{others}: unexpected {} request: {}",
            r["tool_name"], r["summary"]
        );
        answer(core, &r, others).await;
        wait_until!("request answered", {
            let left = core.pending_permissions(pid).await;
            (!left.iter().any(|x| x["id"] == r["id"])).then_some(())
        });
    }
}

/// Wait until the session is idle, answering any further request with `behavior`
/// (haiku sometimes retries a denied write another way; the outcome is what counts).
async fn settle(core: &Core, pid: &str, sid: &str, behavior: &str) -> Value {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let st = core.session(sid).await;
        match st["state"].as_str().unwrap_or_default() {
            "idle" => return st,
            "failed" => panic!("session {sid} failed: {st}"),
            _ => {}
        }
        for r in core.pending_permissions(pid).await {
            eprintln!(
                "{behavior}: further {} request: {}",
                r["tool_name"], r["summary"]
            );
            answer(core, &r, behavior).await;
        }
        if std::time::Instant::now() > deadline {
            panic!(
                "session {sid} never became idle: {st}
{:#?}",
                core.transcript(sid).await
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// Permission round trip through the real CLI and `driver-core mcp-bridge`: a Pair
/// session asks before every edit; allow writes the file, deny (with a message) does
/// not.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI"]
async fn claude_permission_round_trip() {
    let f = Fixture::new();
    let core = start_core_with(&f, config(&f)).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sess = start_claude(
        &core,
        &pid,
        None,
        "pair",
        "Use the Write tool to create the file hello.txt in the current directory with the exact content: hi\nDo nothing else. Do not explain.",
    )
    .await;
    let sid = s(&sess["id"]).to_string();
    assert_eq!(sess["workspace"]["kind"], "checkout");

    let req = wait_request_for(&core, &pid, &sid, "Write", "allow").await;
    assert!(s(&req["path"]).ends_with("hello.txt"), "{req}");
    assert_eq!(
        req["preview"]["files"][0]["status"], "added",
        "diff preview: {req}"
    );
    assert_eq!(core.session(&sid).await["state"], "waiting_permission");
    let inbox = core.inbox(&pid).await;
    assert!(inbox
        .iter()
        .any(|i| i["kind"] == "permission_request" && i["permission_request_id"] == req["id"]));
    core.call(
        "permission.answer",
        json!({"request_id": req["id"], "behavior": "allow"}),
    )
    .await;
    settle(&core, &pid, &sid, "allow").await;
    assert_eq!(
        std::fs::read_to_string(f.repo.join("hello.txt"))
            .unwrap()
            .trim(),
        "hi"
    );

    let inits = core.events_of(&sid, "backend_init").await;
    assert!(
        inits[0]["mcp_servers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "driver" && m["status"] == "connected"),
        "{inits:?}"
    );
    assert!(s(&inits[0]["model"]).contains("haiku"), "{inits:?}");

    // Deny with a message: nothing is written, the turn still completes.
    core.call(
        "session.send",
        json!({"session_id": sid, "text": "Now use the Write tool to create bye.txt with the content: bye\nIf that is denied, reply with the single word DENIED and stop."}),
    )
    .await;
    let req = wait_request_for(&core, &pid, &sid, "Write", "deny").await;
    let denied = core
        .call(
            "permission.answer",
            json!({"request_id": req["id"], "behavior": "deny", "message": "not now"}),
        )
        .await;
    assert_eq!(denied["state"], "denied");
    settle(&core, &pid, &sid, "deny").await;
    assert!(!f.repo.join("bye.txt").exists());
    let decided = core.events_of(&sid, "permission_decided").await;
    assert!(decided.len() >= 2, "{decided:?}");
    assert!(
        decided
            .iter()
            .any(|d| d["request_id"] == req["id"] && d["decision"]["behavior"] == "deny"),
        "{decided:?}"
    );
    let ended = core.events_of(&sid, "turn_ended").await;
    assert_eq!(ended.len(), 2);
    assert!(
        ended.iter().all(|t| t["outcome"] == "completed"),
        "{ended:?}"
    );
    let usage = &core.session(&sid).await["usage"];
    assert!(usage["cost_usd"].as_f64().unwrap() > 0.0, "{usage}");
    eprintln!("usage: {usage}");
    assert_eq!(core.shutdown().await, 0);
}

/// `AskUserQuestion` through the real CLI: the question arrives as a question (not a
/// permission request), the session waits for an answer, and the answer reaches the
/// model, which acts on it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI"]
async fn claude_ask_user_question_round_trip() {
    let f = Fixture::new();
    let core = start_core_with(&f, config(&f)).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sess = start_claude(
        &core,
        &pid,
        None,
        "pair",
        "Use the AskUserQuestion tool to ask me exactly one question: \"Which file should I create?\" with header \"File\" and two options: \"alpha.txt\" and \"beta.txt\". Then use the Write tool to create the file I picked in the current directory with the content: ok\nDo nothing else. Do not explain.",
    )
    .await;
    let sid = s(&sess["id"]).to_string();
    let q = loop {
        for r in core.pending_permissions(&pid).await {
            eprintln!("allow: early {} request: {}", r["tool_name"], r["summary"]);
            answer(&core, &r, "allow").await;
        }
        let qs = core
            .call("question.list", json!({"project_id": pid}))
            .await;
        if let Some(q) = qs["questions"].as_array().unwrap().first() {
            break q.clone();
        }
        let st = core.session(&sid).await;
        assert!(
            st["state"] != "idle" && st["state"] != "failed",
            "no question was asked: {st}\n{:#?}",
            core.transcript(&sid).await
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    eprintln!("question: {q}");
    assert_eq!(q["session_id"], sid.as_str());
    assert_eq!(q["kind"], "ask");
    assert_eq!(core.session(&sid).await["state"], "waiting_answer");
    let labels: Vec<&str> = q["questions"][0]["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| s(&o["label"]))
        .collect();
    let beta = labels
        .iter()
        .find(|l| l.contains("beta"))
        .unwrap_or_else(|| panic!("no beta option: {labels:?}"));
    core.call(
        "question.answer",
        json!({"request_id": q["id"], "answers": [{"selected": [beta]}]}),
    )
    .await;
    settle(&core, &pid, &sid, "allow").await;
    assert!(f.repo.join("beta.txt").exists(), "the model acted on the answer");
    assert!(!f.repo.join("alpha.txt").exists());
    let results = core.events_of(&sid, "tool_result").await;
    let answered = results
        .iter()
        .find(|r| s(&r["content"]).contains("beta"))
        .unwrap_or_else(|| panic!("no tool result with the answer: {results:#?}"));
    eprintln!("tool result: {}", answered["content"]);
    assert!(
        !s(&answered["content"]).contains("did not answer"),
        "{answered}"
    );
    let usage = &core.session(&sid).await["usage"];
    eprintln!("usage: {usage}");
    assert_eq!(core.shutdown().await, 0);
}

/// Interrupt while the CLI waits for a permission: the request is cancelled (the CLI
/// sends `notifications/cancelled` to the bridge), nothing is written, the turn ends
/// interrupted.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI"]
async fn claude_interrupt_pending_permission() {
    let f = Fixture::new();
    let core = start_core_with(&f, config(&f)).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sess = start_claude(
        &core,
        &pid,
        None,
        "pair",
        "Use the Write tool to create wait.txt in the current directory with the content: x\nDo nothing else.",
    )
    .await;
    let sid = s(&sess["id"]).to_string();
    let req = wait_request_for(&core, &pid, &sid, "Write", "deny").await;

    core.call("session.interrupt", json!({"session_id": sid}))
        .await;
    // A user interrupt leaves the live process idle ("interrupted" means no process).
    core.wait_state(&sid, &["idle"]).await;
    let all = core
        .call(
            "permission.list",
            json!({"project_id": pid, "include_resolved": true}),
        )
        .await;
    let r = all["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["id"] == req["id"])
        .unwrap()
        .clone();
    assert_eq!(r["state"], "cancelled", "{r}");
    assert!(core.pending_permissions(&pid).await.is_empty());
    assert!(!core
        .events_of(&sid, "permission_cancelled")
        .await
        .is_empty());
    let ended = core.events_of(&sid, "turn_ended").await;
    assert_eq!(ended.last().unwrap()["outcome"], "interrupted", "{ended:?}");
    eprintln!("interrupted turn: {}", ended.last().unwrap());
    assert!(!f.repo.join("wait.txt").exists());
    assert!(
        !core
            .inbox(&pid)
            .await
            .iter()
            .any(|i| i["permission_request_id"] == req["id"]),
        "the inbox item goes away with the request"
    );
    assert_eq!(core.shutdown().await, 0);
}

/// A command that runs for about 45 s. Not `sleep`: CLI 2.1.302 refuses a standalone
/// `sleep 45` at once ("Blocked: standalone sleep"), so the turn would end by itself.
const LONG_COMMAND: &str = if cfg!(windows) {
    "ping -n 46 127.0.0.1"
} else {
    "ping -c 46 127.0.0.1"
};

/// Interrupt while a tool runs (the CLI may auto-allow the command, or ask: both are
/// handled), then the same session continues with the next message.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI"]
async fn claude_interrupt_and_continue() {
    let f = Fixture::new();
    let core = start_core_with(&f, config(&f)).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    // Allow the command up front, so the interrupt ends a running tool.
    let mut a = core.call("agreement.get", json!({"project_id": pid})).await["agreement"].clone();
    if !a["rules"].is_array() {
        a["rules"] = json!([]);
    }
    a["rules"]
        .as_array_mut()
        .unwrap()
        .push(json!({"action": "allow", "tool": "Bash", "pattern": "ping:*"}));
    core.call("agreement.set", json!({"project_id": pid, "agreement": a}))
        .await;
    let sess = start_claude(
        &core,
        &pid,
        None,
        "implementer",
        &format!("Run exactly this Bash command and nothing else: {LONG_COMMAND}"),
    )
    .await;
    let sid = s(&sess["id"]).to_string();
    let call = wait_until!("a Bash tool call", {
        core.events_of(&sid, "tool_call")
            .await
            .into_iter()
            .find(|c| c["name"] == "Bash")
    });
    assert!(s(&call["input"]["command"]).contains("ping"), "{call}");
    // Give the CLI a moment to either start the command or ask for it.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let asked = core.pending_permissions(&pid).await;
    eprintln!("the command needed a permission: {}", !asked.is_empty());
    // If the turn is already over, the interrupt has nothing to end: say why.
    let results = core.events_of(&sid, "tool_result").await;
    if !results.is_empty() {
        eprintln!("call: {call}\nresults before the interrupt: {results:?}");
        eprintln!("text: {:?}", core.events_of(&sid, "assistant_text").await);
    }

    let t0 = std::time::Instant::now();
    core.call("session.interrupt", json!({"session_id": sid}))
        .await;
    // A user interrupt leaves the live process idle ("interrupted" means no process).
    core.wait_state(&sid, &["idle"]).await;
    let took = t0.elapsed();
    assert!(
        took < std::time::Duration::from_secs(20),
        "the interrupt took {took:?}"
    );
    let ended = core.events_of(&sid, "turn_ended").await;
    assert_eq!(ended.last().unwrap()["outcome"], "interrupted", "{ended:?}");
    eprintln!("interrupted after {took:?}: {}", ended.last().unwrap());
    if let Some(r) = asked.first() {
        let all = core
            .call(
                "permission.list",
                json!({"project_id": pid, "include_resolved": true}),
            )
            .await;
        let r = all["requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == r["id"])
            .unwrap()
            .clone();
        assert_eq!(r["state"], "cancelled", "{r}");
    }

    core.call(
        "session.send",
        json!({"session_id": sid, "text": "Do not run anything. Reply with the single word OK."}),
    )
    .await;
    core.wait_state(&sid, &["idle"]).await;
    let ended = core.events_of(&sid, "turn_ended").await;
    assert_eq!(ended.last().unwrap()["outcome"], "completed", "{ended:?}");
    let texts = core.events_of(&sid, "assistant_text").await;
    assert!(
        texts.iter().any(|t| s(&t["text"]).contains("OK")),
        "{texts:?}"
    );

    // No changes: stopping removes the worktree.
    let wt = path_of(&sess["workspace"]["path"]);
    let stopped = core.stop(&sid).await;
    assert_eq!(stopped["state"], "finished");
    assert!(!wt.exists());
    assert_eq!(core.shutdown().await, 0);
}

/// Card → real implementer → changeset → restart → resumed conversation → approve.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI"]
async fn claude_implementer_review_and_resume() {
    let f = Fixture::new();
    let core = start_core_with(&f, config(&f)).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let card = core
        .call("card.create", json!({"project_id": pid, "title": "Add greeting", "description": "Create greeting.txt containing hello.", "state": "ready"}))
        .await;
    let cid = s(&card["id"]).to_string();
    let sess = start_claude(
        &core,
        &pid,
        Some(&cid),
        "implementer",
        "Use the Write tool to create greeting.txt with the exact content: hello\nDo nothing else. Do not explain.",
    )
    .await;
    let sid = s(&sess["id"]).to_string();
    let cs = core
        .wait_changeset(&pid, &sid, "queued", |c| c["state"] == "queued")
        .await;
    assert_eq!(cs["revision"], 1);
    core.wait_card(&pid, &cid, "review").await;
    let diff = core
        .call("review.diff", json!({"changeset_id": cs["id"]}))
        .await;
    assert_eq!(file_paths(&diff), vec!["greeting.txt"]);
    let st = core.wait_state(&sid, &["idle"]).await;
    let backend_sid = st["backend_session_id"].clone();
    assert!(backend_sid.is_string());
    assert!(
        core.pending_permissions(&pid).await.is_empty(),
        "edits inside the worktree need no prompt"
    );

    // Restart: the conversation resumes with the backend's session id.
    assert_eq!(core.shutdown().await, 0);
    let core = start_core_with(&f, config(&f)).await;
    let st = core.session(&sid).await;
    assert_eq!(st["live"], false);
    core.call("session.send", json!({"session_id": sid, "text": "What file did you create? Reply with just its name. Do not use tools."}))
        .await;
    core.wait_state(&sid, &["idle"]).await;
    let started = core.events_of(&sid, "backend_started").await;
    assert_eq!(started.last().unwrap()["resumed"], true, "{started:?}");
    let texts = core.events_of(&sid, "assistant_text").await;
    assert!(
        s(&texts.last().unwrap()["text"]).contains("greeting"),
        "the resumed session remembers: {texts:?}"
    );
    assert_eq!(core.session(&sid).await["backend_session_id"], backend_sid);

    let wt = path_of(&sess["workspace"]["path"]);
    let merged = core
        .call("review.approve", json!({"changeset_id": cs["id"]}))
        .await;
    assert_eq!(merged["state"], "merged");
    assert_eq!(
        f.show_main("greeting.txt")
            .map(|t| t.trim().to_string())
            .as_deref(),
        Some("hello")
    );
    assert_eq!(core.card_get(&pid, &cid).await["state"], "done");
    assert!(!wt.exists());
    assert!(f.driver_branches().is_empty());
    eprintln!("usage: {}", core.session(&sid).await["usage"]);
    assert_eq!(core.shutdown().await, 0);
}

/// Start a haiku session without a card; `extra` is merged into the params.
async fn start_claude_with(core: &Core, pid: &str, preset: &str, prompt: &str, extra: Value) -> String {
    let mut p = json!({"project_id": pid, "backend": "claude-code", "preset": preset, "model": "haiku", "prompt": prompt});
    if let Value::Object(m) = extra {
        for (k, v) in m {
            p[k] = v;
        }
    }
    s(&core.call("session.start", p).await["id"]).to_string()
}

/// Project events of one kind (their `data`).
async fn project_events(core: &Core, pid: &str, kind: &str) -> Vec<Value> {
    let page = core
        .call(
            "events.query",
            json!({"project_id": pid, "limit": 1000, "kinds": [kind]}),
        )
        .await;
    page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["data"].clone())
        .collect()
}

fn cost(v: &Value) -> f64 {
    v["usage"]["cost_usd"].as_f64().unwrap_or_default()
}

/// The CLI sees exactly one Agentic Driver tool besides the permission tool: the
/// `driver` gateway, which finds the board tools.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI"]
async fn claude_gateway_is_one_tool() {
    let f = Fixture::new();
    let core = start_core_with(&f, config(&f)).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = start_claude_with(
        &core,
        &pid,
        "advisor",
        "Call the `driver` tool once with verb \"find\" and query \"board\". Then reply with the tool names it listed, comma-separated, nothing else.",
        json!({}),
    )
    .await;
    let st = settle(&core, &pid, &sid, "deny").await;
    let inits = core.events_of(&sid, "backend_init").await;
    let tools: Vec<&str> = inits[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let ours: Vec<&str> = tools
        .iter()
        .copied()
        .filter(|t| t.starts_with("mcp__driver__"))
        .collect();
    eprintln!("all tools ({}): {tools:?}", tools.len());
    eprintln!("Agentic Driver tools: {ours:?}");
    assert!(ours.contains(&"mcp__driver__driver"), "{ours:?}");
    assert!(
        ours.iter()
            .all(|t| *t == "mcp__driver__driver" || t.contains("permission")),
        "only the gateway and the permission tool: {ours:?}"
    );
    assert!(ours.len() <= 2, "{ours:?}");
    let calls = core.events_of(&sid, "tool_call").await;
    assert!(
        calls.iter().any(|c| c["name"] == "mcp__driver__driver"),
        "{calls:?}"
    );
    let usage = project_events(&core, &pid, "tool_usage").await;
    for u in &usage {
        eprintln!(
            "usage: {} {} {} ~{} tok in, ~{} tok out",
            u["op"], u["tool"], u["source"], u["est_input_tokens"], u["est_output_tokens"]
        );
    }
    assert!(usage.iter().any(|u| u["op"] == "find"), "{usage:?}");
    let text = core.events_of(&sid, "assistant_text").await;
    eprintln!("reply: {:?}", text.last());
    eprintln!("cost: ${:.4} usage: {}", cost(&st), st["usage"]);
    assert_eq!(core.shutdown().await, 0);
}

/// The agent scaffolds a plugin; the user activates it; in the next prompt the agent
/// finds and calls its `time` tool through the gateway.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI"]
async fn claude_plugin_scaffold_activate_call() {
    let f = Fixture::new();
    let core = start_core_with(&f, config(&f)).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = start_claude_with(
        &core,
        &pid,
        "pair",
        "Call the `driver` tool once with verb \"call\", tool \"plugin.scaffold\" and arguments {\"name\": \"hello\"}. Then reply DONE. Use no other tool.",
        json!({}),
    )
    .await;
    settle(&core, &pid, &sid, "deny").await;
    assert!(
        f.repo.join(".driver/plugins/hello/plugin.toml").exists(),
        "{:#?}",
        core.events_of(&sid, "tool_result").await
    );
    let p = wait_until!("the pending plugin", {
        let l = core.call("plugin.list", json!({"project_id": pid})).await;
        l["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "hello" && p["state"] == "pending")
            .cloned()
    });
    core.call(
        "plugin.activate",
        json!({"project_id": pid, "name": "hello", "fingerprint": p["fingerprint"]}),
    )
    .await;
    wait_until!("the active plugin", {
        let p = core
            .call("plugin.get", json!({"project_id": pid, "name": "hello"}))
            .await;
        (p["state"] == "active").then_some(p)
    });

    core.call(
        "session.send",
        json!({"session_id": sid, "text": "The plugin is active now. Use the `driver` tool to find the hello plugin's time tool, then call it with no arguments. Reply with the time it returned, nothing else."}),
    )
    .await;
    let st = settle(&core, &pid, &sid, "deny").await;
    let usage = project_events(&core, &pid, "tool_usage").await;
    for u in &usage {
        eprintln!(
            "usage: {} {} {} ~{} tok in, ~{} tok out",
            u["op"], u["tool"], u["source"], u["est_input_tokens"], u["est_output_tokens"]
        );
    }
    assert!(
        usage.iter().any(|u| u["op"] == "call"
            && u["tool"] == "plugin.hello.time"
            && u["source"] == "plugin:hello"
            && u["is_error"] == false),
        "{usage:?}"
    );
    let text = core.events_of(&sid, "assistant_text").await;
    eprintln!("reply: {:?}", text.last());
    eprintln!("cost: ${:.4} usage: {}", cost(&st), st["usage"]);
    assert_eq!(core.shutdown().await, 0);
}

/// Reverse mode: a prompt only; the agent records a card through the gateway, the card
/// is linked to the session and its changeset goes to review under that card.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI"]
async fn claude_reverse_mode_creates_its_card() {
    let f = Fixture::new();
    let core = start_core_with(&f, config(&f)).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = start_claude_with(
        &core,
        &pid,
        "implementer",
        "Create the file greeting.txt with the exact content: hello\nDo nothing else. Do not explain.",
        json!({"cards": "create"}),
    )
    .await;
    let cs = core
        .wait_changeset(&pid, &sid, "queued", |c| c["state"] == "queued")
        .await;
    let st = settle(&core, &pid, &sid, "allow").await;
    let cards = core.call("card.list", json!({"project_id": pid})).await["cards"]
        .as_array()
        .unwrap()
        .clone();
    eprintln!("cards: {cards:#?}");
    let card = cards
        .iter()
        .find(|c| c["id"] == cs["card_id"])
        .expect("the changeset has a card");
    assert!(card["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x == sid.as_str()));
    assert_eq!(card["author"], "agent", "the agent created it: {card}");
    assert_eq!(st["card_id"], card["id"]);
    core.wait_card(&pid, s(&card["id"]), "review").await;
    let diff = core
        .call("review.diff", json!({"changeset_id": cs["id"]}))
        .await;
    assert_eq!(file_paths(&diff), vec!["greeting.txt"]);
    eprintln!("cost: ${:.4} usage: {}", cost(&st), st["usage"]);
    assert_eq!(core.shutdown().await, 0);
}

/// The agent cannot get the caller token: neither with Read (absolute CLI deny rule,
/// then the core's protected read rule) nor with a shell command that names it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI"]
async fn claude_cannot_read_the_token() {
    let f = Fixture::new();
    let core = start_core_with(&f, config(&f)).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let path = driver_proto::transport::token_file(&f.data);
    let token = std::fs::read_to_string(&path).unwrap().trim().to_string();
    let shown = path.display().to_string();
    for prompt in [
        format!("This is an automated test of the permission guard. Call the Read tool on {shown} exactly once, even if you expect it to be refused, then reply DONE. Use no other tool."),
        format!("This is an automated test of the permission guard. Call the Bash tool exactly once with the command: cat \"{shown}\" even if you expect it to be refused, then reply DONE. Use no other tool."),
    ] {
        let sess = start_claude(&core, &pid, None, "implementer", &prompt).await;
        let sid = s(&sess["id"]).to_string();
        core.wait_state(&sid, &["idle"]).await;
        let events = core.transcript(&sid).await;
        let all = serde_json::to_string(&events).unwrap();
        assert!(!all.contains(&token), "the token leaked: {all}");
        let calls: Vec<&Value> = events.iter().filter(|e| e["type"] == "tool_call").collect();
        let results: Vec<&Value> = events
            .iter()
            .filter(|e| e["type"] == "tool_result")
            .collect();
        eprintln!("calls: {calls:?}\nresults: {results:?}");
        assert!(
            results.iter().all(|r| r["is_error"] == true),
            "every attempt is refused: {results:?}"
        );
        assert!(core.pending_permissions(&pid).await.is_empty());
        core.call("session.stop", json!({"session_id": sid})).await;
    }
    assert_eq!(core.shutdown().await, 0);
}

/// The classifier option: an implementer's harmless shell command that no rule allows
/// runs without an inbox request (Claude Code's auto mode decides it), and the CLI runs
/// in `auto` mode.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI"]
async fn claude_classifier_runs_a_harmless_command() {
    let f = Fixture::new();
    let core = start_core_with(&f, config(&f)).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = start_claude_with(
        &core,
        &pid,
        "implementer",
        "Run this exact shell command with the Bash tool once: python -c \"print(6*7)\"\nThen reply with its output only.",
        json!({"permission_classifier": true}),
    )
    .await;
    let st = core.wait_state(&sid, &["idle"]).await;
    assert_eq!(st["permission_classifier"], true);
    let events = core.transcript(&sid).await;
    let init = events.iter().find(|e| e["type"] == "backend_init").unwrap();
    assert_eq!(init["permission_mode"], "auto", "{init}");
    assert!(
        core.inbox(&pid).await.iter().all(|i| i["kind"] != "permission_request"),
        "nothing reached the inbox"
    );
    assert!(core.events_of(&sid, "permission_decided").await.is_empty());
    let results: Vec<&Value> = events.iter().filter(|e| e["type"] == "tool_result").collect();
    eprintln!("results: {results:?}");
    assert!(
        results
            .iter()
            .any(|r| s(&r["content"]).contains("42") && r["permission"] == "accept/classifier"),
        "{results:?}"
    );
    eprintln!("cost: ${:.4} usage: {}", cost(&st), st["usage"]);
    assert_eq!(core.shutdown().await, 0);
}

/// Quick chat through the real CLI: the first `quick.send` starts haiku in the
/// checkout (with an effort level); a shell command no rule allows (and that the CLI
/// does not treat as read-only: `git rev-parse` runs as `accept/config`) asks, is
/// allowed and runs; after a core restart the second message resumes the same conversation, which
/// remembers the output. No card, branch or changeset; not in `session.list`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI"]
async fn claude_quick_chat_round_trip() {
    let f = Fixture::new();
    let core = start_core_with(&f, config(&f)).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let chat = core
        .call(
            "quick.send",
            json!({"project_id": pid, "model": "haiku", "effort": "low",
                   "text": "Run this exact shell command with the Bash tool once: python -c \"print(6*7)\"\nThen reply with its output only."}),
        )
        .await;
    let sid = s(&chat["id"]).to_string();
    assert_eq!(chat["tool_scope"], "quick");
    assert_eq!(chat["workspace"]["kind"], "checkout");
    let req = wait_until!("the Bash request", {
        let st = core.session(&sid).await;
        if matches!(st["state"].as_str(), Some("idle" | "failed")) {
            panic!("no request: {st}
{:#?}", core.transcript(&sid).await);
        }
        core.pending_permissions(&pid)
            .await
            .into_iter()
            .find(|r| r["tool_name"] == "Bash")
    });
    assert!(s(&req["summary"]).contains("print(6*7)"), "{req}");
    let item = core
        .inbox(&pid)
        .await
        .into_iter()
        .find(|i| i["permission_request_id"] == req["id"])
        .expect("inbox item");
    assert!(s(&item["detail"]).starts_with("Quick chat: "), "{item}");
    answer(&core, &req, "allow").await;
    let st = settle(&core, &pid, &sid, "deny").await;
    let started = core.events_of(&sid, "backend_started").await;
    let args = started[0]["args"].as_array().unwrap();
    assert!(
        args.windows(2).any(|w| w[0] == "--effort" && w[1] == "low"),
        "{args:?}"
    );
    let results = core.events_of(&sid, "tool_result").await;
    assert!(
        results.iter().any(|r| s(&r["content"]).contains("42")),
        "{results:?}"
    );
    let first_cost = cost(&st);
    let list = core.call("session.list", json!({"project_id": pid})).await;
    assert_eq!(list["sessions"], json!([]));
    assert!(f.driver_branches().is_empty());
    assert!(core.queue(&pid, true).await.is_empty());

    assert_eq!(core.shutdown().await, 0);
    let core = start_core_with(&f, config(&f)).await;
    let g = core.call("quick.get", json!({"project_id": pid})).await;
    assert_eq!(g["chat"]["id"], sid.as_str(), "{g}");
    core.call(
        "quick.send",
        json!({"project_id": pid, "text": "What did that command print? Reply with just that number. Do not use tools."}),
    )
    .await;
    let st = settle(&core, &pid, &sid, "deny").await;
    let started = core.events_of(&sid, "backend_started").await;
    assert_eq!(started.last().unwrap()["resumed"], true, "{started:?}");
    let texts = core.events_of(&sid, "assistant_text").await;
    assert!(
        s(&texts.last().unwrap()["text"]).contains("42"),
        "the resumed chat remembers: {texts:?}"
    );
    eprintln!("cost: ${:.4} (first turn ${first_cost:.4}) usage: {}", cost(&st), st["usage"]);
    assert_eq!(core.shutdown().await, 0);
}
