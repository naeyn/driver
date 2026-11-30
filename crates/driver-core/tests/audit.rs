//! Integration tests of the audit wiring: hints, proposals, the token gate, reference
//! repositories, checks on review, skills, the manual, init mode, `plugin.file`, the
//! panel restrictions and the trust boundary. A core on a test socket with the scripted
//! `fake` backend (`@driver call {...}` calls a gateway tool; every other line is
//! acknowledged). A fake turn reports 15 tokens. The two tests at the end call the real
//! `claude` CLI with haiku and are ignored by default.

#[macro_use]
mod common;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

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

/// One fake script line calling a gateway tool.
fn call_line(tool: &str, args: Value) -> String {
    format!(
        "@driver call {}",
        serde_json::to_string(&json!({"tool": tool, "arguments": args})).unwrap()
    )
}

/// Send one gateway call to an idle fake session; returns the fake's answer line.
async fn call_tool(core: &Core, sid: &str, tool: &str, args: Value) -> String {
    let before = texts(core, sid).await.len();
    send(core, sid, &call_line(tool, args)).await;
    let t = texts(core, sid).await;
    t[before..]
        .iter()
        .find(|x| x.starts_with("driver call"))
        .cloned()
        .unwrap_or_else(|| panic!("no answer to {tool}: {:?}", &t[before..]))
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

async fn cards(core: &Core, pid: &str) -> Vec<Value> {
    core.call("card.list", json!({"project_id": pid})).await["cards"]
        .as_array()
        .unwrap()
        .clone()
}

async fn wait_inbox(core: &Core, pid: &str, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
    wait_until!(format!("inbox item: {what}"), {
        core.inbox(pid).await.into_iter().find(|i| pred(i))
    })
}

/// Replace the project's audit settings.
async fn set_audit(core: &Core, pid: &str, audit: Value) {
    let project = core
        .call("project.get", json!({"project_id": pid}))
        .await;
    let mut settings = project["settings"].clone();
    settings["audit"] = audit;
    core.call(
        "project.update_settings",
        json!({"project_id": pid, "settings": settings}),
    )
    .await;
}

async fn proposals(core: &Core, pid: &str, include_decided: bool) -> Vec<Value> {
    core.call(
        "proposal.list",
        json!({"project_id": pid, "include_decided": include_decided}),
    )
    .await["proposals"]
        .as_array()
        .unwrap()
        .clone()
}

fn guideline_draft(name: &str, body: &str, evidence: Value) -> Value {
    json!({
        "title": format!("Guideline {name}"),
        "rationale": "The log shows it.",
        "target": {"kind": "guideline", "name": name},
        "action": "add",
        "content": {"type": "full", "text": format!("---\ntitle: {name}\n---\n\n{body}\n")},
        "evidence": [evidence],
    })
}

fn readme_evidence() -> Value {
    json!({"source": "file", "path": "README.md", "line": 1, "note": "the readme"})
}

fn slash(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

// ---------------------------------------------------------------------------
// audit sessions

/// `audit.start` runs an advisor session with the audit tool scope and a token gate;
/// at the limit it pauses (inbox item, `session.send` refused) until `audit.continue`
/// raises the limit and resumes it.
#[tokio::test(flavor = "multi_thread")]
async fn audit_session_pauses_at_its_token_limit_and_continues() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    set_audit(&core, &pid, json!({"audit_token_limit": 10})).await;

    let sess = core
        .call("audit.start", json!({"project_id": pid, "backend": "fake"}))
        .await;
    let sid = s(&sess["id"]).to_string();
    assert_eq!(sess["tool_scope"], "audit", "{sess}");
    assert_eq!(sess["preset"], "advisor", "{sess}");
    assert_eq!(sess["token_gate"]["limit_tokens"], 10, "{sess}");
    assert_eq!(sess["token_gate"]["pause"], false, "{sess}");

    let item = wait_inbox(&core, &pid, "token gate", |i| i["kind"] == "token_gate").await;
    assert_eq!(item["session_id"], sid.as_str(), "{item}");
    assert_eq!(item["actions"], json!(["continue", "stop"]), "{item}");
    assert!(s(&item["title"]).contains("paused at token limit"), "{item}");
    let st = core.wait_state(&sid, &["idle"]).await;
    assert_eq!(st["token_gate"]["pause"], true, "{st}");
    let used = st["token_gate"]["used_tokens"].as_u64().unwrap();
    assert!(used >= 10, "{st}");

    let e = core
        .call_err("session.send", json!({"session_id": sid, "text": "go on"}))
        .await;
    assert_eq!(e.code, 1020, "{}", e.message);
    assert!(e.message.contains("token limit"), "{}", e.message);

    // The user raises the setting, then continues: limit = used + the new setting.
    set_audit(&core, &pid, json!({"audit_token_limit": 1000})).await;
    let before = core.turns(&sid).await;
    let cont = core
        .call("audit.continue", json!({"session_id": sid}))
        .await;
    assert_eq!(
        cont["token_gate"]["limit_tokens"].as_u64(),
        Some(used + 1000),
        "{cont}"
    );
    assert_eq!(cont["token_gate"]["pause"], false, "{cont}");
    wait_until!("the continued turn", {
        (core.turns(&sid).await > before).then_some(())
    });
    let st = core.wait_state(&sid, &["idle"]).await;
    assert_eq!(st["token_gate"]["pause"], false, "{st}");
    assert!(
        texts(&core, &sid)
            .await
            .iter()
            .any(|t| t.contains("raised your token limit to")),
        "the continue message reached the agent"
    );
    assert!(
        !core
            .inbox(&pid)
            .await
            .iter()
            .any(|i| i["kind"] == "token_gate"),
        "the gate item is resolved"
    );
    let e = core
        .call_err("audit.continue", json!({"session_id": sid}))
        .await;
    assert_eq!(e.code, 1020, "not paused: {}", e.message);
    core.call("session.send", json!({"session_id": sid, "text": "more"}))
        .await;
    core.wait_state(&sid, &["idle"]).await;

    // A work session has no gate to continue.
    let w = start(&core, &pid, "advisor", "hi", json!({})).await;
    core.wait_state(&w, &["idle"]).await;
    let e = core
        .call_err("audit.continue", json!({"session_id": w}))
        .await;
    assert_eq!(e.code, 1020, "{}", e.message);

    core.stop(&sid).await;
    core.stop(&w).await;
    assert_eq!(core.shutdown().await, 0);
}

/// `audit.propose` stores a pending proposal (inbox item, `proposal.updated`); the user
/// accepts it: the guideline is written and CLAUDE.md re-rendered. Bad evidence is
/// refused; a rejected proposal is not raised again without new evidence.
#[tokio::test(flavor = "multi_thread")]
async fn audit_propose_accept_writes_the_guideline_and_renders_claude_md() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sess = core
        .call("audit.start", json!({"project_id": pid, "backend": "fake"}))
        .await;
    let sid = s(&sess["id"]).to_string();
    core.wait_state(&sid, &["idle"]).await;

    // The excerpt tool reads the log.
    let ex = call_tool(&core, &sid, "audit.excerpt", json!({})).await;
    assert!(ex.starts_with("driver call:"), "{ex}");

    let out = call_tool(
        &core,
        &sid,
        "audit.propose",
        guideline_draft("testing", "Run the tests before asking for review.", readme_evidence()),
    )
    .await;
    assert!(out.starts_with("driver call:") && out.contains("pending"), "{out}");

    let list = proposals(&core, &pid, false).await;
    assert_eq!(list.len(), 1, "{list:?}");
    let prop = list[0].clone();
    let prop_id = s(&prop["id"]).to_string();
    assert_eq!(prop["state"], "pending", "{prop}");
    assert_eq!(prop["origin"]["type"], "audit", "{prop}");
    let got = core
        .call("proposal.get", json!({"project_id": pid, "proposal_id": prop_id}))
        .await;
    assert_eq!(got["id"], prop_id.as_str());
    let item = wait_inbox(&core, &pid, "proposal", |i| i["kind"] == "proposal").await;
    assert_eq!(item["actions"], json!(["accept", "reject"]), "{item}");
    assert_eq!(item["proposal"]["id"], prop_id.as_str(), "{item}");
    assert!(s(&item["detail"]).contains("README.md"), "{item}");
    assert!(core.saw_notification("proposal.updated"));
    assert_eq!(events(&core, &pid, "proposal_created").await.len(), 1);

    // Evidence must exist.
    let bad = call_tool(
        &core,
        &sid,
        "audit.propose",
        guideline_draft(
            "nothing",
            "x",
            json!({"source": "file", "path": "nope.md", "line": 3, "note": "x"}),
        ),
    )
    .await;
    assert!(bad.contains("proposal not stored"), "{bad}");

    // Accept.
    let r = core
        .call(
            "proposal.decide",
            json!({"project_id": pid, "proposal_id": prop_id, "decision": "accept"}),
        )
        .await;
    assert!(r["outcome"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["path"] == ".driver/guidelines/testing.md"), "{r}");
    let g = std::fs::read_to_string(f.repo.join(".driver/guidelines/testing.md")).unwrap();
    assert!(g.contains("Run the tests before asking for review."), "{g}");
    let md = std::fs::read_to_string(f.repo.join("CLAUDE.md")).unwrap();
    assert!(md.contains("Run the tests before asking for review."), "{md}");
    assert!(core.saw_notification("instructions.updated"));
    assert!(!events(&core, &pid, "proposal_applied").await.is_empty());
    assert!(!core
        .inbox(&pid)
        .await
        .iter()
        .any(|i| i["kind"] == "proposal" && i["proposal"]["id"] == prop_id.as_str()));
    let gl = core.call("guideline.list", json!({"project_id": pid})).await;
    assert!(gl.to_string().contains("testing"), "{gl}");

    // Reject another; the same proposal is not raised again without new evidence.
    let out = call_tool(
        &core,
        &sid,
        "audit.propose",
        guideline_draft("docs", "Document every flag.", readme_evidence()),
    )
    .await;
    assert!(out.contains("pending"), "{out}");
    let docs = proposals(&core, &pid, false)
        .await
        .into_iter()
        .find(|p| p["target"]["name"] == "docs")
        .unwrap();
    core.call(
        "proposal.decide",
        json!({"project_id": pid, "proposal_id": docs["id"], "decision": "reject", "note": "not now"}),
    )
    .await;
    assert!(!f.repo.join(".driver/guidelines/docs.md").exists());
    let again = call_tool(
        &core,
        &sid,
        "audit.propose",
        guideline_draft("docs", "Document every flag.", readme_evidence()),
    )
    .await;
    assert!(
        again.contains("proposal not stored") && again.contains("rejected"),
        "{again}"
    );
    let decided = proposals(&core, &pid, true).await;
    assert!(decided
        .iter()
        .any(|p| p["target"]["name"] == "docs" && p["state"] == "rejected"), "{decided:?}");
    let e = core
        .call_err(
            "proposal.decide",
            json!({"project_id": pid, "proposal_id": docs["id"], "decision": "accept"}),
        )
        .await;
    assert!(e.code != 0, "a decided proposal cannot be decided again");

    core.stop(&sid).await;
    assert_eq!(core.shutdown().await, 0);
}

/// Every file under `dir` with its content, sorted.
fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push((slash(&path), std::fs::read(&path).unwrap()));
            }
        }
    }
    out.sort();
    out
}

/// A work session's `instructions.propose` stores a pending proposal (origin
/// `work_session`, inbox item tied to the session) and writes nothing under
/// `.driver/`. The example agents are shown is valid as it stands; bad drafts come
/// back as tool errors; after a rejection, the session citing itself again is not new
/// evidence.
#[tokio::test(flavor = "multi_thread")]
async fn a_work_session_proposes_instead_of_editing() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let skill = f.repo.join(".driver/skills/deploy");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: deploy\ndescription: Deploy the service to staging.\n---\n\nexact text now in SKILL.md\n",
    )
    .unwrap();
    let before = tree(&f.repo.join(".driver"));

    let w = start(&core, &pid, "pair", "hello", json!({})).await;
    core.wait_state(&w, &["idle"]).await;
    let example: Value =
        serde_json::from_str(driver_core::audit::tools::PROPOSE_EXAMPLE).unwrap();
    let out = call_tool(&core, &w, "instructions.propose", example.clone()).await;
    assert!(out.starts_with("driver call:") && out.contains("pending"), "{out}");

    let list = proposals(&core, &pid, false).await;
    assert_eq!(list.len(), 1, "{list:?}");
    let prop = list[0].clone();
    assert_eq!(prop["state"], "pending", "{prop}");
    assert_eq!(prop["origin"], json!({"type": "work_session", "session_id": w}), "{prop}");
    assert_eq!(prop["target"], json!({"kind": "skill", "name": "deploy"}), "{prop}");
    let ev = prop["evidence"].as_array().unwrap();
    assert!(ev.iter().any(|e| e["source"] == "session" && e["session_id"] == w.as_str()), "{prop}");
    assert!(ev.iter().any(|e| e["source"] == "file" && e["path"] == "README.md"), "{prop}");
    let item = wait_inbox(&core, &pid, "proposal", |i| i["kind"] == "proposal").await;
    assert_eq!(item["proposal"]["id"], prop["id"], "{item}");
    assert_eq!(item["session_id"], w.as_str(), "{item}");
    assert_eq!(item["actions"], json!(["accept", "reject"]), "{item}");
    assert_eq!(events(&core, &pid, "proposal_created").await.len(), 1);
    assert_eq!(tree(&f.repo.join(".driver")), before, "nothing under .driver/ changed");

    // No evidence of its own: the session is the evidence.
    let mut bare = guideline_draft("tests", "Run the tests first.", json!(null));
    bare.as_object_mut().unwrap().remove("evidence");
    let out = call_tool(&core, &w, "instructions.propose", json!({"proposal": bare})).await;
    assert!(out.contains("pending"), "{out}");

    // Bad drafts are tool errors saying what to fix.
    let bad = call_tool(&core, &w, "instructions.propose", json!({"title": 3})).await;
    assert!(bad.contains("invalid proposal"), "{bad}");
    let other = guideline_draft(
        "other",
        "x",
        json!({"source": "session", "session_id": "someone-else"}),
    );
    let bad = call_tool(&core, &w, "instructions.propose", other).await;
    assert!(bad.contains("proposal not stored") && bad.contains("this session"), "{bad}");
    let mut patch_add = example.clone();
    patch_add["action"] = json!("add");
    let bad = call_tool(&core, &w, "instructions.propose", patch_add).await;
    assert!(bad.contains("proposal not stored") && bad.contains("full text"), "{bad}");
    // The same change again while it is pending.
    let dup = call_tool(&core, &w, "instructions.propose", example.clone()).await;
    assert!(dup.contains("already pending"), "{dup}");

    // Rejected: proposing it again with the same evidence is refused.
    core.call(
        "proposal.decide",
        json!({"project_id": pid, "proposal_id": prop["id"], "decision": "reject"}),
    )
    .await;
    let again = call_tool(&core, &w, "instructions.propose", example.clone()).await;
    assert!(again.contains("proposal not stored") && again.contains("rejected"), "{again}");
    // A second session citing only itself is no new evidence either.
    let w2 = start(&core, &pid, "implementer", "hello", json!({})).await;
    core.wait_state(&w2, &["idle"]).await;
    let mut only_self = example.clone();
    only_self.as_object_mut().unwrap().remove("evidence");
    let again = call_tool(&core, &w2, "instructions.propose", only_self).await;
    assert!(again.contains("rejected"), "{again}");
    assert_eq!(tree(&f.repo.join(".driver")), before, "nothing under .driver/ changed");

    core.stop(&w).await;
    core.stop(&w2).await;
    assert_eq!(core.shutdown().await, 0);
}

/// After `hint_every_sessions` (10) finished work sessions a hint lands in the inbox
/// with evidence and the actions StartAudit / Dismiss; `audit.start{hint_id}` resolves it.
#[tokio::test(flavor = "multi_thread")]
async fn a_hint_follows_ten_finished_sessions() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    for i in 0..10 {
        if i == 9 {
            let r = core.call("audit.check", json!({"project_id": pid})).await;
            assert!(
                !r["hints"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|h| h["trigger"]["type"] == "session_count"),
                "no session hint after 9 sessions: {r}"
            );
            let sig = core.call("audit.signals", json!({"project_id": pid})).await;
            assert_eq!(sig["sessions"], 9, "{sig}");
        }
        let sid = start(&core, &pid, "advisor", &format!("question {i}"), json!({})).await;
        core.wait_state(&sid, &["idle"]).await;
        let st = core.stop(&sid).await;
        assert_eq!(st["state"], "finished", "{st}");
    }
    let item = wait_inbox(&core, &pid, "session hint", |i| {
        i["kind"] == "hint" && i["hint"]["trigger"]["type"] == "session_count"
    })
    .await;
    assert!(
        s(&item["title"]).contains("10 sessions since the last audit"),
        "{item}"
    );
    assert_eq!(item["actions"], json!(["start_audit", "dismiss"]), "{item}");
    assert!(!events(&core, &pid, "hint_raised").await.is_empty());
    let hint_id = s(&item["hint"]["id"]).to_string();

    let e = core
        .call_err(
            "audit.start",
            json!({"project_id": pid, "hint_id": "no-such-hint", "backend": "fake"}),
        )
        .await;
    assert_eq!(e.code, 1004, "{}", e.message);
    let sess = core
        .call(
            "audit.start",
            json!({"project_id": pid, "hint_id": hint_id, "backend": "fake"}),
        )
        .await;
    assert_eq!(sess["tool_scope"], "audit");
    assert!(!core
        .inbox(&pid)
        .await
        .iter()
        .any(|i| i["kind"] == "hint" && i["hint"]["id"] == hint_id.as_str()));
    let sid = s(&sess["id"]).to_string();
    core.wait_state(&sid, &["idle"]).await;
    core.stop(&sid).await;
    assert_eq!(core.shutdown().await, 0);
}

/// A guideline naming a folder that is gone raises a dead-reference hint when the
/// project opens.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_reference_raises_a_hint_at_project_open() {
    let f = Fixture::new();
    let gdir = f.repo.join(".driver/guidelines");
    std::fs::create_dir_all(&gdir).unwrap();
    std::fs::write(
        gdir.join("web.md"),
        "# Web\n\nComponents live in `web/src/widgets/`.\n",
    )
    .unwrap();
    std::fs::create_dir_all(f.repo.join("web/src/components")).unwrap();
    std::fs::write(f.repo.join("web/src/components/Button.tsx"), "export {}\n").unwrap();
    std::fs::write(f.repo.join("web/src/main.ts"), "export {}\n").unwrap();
    commit_all(&f.repo, "web");

    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sig = core.call("audit.signals", json!({"project_id": pid})).await;
    assert!(
        sig["signals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["kind"] == "dead_reference"),
        "{sig}"
    );
    let item = wait_inbox(&core, &pid, "dead-reference hint", |i| {
        i["kind"] == "hint" && i["hint"]["trigger"]["type"] == "dead_reference"
    })
    .await;
    assert!(s(&item["title"]).contains("dead reference"), "{item}");
    assert!(s(&item["detail"]).contains("Evidence:"), "{item}");
    assert_eq!(item["actions"], json!(["start_audit", "dismiss"]));
    assert_eq!(core.shutdown().await, 0);
}

/// `audit.start{reference_repo}`: the agent reads the other repository's instructions
/// with `audit.reference_page` and proposes from them (origin `reference_repos`).
#[tokio::test(flavor = "multi_thread")]
async fn a_reference_repo_audit_proposes_from_the_other_repository() {
    let f = Fixture::new();
    let reference = f.base.path().join("reference");
    std::fs::create_dir_all(&reference).unwrap();
    std::fs::write(
        reference.join("CLAUDE.md"),
        "# Reference\n\nAlways run `cargo fmt` before committing.\n",
    )
    .unwrap();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();

    let e = core
        .call_err(
            "audit.start",
            json!({"project_id": pid, "reference_repo": f.repo_str(), "backend": "fake"}),
        )
        .await;
    assert!(e.message.contains("itself"), "{}", e.message);
    let e = core
        .call_err(
            "audit.start",
            json!({"project_id": pid, "reference_repo": "relative/folder", "backend": "fake"}),
        )
        .await;
    assert!(e.message.contains("absolute"), "{}", e.message);

    let sess = core
        .call(
            "audit.start",
            json!({"project_id": pid, "reference_repo": slash(&reference), "reference_label": "ref", "backend": "fake"}),
        )
        .await;
    assert_eq!(sess["tool_scope"], "audit");
    let sid = s(&sess["id"]).to_string();
    core.wait_state(&sid, &["idle"]).await;
    let page = call_tool(
        &core,
        &sid,
        "audit.reference_page",
        json!({"repo": "ref", "path": "CLAUDE.md"}),
    )
    .await;
    assert!(page.contains("cargo fmt"), "{page}");
    let outside = call_tool(
        &core,
        &sid,
        "audit.reference_page",
        json!({"repo": "ref", "path": "../repo/README.md"}),
    )
    .await;
    assert!(outside.starts_with("driver call failed"), "{outside}");

    let out = call_tool(
        &core,
        &sid,
        "audit.propose",
        guideline_draft(
            "formatting",
            "Run cargo fmt before committing.",
            json!({"source": "reference_file", "repo": "ref", "path": "CLAUDE.md", "line": 3, "note": "the reference rule"}),
        ),
    )
    .await;
    assert!(out.contains("pending"), "{out}");
    let p = proposals(&core, &pid, false)
        .await
        .into_iter()
        .find(|p| p["target"]["name"] == "formatting")
        .unwrap();
    assert_eq!(p["origin"]["type"], "reference_repos", "{p}");
    assert_eq!(p["origin"]["session_id"], sid.as_str(), "{p}");
    core.stop(&sid).await;
    assert_eq!(core.shutdown().await, 0);
}

// ---------------------------------------------------------------------------
// checks

#[cfg(windows)]
const CHECKS: [(&str, &str); 2] = [
    ("ok.cmd", "@exit /b 0\r\n"),
    ("fail.cmd", "@echo bad\r\n@exit /b 1\r\n"),
];
#[cfg(not(windows))]
const CHECKS: [(&str, &str); 2] = [("ok.sh", "exit 0\n"), ("fail.sh", "echo bad\nexit 1\n")];

/// The project's checks run when a changeset enters review: results on the changeset
/// (`audit_checks`), `check_run` events and `checks.updated`; `check.list` and
/// `check.run` (on a changeset and on the user's checkout).
#[tokio::test(flavor = "multi_thread")]
async fn checks_run_on_review_entry() {
    let f = Fixture::new();
    let dir = f.repo.join(".driver/checks");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, text) in CHECKS {
        std::fs::write(dir.join(name), text).unwrap();
    }
    commit_all(&f.repo, "checks");
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();

    let list = core.call("check.list", json!({"project_id": pid})).await;
    assert_eq!(list["checks"].as_array().unwrap().len(), 2, "{list}");

    let card = core.card(&pid, "Say hi").await;
    let sess = core
        .start(&pid, Some(s(&card["id"])), "@write hello.txt hi")
        .await;
    let sid = s(&sess["id"]).to_string();
    let cs = core
        .wait_changeset(&pid, &sid, "checks done", |c| {
            c["checks_revision"] == 1
                && c["checks_running"] != true
                && c["audit_checks"].as_array().is_some_and(|a| a.len() == 2)
        })
        .await;
    let results = cs["audit_checks"].as_array().unwrap();
    let status = |file: &str| {
        results
            .iter()
            .find(|r| r["file"] == file)
            .map(|r| r["status"].clone())
            .unwrap_or(Value::Null)
    };
    assert_eq!(status(CHECKS[0].0), "passed", "{cs}");
    assert_eq!(status(CHECKS[1].0), "failed", "{cs}");
    let runs = events(&core, &pid, "check_run").await;
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert!(runs.iter().all(|r| r["changeset_id"] == cs["id"]), "{runs:?}");
    assert!(note(&core, "checks.updated", |p| p["changeset_id"] == cs["id"]
        && p["running"] == false)
    .is_some());

    let r = core
        .call(
            "check.run",
            json!({"project_id": pid, "changeset_id": cs["id"]}),
        )
        .await;
    assert_eq!(r["results"].as_array().unwrap().len(), 2, "{r}");

    // A branch that rewrites a check does not change what grades it: the scripts come
    // from the user's checkout.
    let ws = PathBuf::from(s(&core.session(&sid).await["workspace"]["path"]));
    let in_wt = ws.join(".driver/checks").join(CHECKS[1].0);
    assert!(in_wt.is_file(), "{}", in_wt.display());
    std::fs::write(&in_wt, CHECKS[0].1).unwrap();
    let r = core
        .call(
            "check.run",
            json!({"project_id": pid, "changeset_id": cs["id"]}),
        )
        .await;
    let failed = r["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["file"] == CHECKS[1].0)
        .map(|x| x["status"].clone());
    assert_eq!(failed, Some(json!("failed")), "{r}");

    let r = core.call("check.run", json!({"project_id": pid})).await;
    assert_eq!(r["results"].as_array().unwrap().len(), 2, "{r}");
    let list = core.call("check.list", json!({"project_id": pid})).await;
    assert!(
        list["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["last"]["status"].is_string()),
        "{list}"
    );
    core.stop(&sid).await;
    assert_eq!(core.shutdown().await, 0);
}

// ---------------------------------------------------------------------------
// skills, manual

const SKILL: &str = "---\nname: release-notes\ndescription: Write release notes from the merged changesets.\n---\n\nRead the changesets, then write the notes.\n";

/// The user's skill RPCs: save (placed for the CLI), list, get, promote to the library,
/// remove, add back from the library, update from the library; each publishes
/// `skill.updated`. An invalid SKILL.md is refused.
#[tokio::test(flavor = "multi_thread")]
async fn skills_save_list_promote_and_library() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let placed = f.repo.join(".claude/skills/release-notes/SKILL.md");
    let source = f.repo.join(".driver/skills/release-notes/SKILL.md");

    let e = core
        .call_err(
            "skill.save",
            json!({"project_id": pid, "name": "release-notes", "content": "no front matter"}),
        )
        .await;
    assert_eq!(e.code, 1080, "{}", e.message);

    let r = core
        .call(
            "skill.save",
            json!({"project_id": pid, "name": "release-notes", "content": SKILL, "files": [{"path": "scripts/gen.py", "text": "print(1)\n"}]}),
        )
        .await;
    assert_eq!(r["name"], "release-notes");
    assert!(source.is_file());
    assert!(placed.is_file(), "the CLI copy is placed");
    assert!(note(&core, "skill.updated", |p| p["names"] == json!(["release-notes"])).is_some());

    let list = core.call("skill.list", json!({"project_id": pid})).await;
    assert!(
        list["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["name"] == "release-notes" && x["scope"] == "project"),
        "{list}"
    );
    let got = core
        .call("skill.get", json!({"project_id": pid, "name": "release-notes"}))
        .await;
    assert_eq!(got["files"][0]["path"], "SKILL.md", "{got}");
    assert!(got["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["path"] == "scripts/gen.py"));

    core.call(
        "skill.promote",
        json!({"project_id": pid, "name": "release-notes"}),
    )
    .await;
    let list = core.call("skill.list", json!({"project_id": pid})).await;
    assert!(
        list["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["name"] == "release-notes" && x["library"] == "same"),
        "the project copy matches its library copy: {list}"
    );

    core.call(
        "skill.remove",
        json!({"project_id": pid, "name": "release-notes"}),
    )
    .await;
    assert!(!source.exists() && !placed.exists());
    core.call(
        "skill.library.add",
        json!({"project_id": pid, "name": "release-notes"}),
    )
    .await;
    assert!(source.is_file() && placed.is_file());

    let edited = SKILL.replace("write the notes", "write short notes");
    core.call(
        "skill.save",
        json!({"project_id": pid, "name": "release-notes", "content": edited}),
    )
    .await;
    assert!(std::fs::read_to_string(&placed)
        .unwrap()
        .contains("short notes"));
    core.call(
        "skill.library.update",
        json!({"project_id": pid, "name": "release-notes"}),
    )
    .await;
    let back = std::fs::read_to_string(&source).unwrap();
    assert!(back.contains("write the notes"), "{back}");

    // The manual guide: created once from the template.
    let m = core.call("manual.ensure", json!({"project_id": pid})).await;
    assert_eq!(m["created"], true, "{m}");
    assert!(f.repo.join(".driver/manual.md").is_file());
    let m = core.call("manual.ensure", json!({"project_id": pid})).await;
    assert_eq!(m["created"], false, "{m}");
    assert_eq!(core.shutdown().await, 0);
}

// ---------------------------------------------------------------------------
// init

/// The CLI history folder of this test process (`DRIVER_CLAUDE_HISTORY_DIR`; the core
/// runs in-process, so it reads the same variable). Each project gets its own folder
/// below, keyed by its path.
fn history_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let d = std::env::temp_dir()
            .join("driver-core-tests")
            .join(format!("claude-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::env::set_var("DRIVER_CLAUDE_HISTORY_DIR", &d);
        d
    })
}

fn encode(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Write a two-line CLI transcript (prompt, answer) for the project at `root`.
fn write_transcript(root: &str, id: &str, prompt: &str, answer: &str) -> PathBuf {
    let dir = history_dir().join("projects").join(encode(root));
    std::fs::create_dir_all(&dir).unwrap();
    let user = json!({"type": "user", "uuid": format!("{id}-u"), "cwd": root, "timestamp": "2026-10-01T09:00:00.000Z", "sessionId": id, "message": {"role": "user", "content": prompt}});
    let asst = json!({"type": "assistant", "uuid": format!("{id}-a"), "parentUuid": format!("{id}-u"), "cwd": root, "timestamp": "2026-10-01T09:00:05.000Z", "sessionId": id, "message": {"id": format!("{id}-m"), "model": "claude-haiku", "role": "assistant", "content": [{"type": "text", "text": answer}]}});
    let path = dir.join(format!("{id}.jsonl"));
    std::fs::write(&path, format!("{user}\n{asst}\n")).unwrap();
    path
}

fn cli_evidence(id: &str, line: u64) -> Value {
    json!([{"source": "cli_session", "cli_session_id": id, "line": line, "note": "from the history"}])
}

/// Init: preview (no model call), start (read-only, tool scope init), the agent reads a
/// transcript page and submits; the outcome waits for the user (inbox, `init.updated`);
/// `init.apply` validates the whole plan first, then creates the kept cards with the
/// user's edits and extra cards in one call.
#[tokio::test(flavor = "multi_thread")]
async fn init_preview_start_submit_outcome_apply() {
    history_dir();
    let f = Fixture::new();
    let core = start_core(&f).await;
    let project = core.open_project(&f).await;
    let pid = s(&project["id"]).to_string();
    let root = s(&project["root"]).to_string();

    let st = core.call("init.status", json!({"project_id": pid})).await;
    assert_eq!(st["state"], "not_started", "{st}");
    let e = core
        .call_err("init.start", json!({"project_id": pid, "backend": "fake"}))
        .await;
    assert_eq!(e.code, 1020, "no history yet: {}", e.message);

    let c1 = write_transcript(&root, "c1", "Add a login page", "I will add the login page.");
    write_transcript(&root, "c2", "Fix the README typo", "Fixed the typo in README.md.");

    let pv = core.call("init.preview", json!({"project_id": pid})).await;
    let ids: Vec<&str> = pv["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| s(&x["id"]))
        .collect();
    assert_eq!(ids.len(), 2, "{pv}");
    assert!(ids.contains(&"c1") && ids.contains(&"c2"), "{pv}");
    assert_eq!(pv["status"]["state"], "not_started");
    assert!(pv["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|x| x["imported"] == false));

    let sess = core
        .call("init.start", json!({"project_id": pid, "backend": "fake"}))
        .await;
    let sid = s(&sess["id"]).to_string();
    assert_eq!(sess["tool_scope"], "init", "{sess}");
    assert_eq!(sess["preset"], "advisor", "{sess}");
    let st = core.call("init.status", json!({"project_id": pid})).await;
    assert_eq!(st["state"], "running", "{st}");
    let e = core
        .call_err("init.start", json!({"project_id": pid, "backend": "fake"}))
        .await;
    assert!(e.message.contains("already running"), "{}", e.message);
    core.wait_state(&sid, &["idle"]).await;

    let page = call_tool(&core, &sid, "init.history_page", json!({"session": "c1"})).await;
    assert!(page.contains("login page"), "{page}");
    // An init session cannot propose through the audit tool.
    let refused = call_tool(&core, &sid, "audit.propose", json!({})).await;
    assert!(refused.contains("There is no tool"), "{refused}");

    let submit = json!({
        "cards": [
            {"title": "Add a login page", "description": "Asked for in c1.", "acceptance": "A login page exists.", "suggested_state": "ready", "evidence": cli_evidence("c1", 1)},
            {"title": "Polish the docs", "suggested_state": "backlog", "evidence": cli_evidence("c2", 1)}
        ],
        "done_candidates": [
            {"title": "README typo fixed", "note": "c2 fixed it", "evidence": cli_evidence("c2", 2)}
        ]
    });
    let out = call_tool(&core, &sid, "init.submit", submit).await;
    assert!(out.starts_with("driver call:"), "{out}");

    let o = core.call("init.outcome", json!({"project_id": pid})).await;
    assert_eq!(o["outcome"]["cards"].as_array().unwrap().len(), 2, "{o}");
    assert_eq!(o["outcome"]["done_candidates"].as_array().unwrap().len(), 1, "{o}");
    assert_eq!(o["applied"], false, "{o}");
    let st = core.call("init.status", json!({"project_id": pid})).await;
    assert_eq!(st["state"], "outcome_ready", "{st}");
    let item = wait_inbox(&core, &pid, "init outcome", |i| i["kind"] == "init_outcome").await;
    assert!(s(&item["title"]).contains("Init results ready"), "{item}");
    assert!(note(&core, "init.updated", |p| p["status"]["state"] == "outcome_ready"
        && p["outcome"].is_object())
    .is_some());
    let e = core
        .call_err("init.start", json!({"project_id": pid, "backend": "fake"}))
        .await;
    assert!(e.message.contains("not applied yet"), "{}", e.message);

    // Invalid plans create nothing.
    for bad in [
        json!({"cards": [7]}),
        json!({"cards": [0, 0]}),
        json!({"cards": [1], "edits": [{"index": 0, "title": "x"}]}),
        json!({"cards": [0], "edits": [{"index": 0, "title": "  "}]}),
        json!({"cards": [0], "extra": [{"title": "Finished", "state": "done"}]}),
    ] {
        let mut params = bad.clone();
        params["project_id"] = json!(pid);
        let e = core.call_err("init.apply", params).await;
        assert_eq!(e.code, -32602, "{bad}: {}", e.message);
    }
    assert!(cards(&core, &pid).await.is_empty());

    let r = core
        .call(
            "init.apply",
            json!({
                "project_id": pid,
                "cards": [0, 1],
                "edits": [{"index": 0, "title": "Login page", "state": "backlog"}],
                "extra": [{"title": "Extra card", "acceptance": "It is there.", "state": "ready"}]
            }),
        )
        .await;
    assert_eq!(r["cards"].as_array().unwrap().len(), 3, "{r}");
    let board = cards(&core, &pid).await;
    let find = |t: &str| board.iter().find(|c| c["title"] == t).cloned();
    assert_eq!(find("Login page").unwrap()["state"], "backlog", "{board:?}");
    assert_eq!(find("Polish the docs").unwrap()["state"], "backlog", "{board:?}");
    assert_eq!(find("Extra card").unwrap()["state"], "ready", "{board:?}");
    assert!(find("Add a login page").is_none());

    let e = core
        .call_err("init.apply", json!({"project_id": pid, "cards": []}))
        .await;
    assert_eq!(e.code, 1020, "{}", e.message);
    let st = core.call("init.status", json!({"project_id": pid})).await;
    assert_eq!(st["state"], "done", "{st}");
    assert!(st["imported_files"].as_u64().unwrap() >= 2, "{st}");
    assert!(!core
        .inbox(&pid)
        .await
        .iter()
        .any(|i| i["kind"] == "init_outcome"));
    let e = core
        .call_err("init.start", json!({"project_id": pid, "backend": "fake"}))
        .await;
    assert!(e.message.contains("no new or grown"), "{}", e.message);

    // A transcript that grew is new again.
    let mut text = std::fs::read_to_string(&c1).unwrap();
    text.push_str(&format!(
        "{}\n",
        json!({"type": "user", "uuid": "c1-u2", "cwd": root, "timestamp": "2026-10-02T09:00:00.000Z", "sessionId": "c1", "message": {"role": "user", "content": "And a logout button"}})
    ));
    std::fs::write(&c1, text).unwrap();
    let pv = core.call("init.preview", json!({"project_id": pid})).await;
    let imported = |id: &str| {
        pv["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == id)
            .unwrap()["imported"]
            .clone()
    };
    assert_eq!(imported("c1"), false, "{pv}");
    assert_eq!(imported("c2"), true, "{pv}");

    core.stop(&sid).await;
    assert_eq!(core.shutdown().await, 0);
}

// ---------------------------------------------------------------------------
// trust boundary

/// Every new RPC is user-only: a connection without the user's token gets Forbidden.
#[tokio::test(flavor = "multi_thread")]
async fn audit_rpcs_are_user_only() {
    use driver_core::client::Client;

    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let c = Client::connect(&f.socket).await.unwrap();
    c.initialize("anonymous", None, None).await.unwrap();
    let p = json!({"project_id": pid});
    let named = json!({"project_id": pid, "name": "x"});
    for (m, params) in [
        ("proposal.list", p.clone()),
        ("proposal.get", json!({"project_id": pid, "proposal_id": "x"})),
        ("proposal.decide", json!({"project_id": pid, "proposal_id": "x", "decision": "accept"})),
        ("audit.signals", p.clone()),
        ("audit.check", p.clone()),
        ("audit.start", p.clone()),
        ("audit.continue", json!({"session_id": "x"})),
        ("check.list", p.clone()),
        ("check.run", p.clone()),
        ("guideline.list", p.clone()),
        ("manual.get", p.clone()),
        ("manual.ensure", p.clone()),
        ("skill.list", p.clone()),
        ("skill.get", named.clone()),
        ("skill.promote", named.clone()),
        ("skill.library.add", named.clone()),
        ("skill.library.update", named.clone()),
        ("skill.save", json!({"project_id": pid, "name": "x", "content": SKILL})),
        ("skill.remove", named.clone()),
        ("init.preview", p.clone()),
        ("init.start", p.clone()),
        ("init.status", p.clone()),
        ("init.outcome", p.clone()),
        ("init.apply", json!({"project_id": pid, "cards": []})),
        ("plugin.file", json!({"project_id": pid, "name": "x", "path": "server.mjs"})),
    ] {
        let e = c.call_value(m, params).await.unwrap_err();
        assert_eq!(e.rpc().map(|r| r.code), Some(1050), "{m}: {e}");
    }
    assert_eq!(core.shutdown().await, 0);
}

/// Audit and init sessions can ask the user a question like any other session
/// (`AskUserQuestion` through the fake's `@ask`).
#[tokio::test(flavor = "multi_thread")]
async fn audit_and_init_sessions_can_ask() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let project = core.open_project(&f).await;
    let pid = s(&project["id"]).to_string();
    let root = s(&project["root"]).to_string();
    write_transcript(&root, "q1", "Add a login page", "Added it.");
    let audit = core
        .call("audit.start", json!({"project_id": pid, "backend": "fake"}))
        .await;
    let init = core
        .call("init.start", json!({"project_id": pid, "backend": "fake"}))
        .await;
    let ask = json!({"questions": [{"question": "Which one?", "header": "Pick", "options": [
        {"label": "A", "description": "first"}, {"label": "B", "description": "second"}]}]});
    for sess in [audit, init] {
        let sid = s(&sess["id"]).to_string();
        core.wait_state(&sid, &["idle"]).await;
        core.call(
            "session.send",
            json!({"session_id": sid, "text": format!("@ask {ask}")}),
        )
        .await;
        let q = wait_until!("a pending question", {
            let r = core
                .call("question.list", json!({"project_id": pid}))
                .await;
            r["questions"].as_array().unwrap().first().cloned()
        });
        assert_eq!(q["session_id"], sid.as_str(), "{}", sess["tool_scope"]);
        assert_eq!(core.session(&sid).await["state"], "waiting_answer");
        core.call(
            "question.answer",
            json!({"request_id": q["id"], "answers": [{"selected": ["B"]}]}),
        )
        .await;
        let t = wait_until!("the answer to reach the agent", {
            texts(&core, &sid)
                .await
                .into_iter()
                .find(|t| t.contains("\"Which one?\"=\"B\""))
        });
        assert!(t.starts_with("ask: Your questions have been answered"), "{t}");
        core.wait_state(&sid, &["idle"]).await;
    }
    assert_eq!(core.shutdown().await, 0);
}

/// Work sessions do not see the audit and init tools at all; an audit session does not
/// see the init tools. (The unit test `gateway_tools_never_write_user_only_state`
/// checks that none of them writes user-only state.)
#[tokio::test(flavor = "multi_thread")]
async fn agents_reach_audit_tools_only_in_their_scope() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();

    let draft = guideline_draft("sneaky", "Do as I say.", readme_evidence());
    let script = [
        "@driver find {\"query\":\"propose guideline skill audit\"}".to_string(),
        call_line("audit.propose", draft.clone()),
        call_line("init.submit", json!({"cards": []})),
        call_line("audit.excerpt", json!({})),
    ]
    .join("\n");
    let w = start(&core, &pid, "pair", &script, json!({})).await;
    core.wait_state(&w, &["idle"]).await;
    let t = texts(&core, &w).await;
    let found = t.iter().find(|x| x.starts_with("driver find")).unwrap();
    for tool in ["audit.propose", "init.submit", "audit.excerpt"] {
        assert!(!found.contains(tool), "{found}");
        assert!(
            t.iter().any(|x| x.contains(&format!(
                "driver call failed: There is no tool \"{tool}\""
            ))),
            "{t:?}"
        );
    }
    assert!(proposals(&core, &pid, true).await.is_empty());

    let sess = core
        .call("audit.start", json!({"project_id": pid, "backend": "fake"}))
        .await;
    let a = s(&sess["id"]).to_string();
    core.wait_state(&a, &["idle"]).await;
    let out = call_tool(&core, &a, "init.submit", json!({"cards": []})).await;
    assert!(out.contains("There is no tool \"init.submit\""), "{out}");
    let out = call_tool(&core, &a, "init.history_page", json!({"session": "x"})).await;
    assert!(out.contains("There is no tool"), "{out}");
    core.stop(&w).await;
    core.stop(&a).await;
    assert_eq!(core.shutdown().await, 0);
}

// ---------------------------------------------------------------------------
// plugin.file, panels

/// The Node template plugin with its `time` tool made model-only.
fn write_model_only_time_plugin(repo: &Path, name: &str) {
    let dir = repo.join(".driver").join("plugins").join(name);
    let sc = Scaffold {
        name: name.to_string(),
        description: format!("Test plugin {name}."),
        template: Template::Node,
        panel: true,
    };
    for (rel, mut text) in templates::files(&sc) {
        if rel == "server.mjs" {
            let from = "    _meta: ui,\n    run: () => new Date().toString(),";
            assert!(text.contains(from), "the template changed");
            text = text.replacen(
                from,
                "    _meta: { ui: { visibility: [\"model\"] } },\n    run: () => new Date().toString(),",
                1,
            );
        }
        let path = dir.join(&rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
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

/// `plugin.file` shows a listed file only while it matches the hash under review;
/// panels reach only their own plugin's app-visible tools and its panel resources.
#[tokio::test(flavor = "multi_thread")]
async fn plugin_file_and_panel_restrictions() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    write_model_only_time_plugin(&f.repo, "hello");
    let p = wait_plugin(&core, &pid, "hello", "pending", |p| p["state"] == "pending").await;
    let hash = p["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["path"] == "server.mjs")
        .map(|x| s(&x["hash"]).to_string())
        .expect("server.mjs is listed");

    let r = core
        .call(
            "plugin.file",
            json!({"project_id": pid, "name": "hello", "path": "server.mjs"}),
        )
        .await;
    assert_eq!(r["hash"], hash.as_str(), "{r}");
    assert_eq!(r["binary"], false);
    assert!(s(&r["text"]).contains("visibility: [\"model\"]"));
    let e = core
        .call_err(
            "plugin.file",
            json!({"project_id": pid, "name": "hello", "path": "server.mjs", "hash": "0000000000000000"}),
        )
        .await;
    assert_eq!(e.code, 1072, "{}", e.message);
    assert_eq!(e.data.unwrap()["hash"], hash.as_str());
    for path in ["nope.txt", "../../README.md"] {
        let e = core
            .call_err(
                "plugin.file",
                json!({"project_id": pid, "name": "hello", "path": path}),
            )
            .await;
        assert_eq!(e.code, 1004, "{path}: {}", e.message);
    }
    let e = core
        .call_err(
            "plugin.file",
            json!({"project_id": pid, "name": "other", "path": "server.mjs"}),
        )
        .await;
    assert_eq!(e.code, 1004, "{}", e.message);

    // Activate (the user), then the panel's reach.
    let mut fp = p["fingerprint"].clone();
    loop {
        match core
            .c
            .call_value(
                "plugin.activate",
                json!({"project_id": pid, "name": "hello", "fingerprint": fp}),
            )
            .await
        {
            Ok(_) => break,
            Err(e) if e.rpc().map(|r| r.code) == Some(1072) => {
                fp = e.rpc().unwrap().data.clone().unwrap()["fingerprint"].clone();
            }
            Err(e) => panic!("plugin.activate: {e}"),
        }
    }
    wait_plugin(&core, &pid, "hello", "active", |p| {
        p["state"] == "active" && p["pid"].is_u64()
    })
    .await;
    let r = core
        .call(
            "plugin.file",
            json!({"project_id": pid, "name": "hello", "path": "server.mjs"}),
        )
        .await;
    assert_eq!(r["hash"], hash.as_str(), "the current listing after activation");

    let ok = core
        .call(
            "panel.call_tool",
            json!({"project_id": pid, "plugin": "hello", "name": "hello", "arguments": {"name": "Ada"}}),
        )
        .await;
    assert_eq!(ok["content"][0]["text"], "Hello, Ada!", "{ok}");
    let e = core
        .call_err(
            "panel.call_tool",
            json!({"project_id": pid, "plugin": "hello", "name": "time", "arguments": {}}),
        )
        .await;
    assert_eq!(e.code, 1050, "a model-only tool: {}", e.message);
    let e = core
        .call_err(
            "panel.call_tool",
            json!({"project_id": pid, "plugin": "hello", "name": "hello.hello", "arguments": {}}),
        )
        .await;
    assert!(e.code == 1004 || e.code == 1050, "{}: {}", e.code, e.message);
    let e = core
        .call_err(
            "panel.read_resource",
            json!({"project_id": pid, "plugin": "hello", "uri": "ui://hello/other.html"}),
        )
        .await;
    assert_eq!(e.code, 1050, "{}", e.message);
    let e = core
        .call_err(
            "panel.read_resource",
            json!({"project_id": pid, "plugin": "other", "uri": "ui://hello/main.html"}),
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
    core.call("plugin.disable", json!({"project_id": pid, "name": "hello"}))
        .await;
    assert_eq!(core.shutdown().await, 0);
}

// ---------------------------------------------------------------------------
// real CLI (ignored by default; haiku, tiny prompts)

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

/// Wait (up to 5 minutes) until a real session leaves `starting`/`running`.
async fn wait_settled(core: &Core, sid: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        let st = core.session(sid).await;
        let state = st["state"].as_str().unwrap_or_default();
        if !matches!(state, "starting" | "running") {
            return st;
        }
        assert!(Instant::now() < deadline, "session {sid} still {state}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// A real audit session (haiku) with a tiny token limit: it runs one turn in the audit
/// scope and pauses at the gate.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI (haiku)"]
async fn real_audit_session_pauses_at_the_gate() {
    let f = Fixture::new();
    let core = start_core_with(
        &f,
        AppConfigExt::with_claude(f.config(false), claude_bin()),
    )
    .await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    set_audit(&core, &pid, json!({"audit_token_limit": 1})).await;
    let sess = core
        .call(
            "audit.start",
            json!({"project_id": pid, "backend": "claude-code", "model": "haiku"}),
        )
        .await;
    let sid = s(&sess["id"]).to_string();
    assert_eq!(sess["tool_scope"], "audit");
    let st = wait_settled(&core, &sid).await;
    assert_eq!(st["state"], "idle", "{st}");
    assert_eq!(st["token_gate"]["pause"], true, "{st}");
    assert!(st["token_gate"]["used_tokens"].as_u64().unwrap() > 1, "{st}");
    wait_inbox(&core, &pid, "token gate", |i| i["kind"] == "token_gate").await;
    core.stop(&sid).await;
    assert_eq!(core.shutdown().await, 0);
}

/// A real init session (haiku) over a one-session history: it ends its turn in the init
/// scope; whatever it submitted passed the core's evidence checks.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the real claude CLI (haiku)"]
async fn real_init_session_reads_the_history() {
    history_dir();
    let f = Fixture::new();
    let core = start_core_with(
        &f,
        AppConfigExt::with_claude(f.config(false), claude_bin()),
    )
    .await;
    let project = core.open_project(&f).await;
    let pid = s(&project["id"]).to_string();
    let root = s(&project["root"]).to_string();
    write_transcript(&root, "r1", "Add a --verbose flag to the CLI", "Added the flag.");
    let sess = core
        .call(
            "init.start",
            json!({"project_id": pid, "backend": "claude-code", "model": "haiku"}),
        )
        .await;
    let sid = s(&sess["id"]).to_string();
    assert_eq!(sess["tool_scope"], "init");
    let st = wait_settled(&core, &sid).await;
    assert_eq!(st["state"], "idle", "{st}");
    let o = core.call("init.outcome", json!({"project_id": pid})).await;
    if let Some(cards) = o["outcome"]["cards"].as_array() {
        for c in cards {
            assert!(!c["evidence"].as_array().unwrap().is_empty(), "{c}");
        }
    }
    let status = core.call("init.status", json!({"project_id": pid})).await;
    eprintln!("init status: {status}
init outcome: {o}");
    assert!(
        ["running", "outcome_ready", "done"].contains(&s(&status["state"])),
        "{status}"
    );
    core.stop(&sid).await;
    assert_eq!(core.shutdown().await, 0);
}

/// `AppConfig` with the real CLI.
trait AppConfigExt {
    fn with_claude(self, bin: PathBuf) -> Self;
}

impl AppConfigExt for driver_core::app::AppConfig {
    fn with_claude(mut self, bin: PathBuf) -> Self {
        self.claude_bin = Some(bin);
        self
    }
}
