//! Accepted proposals are committed on the checkout's branch and reach the worktree
//! sessions on it; `/btw` side questions (`session.btw` → `btw.done`). A core on a test
//! socket with the scripted `fake` backend.

#[macro_use]
mod common;

use common::*;
use serde_json::{json, Value};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

/// Send `text` to an idle fake session and wait for the turn to end.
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

/// Propose a guideline from an idle audit session; returns the proposal id.
async fn propose(core: &Core, pid: &str, audit: &str, name: &str, body: &str) -> String {
    let draft = json!({
        "title": format!("Guideline {name}"),
        "rationale": "The log shows it.",
        "target": {"kind": "guideline", "name": name},
        "action": "add",
        "content": {"type": "full", "text": format!("---\ntitle: {name}\n---\n\n{body}\n")},
        "evidence": [{"source": "file", "path": "README.md", "line": 1, "note": "the readme"}],
    });
    let line = format!(
        "@driver call {}",
        serde_json::to_string(&json!({"tool": "audit.propose", "arguments": draft})).unwrap()
    );
    send(core, audit, &line).await;
    let list = core
        .call("proposal.list", json!({"project_id": pid, "include_decided": false}))
        .await;
    list["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["target"]["name"] == name)
        .map(|p| s(&p["id"]).to_string())
        .unwrap_or_else(|| panic!("no proposal {name}: {list}"))
}

fn contains_main(f: &Fixture, sid: &str) -> bool {
    git_raw(
        &f.repo,
        &["merge-base", "--is-ancestor", "main", &format!("driver/{sid}")],
    )
    .status
    .success()
}

fn note(core: &Core, method: &str, pred: impl Fn(&Value) -> bool) -> Option<Value> {
    core.notes
        .lock()
        .unwrap()
        .iter()
        .find(|n| n.method == method && pred(&n.params))
        .map(|n| n.params.clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn accepted_proposal_is_committed_and_reaches_worktree_sessions() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();

    // An idle session without work, an idle session with a changeset.
    let a = s(&core.start(&pid, None, "hello").await["id"]).to_string();
    let b = s(&core.start(&pid, None, "@write work.txt hi").await["id"]).to_string();
    core.wait_changeset(&pid, &b, "queued", |c| c["state"] == "queued")
        .await;
    core.wait_state(&a, &["idle"]).await;
    core.wait_state(&b, &["idle"]).await;

    let audit = core
        .call("audit.start", json!({"project_id": pid, "backend": "fake"}))
        .await;
    let audit = s(&audit["id"]).to_string();
    let prop = propose(&core, &pid, &audit, "testing", "Run the tests first.").await;

    // A session mid-turn while the proposal is accepted.
    let c = s(&core.start(&pid, None, "@sleep 2500").await["id"]).to_string();
    core.wait_state(&c, &["running"]).await;

    let r = core
        .call(
            "proposal.decide",
            json!({"project_id": pid, "proposal_id": prop, "decision": "accept"}),
        )
        .await;
    assert_eq!(r["commit"]["branch"], "main", "{r}");
    assert_eq!(
        r["commit"]["files"],
        json!([".driver/guidelines/testing.md", "CLAUDE.md"]),
        "{r}"
    );
    let tip = git(&f.repo, &["rev-parse", "main"]);
    assert_eq!(s(&r["commit"]["commit"]), tip);
    assert_eq!(
        git(&f.repo, &["log", "-1", "--format=%s", "main"]),
        "Driver: apply proposal \"Guideline testing\""
    );
    assert!(f.show_main("CLAUDE.md").unwrap().contains("Run the tests first."));
    // The committed files are clean; project.toml (not part of the proposal) is not
    // committed.
    assert_eq!(
        git(&f.repo, &["status", "--porcelain"]),
        "?? .driver/project.toml"
    );

    // Idle sessions are updated right away (fast-forward / merge commit).
    wait_until!("session a updated", contains_main(&f, &a).then_some(()));
    wait_until!("session b updated", contains_main(&f, &b).then_some(()));
    let wa = path_of(&core.session(&a).await["workspace"]["path"]);
    assert!(std::fs::read_to_string(wa.join("CLAUDE.md")).unwrap().contains("Run the tests first."));
    let cs = core
        .wait_changeset(&pid, &b, "rebased on main", |c| c["base_commit"] == tip.as_str())
        .await;
    assert_eq!(cs["stats"]["files"], 1, "the review diff is still the session's own work: {cs}");
    assert_eq!(cs["revision"], 1, "{cs}");
    assert!(!core.events_of(&b, "branch_updated").await.is_empty());
    // The busy one at its turn end.
    wait_until!("session c updated after its turn", contains_main(&f, &c).then_some(()));
    // The event is recorded right after the merge lands.
    wait_until!(
        "branch_updated for c",
        (!core.events_of(&c, "branch_updated").await.is_empty()).then_some(())
    );

    // Uncommitted user edits in a file the next proposal writes: no commit, a notice.
    std::fs::write(
        f.repo.join("CLAUDE.md"),
        std::fs::read_to_string(f.repo.join("CLAUDE.md")).unwrap() + "\nmy note\n",
    )
    .unwrap();
    let prop2 = propose(&core, &pid, &audit, "docs", "Document every flag.").await;
    let r = core
        .call(
            "proposal.decide",
            json!({"project_id": pid, "proposal_id": prop2, "decision": "accept"}),
        )
        .await;
    assert!(r.get("commit").is_none() || r["commit"].is_null(), "{r}");
    assert!(s(&r["commit_skipped"]).contains("CLAUDE.md"), "{r}");
    assert_eq!(git(&f.repo, &["rev-parse", "main"]), tip);
    let inbox = core.inbox(&pid).await;
    assert!(
        inbox.iter().any(|i| i["title"] == "Accepted proposal not committed"),
        "{inbox:?}"
    );

    core.stop(&audit).await;
    for sid in [&a, &b, &c] {
        core.stop(sid).await;
    }
    assert_eq!(core.shutdown().await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn btw_answers_beside_the_session() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = s(&core.start(&pid, None, "hello").await["id"]).to_string();
    core.wait_state(&sid, &["idle"]).await;
    let turns = core.turns(&sid).await;

    let r = core
        .call("session.btw", json!({"session_id": sid, "question": " what now? "}))
        .await;
    let id = s(&r["btw_id"]).to_string();
    let done = wait_until!("btw.done", note(&core, "btw.done", |p| p["btw_id"] == id.as_str()));
    assert_eq!(done["session_id"], sid.as_str());
    assert_eq!(done["project_id"], pid.as_str());
    assert!(s(&done["text"]).starts_with("btw ("), "{done}");
    assert!(s(&done["text"]).ends_with(": what now?"), "{done}");
    assert!(done["usage"]["cost_usd"].as_f64().unwrap() > 0.0, "{done}");
    assert!(done.get("error").is_none(), "{done}");
    let ev = core.events_of(&sid, "side_question").await;
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0]["btw_id"], id.as_str());
    // Not a turn, nothing in the transcript.
    assert_eq!(core.turns(&sid).await, turns);
    assert!(core.events_of(&sid, "user_message").await.iter().all(|m| m["text"] != "what now?"));

    // A failing answer still arrives, with the error.
    let r = core
        .call("session.btw", json!({"session_id": sid, "question": "@fail no luck"}))
        .await;
    let id = s(&r["btw_id"]).to_string();
    let done = wait_until!("btw.done", note(&core, "btw.done", |p| p["btw_id"] == id.as_str()));
    assert_eq!(done["error"], "no luck", "{done}");
    assert_eq!(done["text"], "", "{done}");

    // Refusals.
    let e = core
        .call_err("session.btw", json!({"session_id": sid, "question": "  "}))
        .await;
    assert_eq!(e.code, -32602, "{e:?}");
    let e = core
        .call_err("session.btw", json!({"session_id": "nope", "question": "x"}))
        .await;
    assert_eq!(e.code, 1004, "{e:?}");

    core.stop(&sid).await;
    assert_eq!(core.shutdown().await, 0);
}

async fn set_commits(core: &Core, pid: &str, on: bool) {
    let project = core.call("project.get", json!({"project_id": pid})).await;
    let mut settings = project["settings"].clone();
    settings["commit_accepted_proposals"] = json!(on);
    core.call(
        "project.update_settings",
        json!({"project_id": pid, "settings": settings}),
    )
    .await;
}

async fn accept(core: &Core, pid: &str, prop: &str) -> Value {
    core.call(
        "proposal.decide",
        json!({"project_id": pid, "proposal_id": prop, "decision": "accept"}),
    )
    .await
}

/// Files an earlier accepted proposal left uncommitted are Driver's own while nobody
/// changed them: the next accepted proposal that writes them commits them too.
#[tokio::test(flavor = "multi_thread")]
async fn files_driver_left_uncommitted_are_committed_with_the_next_proposal() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let audit = core
        .call("audit.start", json!({"project_id": pid, "backend": "fake"}))
        .await;
    let audit = s(&audit["id"]).to_string();

    // Accepted while commits were off (or before Driver committed): untracked files.
    set_commits(&core, &pid, false).await;
    let prop = propose(&core, &pid, &audit, "alpha", "Alpha rule.").await;
    let r = accept(&core, &pid, &prop).await;
    assert!(r.get("commit").is_none() || r["commit"].is_null(), "{r}");
    let status = git(&f.repo, &["status", "--porcelain", "--untracked-files=all"]);
    assert!(status.contains("?? CLAUDE.md"), "{status}");

    // The untracked CLAUDE.md Driver wrote is not the user's: committed with the next.
    set_commits(&core, &pid, true).await;
    let prop = propose(&core, &pid, &audit, "beta", "Beta rule.").await;
    let r = accept(&core, &pid, &prop).await;
    assert_eq!(
        r["commit"]["files"],
        json!([".driver/guidelines/beta.md", "CLAUDE.md"]),
        "{r}"
    );
    assert!(f.show_main("CLAUDE.md").unwrap().contains("Beta rule."));

    // Not committed for another reason (detached HEAD): what it wrote is recorded as
    // Driver's and goes in with the next accept, here a changed tracked CLAUDE.md.
    git(&f.repo, &["checkout", "-q", "--detach"]);
    let prop = propose(&core, &pid, &audit, "gamma", "Gamma rule.").await;
    let r = accept(&core, &pid, &prop).await;
    assert!(s(&r["commit_skipped"]).contains("detached"), "{r}");
    git(&f.repo, &["checkout", "-q", "main"]);
    let prop = propose(&core, &pid, &audit, "delta", "Delta rule.").await;
    let r = accept(&core, &pid, &prop).await;
    assert_eq!(
        r["commit"]["files"],
        json!([".driver/guidelines/delta.md", "CLAUDE.md"]),
        "{r}"
    );
    assert!(f.show_main("CLAUDE.md").unwrap().contains("Gamma rule."));

    // The user's edit makes CLAUDE.md theirs, also after Driver wrote it again.
    let claude = f.repo.join("CLAUDE.md");
    std::fs::write(&claude, std::fs::read_to_string(&claude).unwrap() + "\nmy note\n").unwrap();
    for name in ["epsilon", "zeta"] {
        let prop = propose(&core, &pid, &audit, name, "Another rule.").await;
        let r = accept(&core, &pid, &prop).await;
        assert!(s(&r["commit_skipped"]).contains("CLAUDE.md"), "{name}: {r}");
    }

    core.stop(&audit).await;
    assert_eq!(core.shutdown().await, 0);
}
