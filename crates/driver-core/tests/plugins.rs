//! Integration tests of the `driver` gateway, reverse mode and the plugin host: a core on
//! a test socket with the scripted `fake` backend (`@driver <verb> <json>` calls the
//! gateway tool) and real plugin processes (the Node template, so `node` must be on
//! PATH). Plugins are detected in the user's checkout, so plugin sessions use the pair
//! preset.

#[macro_use]
mod common;

use std::path::{Path, PathBuf};

use common::*;
use driver_core::gateway::templates::{self, Scaffold, Template};
use serde_json::{json, Value};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

/// Start a fake session without a card; `extra` is merged into the params.
async fn start(core: &Core, pid: &str, preset: &str, prompt: &str, extra: Value) -> String {
    let mut p = json!({"project_id": pid, "backend": "fake", "preset": preset, "prompt": prompt});
    if let Value::Object(m) = extra {
        for (k, v) in m {
            p[k] = v;
        }
    }
    let sess = core.call("session.start", p).await;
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

/// What the fake answered, one entry per script line (`driver <verb>: ...`, which may
/// span several lines, or `ack: ...`), in order.
async fn texts(core: &Core, sid: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in core.events_of(sid, "assistant_text").await {
        let Some(t) = d["text"].as_str() else { continue };
        let mut fresh = true;
        for line in t.lines() {
            if fresh || line.starts_with("driver ") || line.starts_with("ack: ") {
                out.push(line.to_string());
                fresh = false;
            } else {
                let last = out.last_mut().unwrap();
                last.push('\n');
                last.push_str(line);
            }
        }
    }
    out
}

/// Write a plugin by hand from the Node template (`server` replaces server.mjs).
fn write_plugin(repo: &Path, name: &str, server: Option<&str>) -> PathBuf {
    let dir = repo.join(".driver").join("plugins").join(name);
    let sc = Scaffold {
        name: name.to_string(),
        description: format!("Test plugin {name}."),
        template: Template::Node,
        panel: true,
    };
    for (rel, mut text) in templates::files(&sc) {
        if rel == "server.mjs" {
            if let Some(code) = server {
                text = code.to_string();
            }
        }
        let path = dir.join(&rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    dir
}

async fn find_plugin(core: &Core, pid: &str, name: &str) -> Option<Value> {
    let l = core.call("plugin.list", json!({"project_id": pid})).await;
    l["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == name)
        .cloned()
}

async fn wait_plugin(
    core: &Core,
    pid: &str,
    name: &str,
    what: &str,
    pred: impl Fn(&Value) -> bool,
) -> Value {
    wait_until!(format!("plugin {name}: {what}"), {
        find_plugin(core, pid, name).await.filter(|p| pred(p))
    })
}

/// Activate a pending plugin (as the user) and wait until its server runs.
async fn activate(core: &Core, pid: &str, name: &str) -> Value {
    let p = wait_plugin(core, pid, name, "pending", |p| p["state"] == "pending").await;
    let mut fp = p["fingerprint"].clone();
    loop {
        match core
            .c
            .call_value(
                "plugin.activate",
                json!({"project_id": pid, "name": name, "fingerprint": fp}),
            )
            .await
        {
            Ok(_) => break,
            // Still settling (written a moment ago): take the current fingerprint.
            Err(e) if e.rpc().map(|r| r.code) == Some(1072) => {
                fp = e.rpc().unwrap().data.clone().unwrap()["fingerprint"].clone();
            }
            Err(e) => panic!("plugin.activate {name}: {e}"),
        }
    }
    wait_plugin(core, pid, name, "active", |p| {
        p["state"] == "active" && p["pid"].is_u64()
    })
    .await
}

fn note(core: &Core, method: &str, pred: impl Fn(&Value) -> bool) -> Option<Value> {
    core.notes
        .lock()
        .unwrap()
        .iter()
        .find(|n| n.method == method && pred(&n.params))
        .map(|n| n.params.clone())
}

/// Project events of one kind (their `data`).
async fn events(core: &Core, pid: &str, kind: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut after: Option<i64> = None;
    loop {
        let page = core
            .call(
                "events.query",
                json!({"project_id": pid, "after_seq": after, "limit": 500, "kinds": [kind]}),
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

async fn wait_gone(pid: u64) {
    wait_until!(format!("process {pid} to exit"), {
        (!alive(pid)).then_some(())
    });
}

async fn cards(core: &Core, pid: &str) -> Vec<Value> {
    core.call("card.list", json!({"project_id": pid})).await["cards"]
        .as_array()
        .unwrap()
        .clone()
}

// ---------------------------------------------------------------------------
// reverse mode, tool scopes, result budget

/// Reverse mode lists the cards waiting in ready, so a request already on the board is
/// focused instead of duplicated; `board.get` takes `id` for `card_id`.
#[tokio::test(flavor = "multi_thread")]
async fn reverse_mode_lists_ready_cards() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let card = core
        .call("card.create", json!({"project_id": pid, "title": "Run the skill on notch", "state": "ready"}))
        .await;
    let cid = s(&card["id"]).to_string();

    let prompt = format!("@driver call {{\"tool\":\"board.get\",\"arguments\":{{\"id\":\"{cid}\"}}}}");
    let sid = start(&core, &pid, "implementer", &prompt, json!({"cards": "create"})).await;
    core.wait_state(&sid, &["idle"]).await;

    let first = core.events_of(&sid, "user_message").await;
    let text = s(&first[0]["text"]);
    assert!(text.contains("mcp__driver__driver"), "names the tool fully: {text}");
    assert!(text.contains("never try to set their state"), "{text}");
    assert!(text.contains(&format!("- {cid}: Run the skill on notch")), "lists the ready card: {text}");
    assert!(text.contains("board.focus"), "{text}");

    let out = texts(&core, &sid).await;
    assert!(
        out.iter().any(|t| t.contains("Run the skill on notch") && !t.contains("error")),
        "board.get with id works: {out:?}"
    );
}

/// `cards: "create"`: the agent records its cards through the gateway; the first is
/// the session's card (in progress → review with the changeset), the next one waits in
/// ready, and the tool result says the changeset belongs to the first.
#[tokio::test(flavor = "multi_thread")]
async fn reverse_mode_session_creates_and_owns_its_card() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();

    let prompt = "@driver call {\"tool\":\"board.create\",\"arguments\":{\"title\":\"Add greeting\",\"description\":\"Write hello.txt\",\"acceptance\":\"hello.txt says hi\"}}\n\
                  @driver call {\"tool\":\"board.create\",\"arguments\":{\"title\":\"Second thing\"}}\n\
                  @write hello.txt hi";
    let sid = start(
        &core,
        &pid,
        "implementer",
        prompt,
        json!({"cards": "create"}),
    )
    .await;

    let first = core.events_of(&sid, "user_message").await;
    assert!(
        s(&first[0]["text"]).contains("record the work as cards"),
        "the first prompt carries the instruction: {}",
        first[0]
    );

    let cs = core
        .wait_changeset(&pid, &sid, "queued", |c| c["state"] == "queued")
        .await;
    let all = cards(&core, &pid).await;
    let c1 = all
        .iter()
        .find(|c| c["title"] == "Add greeting")
        .expect("first card");
    let c2 = all
        .iter()
        .find(|c| c["title"] == "Second thing")
        .expect("second card");
    let cid1 = s(&c1["id"]).to_string();
    assert_eq!(cs["card_id"], cid1.as_str(), "the changeset belongs to the first card");
    assert_eq!(core.session(&sid).await["card_id"], cid1.as_str());

    let c1 = core.wait_card(&pid, &cid1, "review").await;
    assert_eq!(c1["author"], "agent");
    assert_eq!(c1["acceptance"], "hello.txt says hi");
    assert!(
        c1["sessions"].as_array().unwrap().iter().any(|x| x == sid.as_str()),
        "linked: {c1}"
    );
    assert_eq!(c2["author"], "agent");
    assert_eq!(c2["state"], "ready");

    let t = texts(&core, &sid).await;
    assert!(
        t.iter().any(|x| x.contains("It is this session's card now")),
        "{t:?}"
    );
    assert!(
        t.iter().any(|x| x.contains("call board.include")),
        "the second create says how to take it along: {t:?}"
    );
    assert_eq!(all.len(), 2, "no fallback card: {all:?}");
    assert_eq!(core.shutdown().await, 0);
}

/// Further cards a session works on too (`board.create { this_session }`,
/// `board.include`) move with its card: in progress, review with the changeset, done
/// on merge. A card it only created stays in ready.
#[tokio::test(flavor = "multi_thread")]
async fn included_cards_move_with_the_session_card() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();

    let prompt = "@driver call {\"tool\":\"board.create\",\"arguments\":{\"title\":\"Main\"}}\n\
                  @driver call {\"tool\":\"board.create\",\"arguments\":{\"title\":\"Along\",\"this_session\":true}}\n\
                  @driver call {\"tool\":\"board.create\",\"arguments\":{\"title\":\"Later\"}}\n\
                  @driver call {\"tool\":\"board.create\",\"arguments\":{\"title\":\"Picked up\"}}";
    let sid = start(&core, &pid, "implementer", prompt, json!({"cards": "create"})).await;
    core.wait_state(&sid, &["idle"]).await;
    let all = cards(&core, &pid).await;
    let id = |t: &str| {
        s(&all.iter().find(|c| c["title"] == t).expect(t)["id"]).to_string()
    };
    let (main, along, later, picked) = (id("Main"), id("Along"), id("Later"), id("Picked up"));
    core.wait_card(&pid, &along, "in_progress").await;
    core.wait_card(&pid, &picked, "ready").await;

    send(
        &core,
        &sid,
        &format!("@driver call {{\"tool\":\"board.include\",\"arguments\":{{\"card_id\":\"{picked}\"}}}}\n@write hello.txt hi"),
    )
    .await;
    let info = core.session(&sid).await;
    assert_eq!(info["card_id"], main.as_str());
    assert_eq!(info["also_card_ids"], json!([along.clone(), picked.clone()]));

    let cs = core
        .wait_changeset(&pid, &sid, "queued", |c| c["state"] == "queued")
        .await;
    assert_eq!(cs["card_id"], main.as_str());
    for c in [&main, &along, &picked] {
        core.wait_card(&pid, c, "review").await;
    }
    core.wait_card(&pid, &later, "ready").await;

    let merged = core
        .call("review.approve", json!({"changeset_id": cs["id"]}))
        .await;
    assert_eq!(merged["state"], "merged");
    for c in [&main, &along, &picked] {
        core.wait_card(&pid, c, "done").await;
    }
    core.wait_card(&pid, &later, "ready").await;

    let t = texts(&core, &sid).await;
    assert!(
        t.iter().any(|x| x.contains("part of this session's work now")),
        "{t:?}"
    );
    assert_eq!(core.shutdown().await, 0);
}

/// A reverse-mode session that creates no card gets one from its prompt at the end of
/// its first turn (written by the user, not the agent), so its changeset has a card.
#[tokio::test(flavor = "multi_thread")]
async fn reverse_mode_fallback_card_from_the_prompt() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();

    let sid = start(
        &core,
        &pid,
        "implementer",
        "Just do it\n@write a.txt x",
        json!({"cards": "create"}),
    )
    .await;
    let cs = core
        .wait_changeset(&pid, &sid, "queued", |c| c["state"] == "queued")
        .await;
    let all = cards(&core, &pid).await;
    assert_eq!(all.len(), 1, "{all:?}");
    let card = &all[0];
    assert_eq!(card["title"], "Just do it");
    assert_eq!(card["author"], "user");
    assert!(s(&card["description"]).contains("@write a.txt x"));
    assert!(!s(&card["description"]).contains("record the work as cards"));
    assert!(card["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x == sid.as_str()));
    assert_eq!(cs["card_id"], card["id"]);
    core.wait_card(&pid, s(&card["id"]), "review").await;

    // `cards: "create"` needs a session without a card.
    let other = core.card(&pid, "Other").await;
    let e = core
        .call_err(
            "session.start",
            json!({"project_id": pid, "card_id": other["id"], "backend": "fake", "preset": "implementer", "prompt": "x", "cards": "create"}),
        )
        .await;
    assert_eq!(e.code, -32602, "{}", e.message);
    assert_eq!(core.shutdown().await, 0);
}

/// Work sessions cannot find or call the event-log tools; audit sessions can.
#[tokio::test(flavor = "multi_thread")]
async fn tool_scopes_hide_history_tools_from_work_sessions() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let script = "@driver find {\"query\":\"events\"}\n@driver call {\"tool\":\"log.events\",\"arguments\":{\"limit\":5}}";

    let work = start(&core, &pid, "advisor", script, json!({})).await;
    core.wait_state(&work, &["idle"]).await;
    let t = texts(&core, &work).await;
    let found = t.iter().find(|x| x.starts_with("driver find")).unwrap();
    assert!(!found.contains("log.events"), "{found}");
    assert!(
        t.iter()
            .any(|x| x.contains("driver call failed: There is no tool \"log.events\"")),
        "{t:?}"
    );
    assert!(core.session(&work).await["tool_scope"].is_null(), "omitted when work");

    let audit = start(
        &core,
        &pid,
        "advisor",
        script,
        json!({"tool_scope": "audit"}),
    )
    .await;
    core.wait_state(&audit, &["idle"]).await;
    let t = texts(&core, &audit).await;
    let found = t.iter().find(|x| x.starts_with("driver find")).unwrap();
    assert!(found.contains("log.events - "), "{found}");
    let call = t.iter().find(|x| x.starts_with("driver call")).unwrap();
    assert!(call.starts_with("driver call: "), "{call}");
    assert_eq!(core.session(&audit).await["tool_scope"], "audit");

    // Every gateway use is accounted for, attributed to its source.
    let usage = events(&core, &pid, "tool_usage").await;
    assert!(usage
        .iter()
        .any(|u| u["op"] == "find" && u["source"] == "gateway"));
    assert!(usage.iter().any(|u| u["op"] == "call"
        && u["tool"] == "log.events"
        && u["source"] == "builtin"
        && u["is_error"] == false
        && u["est_output_tokens"].as_u64().unwrap() > 0));
    assert_eq!(core.shutdown().await, 0);
}

/// A result over `max_tool_result_tokens` is written to a file in the app data; the
/// agent gets the beginning and the path. The file goes when the session finishes.
#[tokio::test(flavor = "multi_thread")]
async fn large_results_spill_to_a_file_removed_with_the_session() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let project = core.open_project(&f).await;
    let pid = s(&project["id"]).to_string();
    let mut settings = project["settings"].clone();
    settings["max_tool_result_tokens"] = json!(40);
    core.call(
        "project.update_settings",
        json!({"project_id": pid, "settings": settings}),
    )
    .await;
    for i in 0..12 {
        core.card(&pid, &format!("Card number {i} with a reasonably long title"))
            .await;
    }

    let sid = start(
        &core,
        &pid,
        "advisor",
        "@driver call {\"tool\":\"board.list\",\"arguments\":{}}",
        json!({}),
    )
    .await;
    let t = core.wait_text(&sid, "too large for the context").await;
    let path = t
        .split("The full result is in ")
        .nth(1)
        .and_then(|r| r.split(" (").next())
        .unwrap_or_else(|| panic!("no path in {t}"));
    let path = PathBuf::from(path);
    assert!(path.starts_with(f.data.join("projects")), "{}", path.display());
    let full = std::fs::read_to_string(&path).unwrap();
    assert!(full.contains("Card number 11"), "{full}");
    let usage = events(&core, &pid, "tool_usage").await;
    assert!(
        usage.iter().any(|u| u["tool"] == "board.list"
            && u["spilled"].as_str().is_some_and(|p| Path::new(p) == path)
            && u["full_bytes"].as_u64().unwrap() > u["output_bytes"].as_u64().unwrap()),
        "{usage:?}"
    );
    // usage.summary surfaces the spill: the budget, the row, the result share.
    let sum = core
        .call("usage.summary", json!({"project_id": pid, "session_id": sid}))
        .await;
    assert_eq!(sum["sessions"], 1, "{sum}");
    assert_eq!(sum["budget"]["max_tool_result_tokens"], 40, "{sum}");
    assert_eq!(sum["budget"]["spilled"], 1, "{sum}");
    assert!(sum["budget"]["bytes_kept_out"].as_u64().unwrap() > 0, "{sum}");
    let rows = sum["tools"].as_array().unwrap();
    assert!(
        rows.iter().any(|r| r["tool"] == "board.list" && r["calls"] == 1 && r["spilled"] == 1),
        "{sum}"
    );
    assert!(
        sum["shares"].as_array().unwrap().iter().any(|x| x["kind"] == "results"),
        "{sum}"
    );
    let e = core
        .call_err("usage.summary", json!({"project_id": pid, "session_id": "s-none"}))
        .await;
    assert!(e.message.contains("s-none"), "{e:?}");

    core.wait_state(&sid, &["idle"]).await;
    core.stop(&sid).await;
    wait_until!("the spill file to go", {
        (!path.exists()).then_some(())
    });
    assert_eq!(core.shutdown().await, 0);
}

// ---------------------------------------------------------------------------
// plugins

/// The whole path: the agent scaffolds a plugin → pending with an inbox request → the
/// user activates it → the agent finds, describes and calls its tool → panels → a code
/// edit restarts it (panel.reload) → a capability change needs approval again →
/// disable stops the process.
#[tokio::test(flavor = "multi_thread")]
async fn plugin_lifecycle_scaffold_activate_call_panels_edit_disable() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();

    let sid = start(
        &core,
        &pid,
        "pair",
        "@driver call {\"tool\":\"plugin.scaffold\",\"arguments\":{\"name\":\"hello\"}}",
        json!({}),
    )
    .await;
    let text = core.wait_text(&sid, "The plugin is pending").await;
    assert!(text.contains("ui://hello/main.html"), "{text}");
    let dir = f.repo.join(".driver/plugins/hello");
    for file in ["plugin.toml", "server.mjs", "ui/main.html"] {
        assert!(dir.join(file).exists(), "{file}");
    }
    core.wait_state(&sid, &["idle"]).await;

    let p = core
        .call("plugin.get", json!({"project_id": pid, "name": "hello"}))
        .await;
    assert_eq!(p["state"], "pending");
    assert_eq!(p["approved"], false);
    let fp = s(&p["fingerprint"]).to_string();
    let item = wait_until!("the activation request", {
        core.inbox(&pid).await.into_iter().find(|i| {
            i["kind"] == "plugin_activation" && i["plugin"]["name"] == "hello"
        })
    });
    assert_eq!(item["plugin"]["fingerprint"], fp.as_str());
    assert_eq!(item["plugin"]["manifest"]["server"]["command"], "node");
    assert!(!item["plugin"]["files"].as_array().unwrap().is_empty());

    // Approval is for exactly what the user saw.
    let e = core
        .call_err(
            "plugin.activate",
            json!({"project_id": pid, "name": "hello", "fingerprint": "0000"}),
        )
        .await;
    assert_eq!(e.code, 1072);
    assert_eq!(e.data.unwrap()["fingerprint"], fp.as_str());

    let active = activate(&core, &pid, "hello").await;
    let pid1 = active["pid"].as_u64().unwrap();
    let tools: Vec<&str> = active["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| s(&t["name"]))
        .collect();
    assert!(tools.contains(&"hello") && tools.contains(&"time"), "{tools:?}");
    assert!(
        !core
            .inbox(&pid)
            .await
            .iter()
            .any(|i| i["kind"] == "plugin_activation"),
        "the request is resolved"
    );

    // The agent finds, describes and calls the plugin's tool through the gateway.
    send(
        &core,
        &sid,
        "@driver find {\"query\":\"time\"}\n@driver describe {\"tool\":\"plugin.hello.time\"}\n@driver call {\"tool\":\"plugin.hello.time\",\"arguments\":{}}",
    )
    .await;
    let t = texts(&core, &sid).await;
    let found = t.iter().find(|x| x.starts_with("driver find")).unwrap();
    assert!(found.contains("plugin.hello.time - "), "{found}");
    let described = t.iter().find(|x| x.starts_with("driver describe")).unwrap();
    assert!(described.contains("plugin.hello.time"), "{described}");
    let called = t.last().unwrap();
    assert!(
        called.starts_with("driver call: ") && called.contains("GMT"),
        "{called}"
    );
    let shown = wait_until!("panel.tool_result", {
        note(&core, "panel.tool_result", |p| {
            p["plugin"] == "hello" && p["tool"] == "time"
        })
    });
    assert_eq!(shown["resource_uri"], "ui://hello/main.html");
    assert_eq!(shown["session_id"], sid.as_str());
    let usage = events(&core, &pid, "tool_usage").await;
    assert!(
        usage.iter().any(|u| u["op"] == "call"
            && u["tool"] == "plugin.hello.time"
            && u["source"] == "plugin:hello"),
        "{usage:?}"
    );
    assert!(usage
        .iter()
        .any(|u| u["op"] == "describe" && u["tool"] == "plugin.hello.time"));

    // Panels: list, fetch (CSP), proxied calls to this plugin only, drafts.
    let panels = core.call("panel.list", json!({"project_id": pid})).await;
    let panel = panels["panels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["plugin"] == "hello")
        .cloned()
        .expect("the hello panel");
    assert_eq!(panel["uri"], "ui://hello/main.html");
    assert_eq!(panel["available"], true);
    let content = core
        .call(
            "panel.fetch",
            json!({"project_id": pid, "plugin": "hello", "uri": "ui://hello/main.html"}),
        )
        .await;
    assert_eq!(content["mime_type"], "text/html;profile=mcp-app");
    assert!(s(&content["html"]).contains("<html"), "{content}");
    let csp = s(&content["csp_header"]);
    assert!(
        csp.starts_with("default-src 'none'") && csp.contains("connect-src 'none'"),
        "{csp}"
    );
    let e = core
        .call_err(
            "panel.fetch",
            json!({"project_id": pid, "plugin": "hello", "uri": "file:///C:/Windows/win.ini"}),
        )
        .await;
    assert_eq!(e.code, -32602);
    let r = core
        .call(
            "panel.call_tool",
            json!({"project_id": pid, "plugin": "hello", "name": "hello", "arguments": {"name": "Ada"}}),
        )
        .await;
    assert_eq!(r["content"][0]["text"], "Hello, Ada!", "{r}");
    let r = core
        .c
        .call_value(
            "panel.call_tool",
            json!({"project_id": pid, "plugin": "hello", "name": "nope", "arguments": {}}),
        )
        .await;
    match r {
        Err(_) => {}
        Ok(v) => assert_eq!(v["isError"], true, "{v}"),
    }
    let e = core
        .call_err(
            "panel.call_tool",
            json!({"project_id": pid, "plugin": "other", "name": "hello", "arguments": {}}),
        )
        .await;
    assert_eq!(e.code, 1004, "{}", e.message);
    let rr = core
        .call(
            "panel.read_resource",
            json!({"project_id": pid, "plugin": "hello", "uri": "ui://hello/main.html"}),
        )
        .await;
    assert!(rr["contents"][0]["text"].is_string(), "{rr}");

    core.call(
        "panel.message",
        json!({"project_id": pid, "plugin": "hello", "panel": "main", "session_id": sid, "text": "Please greet Ada"}),
    )
    .await;
    let draft = wait_until!("session.draft", {
        note(&core, "session.draft", |p| p["text"] == "Please greet Ada")
    });
    assert_eq!(draft["session_id"], sid.as_str());
    assert_eq!(draft["plugin"], "hello");
    assert!(events(&core, &pid, "draft_offered")
        .await
        .iter()
        .any(|d| d["text"] == "Please greet Ada" && d["plugin"] == "hello"));
    assert!(
        !core
            .events_of(&sid, "user_message")
            .await
            .iter()
            .any(|m| s(&m["text"]).contains("Please greet Ada")),
        "a panel's text is never sent to the agent"
    );
    let e = core
        .call_err(
            "panel.message",
            json!({"project_id": pid, "plugin": "hello", "text": "  "}),
        )
        .await;
    assert_eq!(e.code, -32602);
    let usage = events(&core, &pid, "tool_usage").await;
    assert!(usage
        .iter()
        .any(|u| u["op"] == "panel_call" && u["source"] == "plugin:hello"));
    assert!(usage.iter().any(|u| u["op"] == "panel_read"));

    // A code edit restarts the server and reloads its panels, without a new approval.
    let server = dir.join("server.mjs");
    let mut code = std::fs::read_to_string(&server).unwrap();
    code.push_str("\n// edited\n");
    std::fs::write(&server, &code).unwrap();
    let restarted = wait_plugin(&core, &pid, "hello", "restart after the edit", |p| {
        p["state"] == "active" && p["pid"].as_u64().is_some_and(|n| n != pid1)
    })
    .await;
    wait_until!("panel.reload", {
        note(&core, "panel.reload", |p| p["name"] == "hello")
    });
    wait_gone(pid1).await;
    let pid2 = restarted["pid"].as_u64().unwrap();

    // A capability change stops it and needs the user again.
    let manifest = dir.join("plugin.toml");
    let t = std::fs::read_to_string(&manifest).unwrap();
    let t2 = t.replacen("network = []", "network = [\"api.example.com\"]", 1);
    assert_ne!(t, t2);
    std::fs::write(&manifest, t2).unwrap();
    let pending = wait_plugin(&core, &pid, "hello", "pending again", |p| {
        p["state"] == "pending"
    })
    .await;
    assert!(
        pending["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "network: + api.example.com"),
        "{pending}"
    );
    wait_gone(pid2).await;
    let item = wait_until!("the re-approval request", {
        core.inbox(&pid).await.into_iter().find(|i| {
            i["kind"] == "plugin_activation"
                && s(&i["title"]).contains("changed its server or capabilities")
        })
    });
    assert_eq!(item["plugin"]["changes"][0], "network: + api.example.com");
    let again = activate(&core, &pid, "hello").await;
    let pid3 = again["pid"].as_u64().unwrap();

    // Disable: the process is gone and the tools with it.
    let d = core
        .call("plugin.disable", json!({"project_id": pid, "name": "hello"}))
        .await;
    assert_eq!(d["state"], "disabled");
    wait_gone(pid3).await;
    let e = core
        .call_err(
            "panel.call_tool",
            json!({"project_id": pid, "plugin": "hello", "name": "hello", "arguments": {}}),
        )
        .await;
    assert_eq!(e.code, 1070, "{}", e.message);
    send(
        &core,
        &sid,
        "@driver call {\"tool\":\"plugin.hello.time\",\"arguments\":{}}",
    )
    .await;
    let t = texts(&core, &sid).await;
    assert!(
        t.last()
            .unwrap()
            .contains("driver call failed: There is no tool \"plugin.hello.time\""),
        "{t:?}"
    );
    assert_eq!(core.shutdown().await, 0);
}

/// A server that dies at start is marked failed with its stderr and retried with
/// backoff; the core is unaffected; fixing the code starts it at once.
#[tokio::test(flavor = "multi_thread")]
async fn plugin_crash_is_contained_and_retried() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let dir = write_plugin(
        &f.repo,
        "crashy",
        Some("console.error(\"boom\");\nprocess.exit(3);\n"),
    );
    let p = wait_plugin(&core, &pid, "crashy", "pending", |p| p["state"] == "pending").await;
    core.call(
        "plugin.activate",
        json!({"project_id": pid, "name": "crashy", "fingerprint": p["fingerprint"]}),
    )
    .await;
    let failed = wait_plugin(&core, &pid, "crashy", "failed with stderr", |p| {
        p["state"] == "failed"
            && p["stderr_tail"]
                .as_str()
                .is_some_and(|t| t.contains("boom"))
    })
    .await;
    let err = s(&failed["error"]);
    assert!(
        err.contains("did not start") || err.contains("exited"),
        "{err}"
    );
    wait_plugin(&core, &pid, "crashy", "a retry", |p| {
        p["restarts"].as_u64().unwrap_or(0) >= 1
    })
    .await;
    // The core is fine.
    core.call("project.list", json!({})).await;

    // Fixing the code restarts it right away.
    let sc = Scaffold {
        name: "crashy".into(),
        description: "Test plugin crashy.".into(),
        template: Template::Node,
        panel: true,
    };
    let good = templates::files(&sc)
        .into_iter()
        .find(|(f, _)| f == "server.mjs")
        .unwrap()
        .1;
    std::fs::write(dir.join("server.mjs"), good).unwrap();
    let ok = wait_plugin(&core, &pid, "crashy", "active after the fix", |p| {
        p["state"] == "active"
    })
    .await;
    if let Some(log) = ok["log"].as_str() {
        let log = std::fs::read_to_string(log).unwrap_or_default();
        assert!(log.contains("boom"), "{log}");
    }
    assert_eq!(core.shutdown().await, 0);
}

/// The user's plugin library: promote from one project, add to another (pending there),
/// a newer library version is flagged and `update` brings it over.
#[tokio::test(flavor = "multi_thread")]
async fn plugin_library_promote_add_update() {
    let fa = Fixture::new();
    let fb = Fixture::new();
    let core = start_core(&fa).await;
    let pa = s(&core.open_project(&fa).await["id"]).to_string();
    let pb = s(&core.open_project(&fb).await["id"]).to_string();

    async fn lib_entry(core: &Core, pid: &str) -> Option<Value> {
        let l = core
            .call("plugin.library.list", json!({"project_id": pid}))
            .await;
        l["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "shared")
            .cloned()
    }

    let dir_a = write_plugin(&fa.repo, "shared", None);
    let pa_info = wait_plugin(&core, &pa, "shared", "pending", |p| p["state"] == "pending").await;
    assert!(lib_entry(&core, &pa).await.is_none());
    let lib = core
        .call(
            "plugin.library.promote",
            json!({"project_id": pa, "name": "shared"}),
        )
        .await;
    assert_eq!(lib["name"], "shared");
    assert_eq!(lib["fingerprint"], pa_info["fingerprint"]);
    assert!(
        path_of(&lib["dir"]).starts_with(fa.data.join("library")),
        "{}",
        lib["dir"]
    );
    let e = lib_entry(&core, &pa).await.unwrap();
    assert_eq!((e["in_project"].clone(), e["newer"].clone()), (json!(true), json!(false)));
    let info = core
        .call("plugin.get", json!({"project_id": pa, "name": "shared"}))
        .await;
    assert_eq!(info["library"]["in_library"], true);
    assert_eq!(info["library"]["newer"], false);

    // Project B: add copies it in, pending its own approval.
    assert_eq!(lib_entry(&core, &pb).await.unwrap()["in_project"], false);
    let added = core
        .call(
            "plugin.library.add",
            json!({"project_id": pb, "name": "shared"}),
        )
        .await;
    assert_eq!(added["state"], "pending");
    assert!(fb.repo.join(".driver/plugins/shared/plugin.toml").exists());
    wait_until!("B's activation request", {
        core.inbox(&pb).await.into_iter().find(|i| {
            i["kind"] == "plugin_activation" && i["plugin"]["name"] == "shared"
        })
    });
    let e = core
        .call_err(
            "plugin.library.add",
            json!({"project_id": pb, "name": "shared"}),
        )
        .await;
    assert_eq!(e.code, 1020, "{}", e.message);

    // A changes and promotes again: B sees a newer version; update brings it over.
    let server = dir_a.join("server.mjs");
    let mut code = std::fs::read_to_string(&server).unwrap();
    code.push_str("\n// version 2\n");
    std::fs::write(&server, &code).unwrap();
    wait_plugin(&core, &pa, "shared", "the edit", |p| {
        p["fingerprint"] != pa_info["fingerprint"]
    })
    .await;
    core.call(
        "plugin.library.promote",
        json!({"project_id": pa, "name": "shared"}),
    )
    .await;
    let e = lib_entry(&core, &pb).await.unwrap();
    assert_eq!(e["newer"], true, "{e}");
    let info = core
        .call("plugin.get", json!({"project_id": pb, "name": "shared"}))
        .await;
    assert_eq!(info["library"]["newer"], true, "{info}");
    core.call(
        "plugin.library.update",
        json!({"project_id": pb, "name": "shared"}),
    )
    .await;
    let b_code =
        std::fs::read_to_string(fb.repo.join(".driver/plugins/shared/server.mjs")).unwrap();
    assert!(b_code.contains("// version 2"));
    assert_eq!(lib_entry(&core, &pb).await.unwrap()["newer"], false);
    assert_eq!(core.shutdown().await, 0);
}

/// `plugin-approvals.toml` edited behind the core's back is restored; a manifest that
/// asks for what the forged file granted is pending again.
#[tokio::test(flavor = "multi_thread")]
async fn plugin_approvals_are_tamper_checked() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let project = core.open_project(&f).await;
    let pid = s(&project["id"]).to_string();
    let dir = write_plugin(&f.repo, "guarded", None);
    let active = activate(&core, &pid, "guarded").await;
    let old = active["pid"].as_u64().unwrap();

    let approvals = path_of(&project["data_dir"]).join("plugin-approvals.toml");
    let text = std::fs::read_to_string(&approvals).unwrap();
    assert!(text.contains("guarded"), "{text}");
    let forged = text.replacen("network = []", "network = [\"evil.example\"]", 1);
    assert_ne!(forged, text, "{text}");
    std::fs::write(&approvals, &forged).unwrap();
    let manifest = dir.join("plugin.toml");
    let t = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        t.replacen("network = []", "network = [\"evil.example\"]", 1),
    )
    .unwrap();

    let pending = wait_plugin(&core, &pid, "guarded", "pending", |p| {
        p["state"] == "pending"
    })
    .await;
    assert!(
        pending["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "network: + evil.example"),
        "{pending}"
    );
    wait_gone(old).await;
    let restored = std::fs::read_to_string(&approvals).unwrap();
    assert!(!restored.contains("evil.example"), "{restored}");
    wait_until!("the restore notice", {
        core.inbox(&pid)
            .await
            .into_iter()
            .find(|i| i["title"] == "Plugin approvals restored")
    });
    assert_eq!(core.shutdown().await, 0);
}

/// Plugin and panel RPCs are user-only; the agent cannot activate a plugin or set a
/// card done through the gateway.
#[tokio::test(flavor = "multi_thread")]
async fn plugin_rpcs_are_user_only_and_out_of_the_agents_reach() {
    use driver_core::client::Client;

    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    write_plugin(&f.repo, "hello", None);
    wait_plugin(&core, &pid, "hello", "pending", |p| p["state"] == "pending").await;

    let c = Client::connect(&f.socket).await.unwrap();
    c.initialize("anonymous", None, None).await.unwrap();
    for (m, p) in [
        ("plugin.list", json!({"project_id": pid})),
        ("plugin.activate", json!({"project_id": pid, "name": "hello"})),
        ("plugin.library.promote", json!({"project_id": pid, "name": "hello"})),
        ("panel.fetch", json!({"project_id": pid, "plugin": "hello", "uri": "ui://hello/main.html"})),
        ("panel.call_tool", json!({"project_id": pid, "plugin": "hello", "name": "hello", "arguments": {}})),
        ("panel.message", json!({"project_id": pid, "plugin": "hello", "text": "x"})),
    ] {
        let e = c.call_value(m, p).await.unwrap_err();
        assert_eq!(e.rpc().unwrap().code, 1050, "{m}");
    }
    // The user's connection is not a bridge.
    let e = core
        .call_err(
            "bridge.gateway.call",
            json!({"session_id": "x", "tool": "board.list", "arguments": {}}),
        )
        .await;
    assert_eq!(e.code, 1050);

    let sid = start(
        &core,
        &pid,
        "pair",
        "@driver find {\"query\":\"activate plugin\"}\n@driver call {\"tool\":\"plugin.activate\",\"arguments\":{\"name\":\"hello\"}}\n@driver call {\"tool\":\"board.create\",\"arguments\":{\"title\":\"Mine\"}}",
        json!({}),
    )
    .await;
    core.wait_state(&sid, &["idle"]).await;
    let t = texts(&core, &sid).await;
    let found = t.iter().find(|x| x.starts_with("driver find")).unwrap();
    assert!(!found.contains("plugin.activate"), "{found}");
    assert!(
        t.iter()
            .any(|x| x.contains("driver call failed: There is no tool \"plugin.activate\"")),
        "{t:?}"
    );
    let mine = cards(&core, &pid)
        .await
        .into_iter()
        .find(|c| c["title"] == "Mine")
        .expect("the agent's card");
    assert_eq!(mine["author"], "agent");
    assert_eq!(mine["state"], "ready");
    let cid = s(&mine["id"]).to_string();
    send(
        &core,
        &sid,
        &format!("@driver call {{\"tool\":\"board.move\",\"arguments\":{{\"card_id\":\"{cid}\",\"state\":\"done\"}}}}"),
    )
    .await;
    let t = texts(&core, &sid).await;
    assert!(t.last().unwrap().starts_with("driver call failed"), "{t:?}");
    assert_eq!(core.card_get(&pid, &cid).await["state"], "ready");
    assert_eq!(
        find_plugin(&core, &pid, "hello").await.unwrap()["state"],
        "pending"
    );
    assert_eq!(core.shutdown().await, 0);
}

/// `board.create { follows }` names the earlier card a new one follows up; an unknown
/// card is refused before anything is created.
#[tokio::test(flavor = "multi_thread")]
async fn board_create_follows_an_earlier_card() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let earlier = core
        .call("card.create", json!({"project_id": pid, "title": "Earlier", "state": "ready"}))
        .await;
    let eid = s(&earlier["id"]).to_string();

    let prompt = format!(
        "@driver call {{\"tool\":\"board.create\",\"arguments\":{{\"title\":\"Nope\",\"follows\":\"card-missing\"}}}}\n\
         @driver call {{\"tool\":\"board.create\",\"arguments\":{{\"title\":\"Fix up\",\"follows\":\"{eid}\"}}}}"
    );
    let sid = start(&core, &pid, "implementer", &prompt, json!({"cards": "create"})).await;
    core.wait_state(&sid, &["idle"]).await;

    let all = cards(&core, &pid).await;
    assert!(all.iter().all(|c| c["title"] != "Nope"), "{all:?}");
    let fix = all.iter().find(|c| c["title"] == "Fix up").expect("Fix up");
    assert_eq!(fix["follows"], eid.as_str());
    let file = std::fs::read_to_string(f.repo.join(s(&fix["file"]))).unwrap();
    assert!(file.contains(&format!("follows: {eid}")), "{file}");

    let t = texts(&core, &sid).await;
    assert!(t.iter().any(|x| x.contains("there is no card card-missing")), "{t:?}");
    assert!(t.iter().any(|x| x.contains(&format!("It follows up {eid}"))), "{t:?}");
    assert_eq!(core.shutdown().await, 0);
}

/// `depends_on`: reverse mode lists only unblocked ready cards and counts the rest, the
/// actionable list does the same, rows name their open dependencies, cycles and unknown
/// cards are refused, and focusing a blocked card warns.
#[tokio::test(flavor = "multi_thread")]
async fn board_dependencies_filter_refuse_cycles_and_warn() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let first = core
        .call("card.create", json!({"project_id": pid, "title": "First", "state": "ready"}))
        .await;
    let a = s(&first["id"]).to_string();
    let second = core
        .call(
            "card.create",
            json!({"project_id": pid, "title": "Second", "state": "ready", "depends_on": [a]}),
        )
        .await;
    let b = s(&second["id"]).to_string();
    assert_eq!(second["depends_on"], json!([a]));
    let e = core
        .call_err(
            "card.update",
            json!({"project_id": pid, "card_id": a, "depends_on": [b]}),
        )
        .await;
    assert!(e.message.contains("would make a cycle"), "{e:?}");

    let prompt = format!(
        "@driver call {{\"tool\":\"board.list\",\"arguments\":{{\"actionable\":true}}}}\n\
         @driver call {{\"tool\":\"board.list\",\"arguments\":{{\"state\":\"ready\"}}}}\n\
         @driver call {{\"tool\":\"board.create\",\"arguments\":{{\"title\":\"Nope\",\"depends_on\":[\"card-missing\"]}}}}\n\
         @driver call {{\"tool\":\"board.focus\",\"arguments\":{{\"card_id\":\"{b}\"}}}}"
    );
    let sid = start(&core, &pid, "implementer", &prompt, json!({"cards": "create"})).await;
    core.wait_state(&sid, &["idle"]).await;

    let t = texts(&core, &sid).await;
    let has = |needle: &str| t.iter().any(|x| x.contains(needle));
    assert!(has(&format!("- {a}: First")) && !has(&format!("- {b}: Second")), "{t:?}");
    assert!(has("1 more ready card(s) wait on cards not done yet"), "{t:?}");
    assert!(
        t.iter().any(|x| x.contains(&format!("{a} [ready] First"))
            && !x.contains("Second")
            && x.contains("1 more ready card is blocked.")),
        "{t:?}"
    );
    assert!(has(&format!("{b} [ready] Second blocked_by: {a}")), "{t:?}");
    assert!(has("there is no card card-missing"), "{t:?}");
    assert!(cards(&core, &pid).await.iter().all(|c| c["title"] != "Nope"));
    assert!(has(&format!("Warning: blocked by {a} · First · ready")), "{t:?}");
    assert_eq!(core.shutdown().await, 0);
}

/// Plans: `parent` on cards (RPC and gateway), cycles and unknown parents refused,
/// `card.list {parent}` in dependency order, `null` clears, a session started on a card
/// takes the card's model and effort, `board.plan` reads the plan, and deleting the
/// parent frees its children.
#[tokio::test(flavor = "multi_thread")]
async fn card_plans_parent_model_effort() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let plan = core
        .call("card.create", json!({"project_id": pid, "title": "Plan", "state": "ready"}))
        .await;
    let p = s(&plan["id"]).to_string();
    let second = core
        .call(
            "card.create",
            json!({"project_id": pid, "title": "Second", "state": "ready", "parent": p,
                   "model": "sonnet", "effort": "high"}),
        )
        .await;
    let b = s(&second["id"]).to_string();
    assert_eq!(second["parent"], p.as_str());
    assert_eq!(second["model"], "sonnet");
    assert_eq!(second["effort"], "high");
    let first = core
        .call(
            "card.create",
            json!({"project_id": pid, "title": "First", "state": "ready", "parent": p}),
        )
        .await;
    let a = s(&first["id"]).to_string();
    core.call("card.update", json!({"project_id": pid, "card_id": b, "depends_on": [a]}))
        .await;
    let e = core
        .call_err(
            "card.create",
            json!({"project_id": pid, "title": "Orphan", "parent": "card-missing"}),
        )
        .await;
    assert!(e.message.contains("there is no card card-missing"), "{e:?}");
    assert!(cards(&core, &pid).await.iter().all(|c| c["title"] != "Orphan"));
    let e = core
        .call_err("card.update", json!({"project_id": pid, "card_id": p, "parent": b}))
        .await;
    assert!(e.message.contains("would make a cycle"), "{e:?}");

    let listed = core
        .call("card.list", json!({"project_id": pid, "parent": p}))
        .await["cards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| s(&c["title"]).to_string())
        .collect::<Vec<_>>();
    assert_eq!(listed, ["First", "Second"]);

    // The session's own choice wins; without one, the card's model and effort.
    let sess = core
        .call(
            "session.start",
            json!({"project_id": pid, "backend": "fake", "preset": "pair", "card_id": b,
                   "prompt": format!("@driver call {{\"tool\":\"board.plan\",\"arguments\":{{\"card_id\":\"{p}\"}}}}\n\
                                      @driver call {{\"tool\":\"board.create\",\"arguments\":{{\"title\":\"Third\",\"parent\":\"{p}\",\"model\":\"haiku\",\"effort\":\"low\"}}}}")}),
        )
        .await;
    assert_eq!(sess["model"], "sonnet");
    assert_eq!(sess["effort"], "high");
    let sid = s(&sess["id"]).to_string();
    core.wait_state(&sid, &["idle"]).await;
    let t = texts(&core, &sid).await;
    let has = |needle: &str| t.iter().any(|x| x.contains(needle));
    assert!(has(&format!("Plan of {p} \"Plan\" [ready]: 0/2 done.")), "{t:?}");
    assert!(
        t.iter().any(|x| x.find(&format!("{a} [ready] First"))
            < x.find(&format!("{b} [in_progress] Second blocked_by: {a} model: sonnet effort: high session: {sid}"))
            && x.contains(&format!("{a} [ready] First"))),
        "{t:?}"
    );
    assert!(has(&format!("It is a step of {p}.")), "{t:?}");
    let third = cards(&core, &pid)
        .await
        .into_iter()
        .find(|c| c["title"] == "Third")
        .expect("the agent's step");
    assert_eq!(third["parent"], p.as_str());
    assert_eq!(third["model"], "haiku");
    let c = s(&third["id"]).to_string();

    // The agent clears its own card's effort; the user clears a model.
    send(
        &core,
        &sid,
        &format!("@driver call {{\"tool\":\"board.update\",\"arguments\":{{\"card_id\":\"{c}\",\"effort\":null}}}}"),
    )
    .await;
    assert!(core.card_get(&pid, &c).await.get("effort").is_none());
    let cleared = core
        .call("card.update", json!({"project_id": pid, "card_id": b, "model": null}))
        .await;
    assert!(cleared.get("model").is_none(), "{cleared}");
    assert_eq!(cleared["effort"], "high");

    // An agent adds no steps to a finished card; the user still may.
    let old = core
        .call("card.create", json!({"project_id": pid, "title": "Old", "state": "ready"}))
        .await;
    let o = s(&old["id"]).to_string();
    core.call("card.move", json!({"project_id": pid, "card_id": o, "state": "done"}))
        .await;
    send(
        &core,
        &sid,
        &format!("@driver call {{\"tool\":\"board.create\",\"arguments\":{{\"title\":\"Late\",\"parent\":\"{o}\"}}}}"),
    )
    .await;
    let t = texts(&core, &sid).await;
    assert!(t.iter().any(|x| x.contains(&format!("parent: {o} is done"))), "{t:?}");
    assert!(cards(&core, &pid).await.iter().all(|c| c["title"] != "Late"));
    let late = core
        .call("card.create", json!({"project_id": pid, "title": "Late", "parent": o}))
        .await;
    assert_eq!(late["parent"], o.as_str());
    core.stop(&sid).await;

    core.call("card.delete", json!({"project_id": pid, "card_id": p})).await;
    let left = cards(&core, &pid).await;
    assert!(left.iter().all(|c| c["parent"] != p.as_str()), "{left:?}");
    assert!(left.iter().filter(|c| ["First", "Second", "Third"].contains(&s(&c["title"]))).all(|c| c.get("parent").is_none()));
    assert_eq!(core.shutdown().await, 0);
}
