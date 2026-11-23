//! Integration tests of external MCP servers (connections): a core on a test socket
//! with the scripted `fake` backend (`@driver <verb> <json>` calls the gateway tool)
//! and a real stdio MCP server process (a small Node script, so `node` must be on
//! PATH). Secrets live in memory (`DRIVER_SECRET_STORE=memory`, set by the harness).

#[macro_use]
mod common;

use std::path::{Path, PathBuf};

use common::*;
use serde_json::{json, Value};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

/// A stdio MCP server: `echo` (read-only; also reports the API_TOKEN it got from its
/// environment) and `big` (a result over any small budget).
const SERVER: &str = r#"import { createInterface } from "node:readline";
const rl = createInterface({ input: process.stdin });
const send = (m) => process.stdout.write(JSON.stringify(m) + "\n");
const tools = [
  { name: "echo", description: "Echo the text back.", inputSchema: { type: "object", properties: { text: { type: "string" } } }, annotations: { readOnlyHint: true } },
  { name: "big", description: "Return a large result.", inputSchema: { type: "object", properties: {} } },
];
rl.on("line", (line) => {
  let m;
  try { m = JSON.parse(line); } catch { return; }
  if (m.id === undefined) return;
  if (m.method === "initialize") {
    send({ jsonrpc: "2.0", id: m.id, result: { protocolVersion: m.params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: "fake", version: "1" } } });
  } else if (m.method === "tools/list") {
    send({ jsonrpc: "2.0", id: m.id, result: { tools } });
  } else if (m.method === "tools/call") {
    const a = m.params.arguments || {};
    const text = m.params.name === "echo"
      ? `echo: ${a.text} token=${process.env.API_TOKEN || "-"}`
      : "word ".repeat(3000);
    send({ jsonrpc: "2.0", id: m.id, result: { content: [{ type: "text", text }] } });
  } else {
    send({ jsonrpc: "2.0", id: m.id, error: { code: -32601, message: "no such method" } });
  }
});
"#;

fn write_server(f: &Fixture) -> String {
    let path: PathBuf = f.base.path().join("fake-mcp.mjs");
    std::fs::write(&path, SERVER).unwrap();
    path.to_string_lossy().replace('\\', "/")
}

/// Start a fake pair session without a card.
async fn start(core: &Core, pid: &str, prompt: &str) -> String {
    let sess = core
        .call(
            "session.start",
            json!({"project_id": pid, "backend": "fake", "preset": "pair", "prompt": prompt}),
        )
        .await;
    s(&sess["id"]).to_string()
}

async fn send(core: &Core, sid: &str, text: &str) {
    core.wait_state(sid, &["idle"]).await;
    let before = core.turns(sid).await;
    core.call("session.send", json!({"session_id": sid, "text": text}))
        .await;
    wait_until!("the turn to end", {
        (core.turns(sid).await > before).then_some(())
    });
    core.wait_state(sid, &["idle"]).await;
}

async fn all_text(core: &Core, sid: &str) -> String {
    let mut out = String::new();
    for d in core.events_of(sid, "assistant_text").await {
        if let Some(t) = d["text"].as_str() {
            out.push_str(t);
            out.push('\n');
        }
    }
    out
}

async fn server(core: &Core, pid: &str, name: &str) -> Option<Value> {
    let l = core.call("mcp.list", json!({"project_id": pid})).await;
    l["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["name"] == name)
        .cloned()
}

async fn wait_server(
    core: &Core,
    pid: &str,
    name: &str,
    what: &str,
    pred: impl Fn(&Value) -> bool,
) -> Value {
    wait_until!(format!("MCP server {name}: {what}"), {
        server(core, pid, name).await.filter(|x| pred(x))
    })
}

/// Project events of one kind (their `data`).
async fn events(core: &Core, pid: &str, kind: &str) -> Vec<Value> {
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

/// The user connects a stdio server with a secret in its environment: it connects in
/// the background, its tools are found and called through the gateway (namespaced,
/// budgeted, accounted as `mcp:<server>`), `mcp.list` shows the cost, the secret value
/// never shows up in a result, event or log, and switching it off stops it.
#[tokio::test(flavor = "multi_thread")]
async fn user_server_is_found_called_budgeted_and_switched_off() {
    let f = Fixture::new();
    let script = write_server(&f);
    let core = start_core(&f).await;
    let project = core.open_project(&f).await;
    let pid = s(&project["id"]).to_string();
    let mut settings = project["settings"].clone();
    settings["max_tool_result_tokens"] = json!(200);
    core.call(
        "project.update_settings",
        json!({"project_id": pid, "settings": settings}),
    )
    .await;

    // Secrets: write-only.
    let st = core
        .call("mcp.secret_status", json!({"names": ["API_TOKEN"]}))
        .await;
    assert_eq!(st["secrets"][0]["set"], false);
    let r = core
        .call("mcp.secret_set", json!({"name": "API_TOKEN", "value": "tok-s3cret"}))
        .await;
    assert_eq!(r, json!({"name": "API_TOKEN", "set": true}));
    let e = core
        .call_err("mcp.secret_set", json!({"name": "bad name", "value": "x"}))
        .await;
    assert_eq!(e.code, -32602, "{}", e.message);

    // A secret placeholder in the command line is refused.
    let e = core
        .call_err(
            "mcp.save",
            json!({"project_id": pid, "scope": "project", "server": {
                "name": "bad", "transport": {"type": "stdio", "command": "node", "args": ["${secret:API_TOKEN}"]}
            }}),
        )
        .await;
    assert_eq!(e.code, -32602, "{}", e.message);

    let saved = core
        .call(
            "mcp.save",
            json!({"project_id": pid, "scope": "project", "server": {
                "name": "t1",
                "description": "Test server.",
                "transport": {"type": "stdio", "command": "node", "args": [script], "env": {"API_TOKEN": "${secret:API_TOKEN}"}}
            }}),
        )
        .await;
    assert_eq!(saved["scope"], "project");
    assert_eq!(saved["secrets"], json!([{"name": "API_TOKEN", "set": true}]));
    let info = wait_server(&core, &pid, "t1", "connected", |x| x["state"] == "connected").await;
    let tools: Vec<&str> = info["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| s(&t["name"]))
        .collect();
    assert_eq!(tools, ["mcp.t1.echo", "mcp.t1.big"], "{info}");
    assert!(info["est_tokens"].as_u64().unwrap() > 0, "the cost is shown: {info}");
    assert!(info["pid"].is_u64());
    let pid_t1 = info["pid"].as_u64().unwrap();

    let sid = start(
        &core,
        &pid,
        "@driver find {\"query\":\"echo\"}\n\
         @driver describe {\"tool\":\"mcp.t1.echo\"}\n\
         @driver call {\"tool\":\"mcp.t1.echo\",\"arguments\":{\"text\":\"hi\"}}\n\
         @driver call {\"tool\":\"mcp.t1.big\",\"arguments\":{}}\n\
         @driver call {\"tool\":\"mcp.list\",\"arguments\":{}}",
    )
    .await;
    core.wait_state(&sid, &["idle"]).await;
    let t = all_text(&core, &sid).await;
    assert!(t.contains("mcp.t1.echo - Echo the text back."), "{t}");
    assert!(t.contains("\"text\""), "describe shows the schema: {t}");
    assert!(t.contains("echo: hi token=tok-s3cret"), "the env secret reached the server: {t}");
    assert!(t.contains("too large for the context"), "spilled: {t}");
    assert!(t.contains("t1 [connected] project: 2 tools"), "{t}");

    let usage = events(&core, &pid, "tool_usage").await;
    let calls: Vec<&Value> = usage
        .iter()
        .filter(|u| u["op"] == "call" && u["source"] == "mcp:t1")
        .collect();
    assert_eq!(calls.len(), 2, "{usage:?}");
    assert!(calls.iter().any(|u| u["tool"] == "mcp.t1.big" && u["spilled"].is_string()));

    let info = server(&core, &pid, "t1").await.unwrap();
    assert_eq!(info["calls"], 2);
    assert!(info["result_tokens"].as_u64().unwrap() > 0, "{info}");

    // The value never leaves the keychain through the core's own channels (the
    // server itself may of course print it, as this one does on purpose).
    let listed = core.call("mcp.list", json!({"project_id": pid})).await;
    assert!(!listed.to_string().contains("tok-s3cret"));
    for n in core.notes.lock().unwrap().iter() {
        if n.method.starts_with("mcp.") {
            assert!(!n.params.to_string().contains("tok-s3cret"), "{}", n.method);
        }
    }
    let log = std::fs::read_to_string(s(&info["log"])).unwrap_or_default();
    assert!(!log.contains("tok-s3cret"), "{log}");

    // Off in this project: the process stops and the tools disappear.
    let off = core
        .call("mcp.set_enabled", json!({"project_id": pid, "name": "t1", "enabled": false}))
        .await;
    assert_eq!(off["state"], "disabled");
    wait_until!("the server to exit", {
        (!alive(pid_t1)).then_some(())
    });
    send(&core, &sid, "@driver find {\"query\":\"echo\"}").await;
    let t = all_text(&core, &sid).await;
    assert!(
        t.rsplit("driver find").next().is_some_and(|last| !last.contains("mcp.t1.echo")),
        "{t}"
    );

    // On again: the tools come back from the cache without starting the server.
    let on = core
        .call("mcp.set_enabled", json!({"project_id": pid, "name": "t1", "enabled": true}))
        .await;
    assert_eq!(on["state"], "idle", "{on}");
    assert_eq!(on["tools_cached"], true);
    assert_eq!(on["tools"].as_array().unwrap().len(), 2);

    core.call("mcp.remove", json!({"project_id": pid, "name": "t1"}))
        .await;
    assert!(server(&core, &pid, "t1").await.is_none());
    assert!(core.saw_notification("mcp.removed"));
    assert_eq!(core.shutdown().await, 0);
}

/// An agent asks for a server: it waits as pending (no tools, never started) with an
/// inbox item; accepting the item connects it and its cost shows; rejecting another
/// one removes it. Agents cannot remove global servers.
#[tokio::test(flavor = "multi_thread")]
async fn agent_added_server_needs_the_users_approval() {
    let f = Fixture::new();
    let script = write_server(&f);
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();

    let add = |name: &str| {
        format!(
            "@driver call {{\"tool\":\"mcp.add\",\"arguments\":{{\"name\":\"{name}\",\"description\":\"Asked by the agent.\",\"command\":\"node\",\"args\":[\"{script}\"],\"env\":{{\"API_TOKEN\":\"${{secret:AGENT_TOKEN}}\"}},\"secrets\":[\"AGENT_TOKEN\"]}}}}"
        )
    };
    let sid = start(&core, &pid, &format!("{}\n{}", add("t2"), add("t3"))).await;
    core.wait_state(&sid, &["idle"]).await;
    let t = all_text(&core, &sid).await;
    assert!(t.contains("t2 waits for the user's approval"), "{t}");
    assert!(t.contains("AGENT_TOKEN"), "names the missing secret: {t}");

    let pending = server(&core, &pid, "t2").await.unwrap();
    assert_eq!(pending["state"], "pending");
    assert_eq!(pending["requested_by"], sid.as_str());
    assert!(pending["pid"].is_null());
    assert!(pending["tools"].as_array().unwrap().is_empty());
    assert_eq!(pending["secrets"], json!([{"name": "AGENT_TOKEN", "set": false}]));

    let items = core.inbox(&pid).await;
    let item = |name: &str| {
        items
            .iter()
            .find(|i| i["kind"] == "mcp_approval" && i["mcp"]["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("no inbox item for {name}: {items:?}"))
    };
    let (i2, i3) = (item("t2"), item("t3"));
    assert_eq!(i2["actions"], json!(["accept", "reject"]));
    assert_eq!(i2["mcp"]["fingerprint"], pending["fingerprint"]);

    // Accepted before its secret is set: it fails on the missing secret; setting the
    // secret then connects it without another step.
    let r = core
        .call("inbox.resolve", json!({"item_id": i2["id"], "action": "accept"}))
        .await;
    assert_eq!(r["state"], "resolved", "{r}");
    let failed = wait_server(&core, &pid, "t2", "failed", |x| x["state"] == "error").await;
    assert!(s(&failed["error"]).contains("AGENT_TOKEN"), "{failed}");
    core.call("mcp.secret_set", json!({"name": "AGENT_TOKEN", "value": "agent-tok"}))
        .await;
    let info = wait_server(&core, &pid, "t2", "connected", |x| x["state"] == "connected").await;
    assert!(info["est_tokens"].as_u64().unwrap() > 0, "{info}");
    assert_eq!(info["tools"].as_array().unwrap().len(), 2);

    let r = core
        .call("inbox.resolve", json!({"item_id": i3["id"], "action": "reject"}))
        .await;
    assert_eq!(r["state"], "resolved", "{r}");
    assert!(server(&core, &pid, "t3").await.is_none(), "rejected = removed");

    send(
        &core,
        &sid,
        "@driver call {\"tool\":\"mcp.t2.echo\",\"arguments\":{\"text\":\"yo\"}}",
    )
    .await;
    let t = all_text(&core, &sid).await;
    assert!(t.contains("echo: yo token=agent-tok"), "{t}");

    // A global server: the agent may switch it off here but not remove it.
    core.call(
        "mcp.save",
        json!({"project_id": pid, "scope": "global", "server": {
            "name": "g1", "transport": {"type": "http", "url": "http://127.0.0.1:9/mcp"}
        }}),
    )
    .await;
    send(
        &core,
        &sid,
        "@driver call {\"tool\":\"mcp.remove\",\"arguments\":{\"name\":\"g1\"}}\n\
         @driver call {\"tool\":\"mcp.disable\",\"arguments\":{\"name\":\"g1\"}}",
    )
    .await;
    let t = all_text(&core, &sid).await;
    assert!(t.contains("only the user can remove it"), "{t}");
    let g1 = server(&core, &pid, "g1").await.unwrap();
    assert_eq!(g1["scope"], "global");
    assert_eq!(g1["state"], "disabled");
    assert!(Path::new(&f.data.join("connections.toml")).exists());

    assert_eq!(core.shutdown().await, 0);
}

fn alive(pid: u64) -> bool {
    #[cfg(windows)]
    {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .any(|w| w == pid.to_string())
    }
    #[cfg(not(windows))]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
}
