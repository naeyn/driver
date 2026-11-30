//! Integration tests of settle hooks (`settle_command`, `stop_on_settle`) with the fake
//! backend: the hook runs in the worktree when the changeset merges or the card goes to
//! done, before the worktree is removed, and is recorded as a task on the session.

#[macro_use]
mod common;

use std::path::{Path, PathBuf};

use common::*;
use serde_json::{json, Value};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

/// A command that writes its working directory to `out`.
fn write_cwd_to(out: &Path) -> String {
    if cfg!(windows) {
        format!("echo %CD%> \"{}\"", out.display())
    } else {
        format!("pwd > '{}'", out.display())
    }
}

async fn set_settle(core: &Core, project: &Value, command: Option<&str>, stop: bool) {
    let mut settings = project["settings"].clone();
    settings["settle_command"] = json!(command);
    settings["stop_on_settle"] = json!(stop);
    core.call(
        "project.update_settings",
        json!({"project_id": project["id"], "settings": settings}),
    )
    .await;
}

fn read_trimmed(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|t| t.trim().to_string())
}

fn same_dir(a: &str, b: &str) -> bool {
    let norm = |p: &str| p.replace('\\', "/").trim_end_matches('/').to_lowercase();
    norm(a) == norm(b)
}

#[tokio::test(flavor = "multi_thread")]
async fn settle_runs_in_the_worktree_on_merge_and_on_done() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let project = core.open_project(&f).await;
    let pid = s(&project["id"]).to_string();
    let out = f.base.path().join("out");
    std::fs::create_dir_all(&out).unwrap();

    // Merge: the hook runs in the worktree before it is removed.
    let merged = out.join("merged.txt");
    set_settle(&core, &project, Some(&write_cwd_to(&merged)), true).await;
    let cid = s(&core.card(&pid, "Merge me").await["id"]).to_string();
    let sid = s(&core.start(&pid, Some(&cid), "@write a.txt from agent").await["id"]).to_string();
    let cs = core
        .wait_changeset(&pid, &sid, "queued", |c| c["state"] == "queued")
        .await;
    core.wait_state(&sid, &["idle"]).await;
    let wt = s(&core.session(&sid).await["workspace"]["path"]).to_string();
    let r = core.call("review.approve", json!({"changeset_id": cs["id"]})).await;
    assert_eq!(r["state"], "merged");
    let ran_in = read_trimmed(&merged).expect("the hook ran");
    assert!(same_dir(&ran_in, &wt), "{ran_in} vs {wt}");
    assert!(!PathBuf::from(&wt).exists(), "the worktree is removed after");
    let started = core.events_of(&sid, "task_started").await;
    let settle = started.iter().find(|e| e["task_id"] == "worktree-settle").expect("recorded");
    assert_eq!(settle["kind"], "settle");
    let finished = core.events_of(&sid, "task_finished").await;
    let done = finished.iter().find(|e| e["task_id"] == "worktree-settle").unwrap();
    assert_eq!(done["status"], "completed", "{done}");
    assert!(s(&done["summary"]).contains("No processes were running"), "{done}");

    // Stop with the card to ready: not settled, nothing runs.
    let ready = out.join("ready.txt");
    set_settle(&core, &project, Some(&write_cwd_to(&ready)), false).await;
    let cid = s(&core.card(&pid, "Stop to ready").await["id"]).to_string();
    let sid = s(&core.start(&pid, Some(&cid), "hi").await["id"]).to_string();
    core.wait_state(&sid, &["idle"]).await;
    core.call("session.stop", json!({"session_id": sid, "card_to": "ready"})).await;
    core.wait_stopped(&sid).await;
    assert!(!ready.exists(), "no hook for a card back to ready");

    // Stop with the card to done (no changes): the hook runs before the removal.
    let cid = s(&core.card(&pid, "Stop to done").await["id"]).to_string();
    let sid = s(&core.start(&pid, Some(&cid), "hi").await["id"]).to_string();
    core.wait_state(&sid, &["idle"]).await;
    let wt = s(&core.session(&sid).await["workspace"]["path"]).to_string();
    core.call("session.stop", json!({"session_id": sid, "card_to": "done"})).await;
    core.wait_stopped(&sid).await;
    let ran_in = read_trimmed(&ready).expect("the hook ran on done");
    assert!(same_dir(&ran_in, &wt), "{ran_in} vs {wt}");

    // A failing hook is recorded and does not stop the discard.
    set_settle(&core, &project, Some("exit 3"), false).await;
    let cid = s(&core.card(&pid, "Discard to done").await["id"]).to_string();
    let sid = s(&core.start(&pid, Some(&cid), "@write b.txt nope").await["id"]).to_string();
    let cs = core
        .wait_changeset(&pid, &sid, "queued", |c| c["state"] == "queued")
        .await;
    core.wait_state(&sid, &["idle"]).await;
    let r = core
        .call("review.discard", json!({"changeset_id": cs["id"], "card_to": "done"}))
        .await;
    assert_eq!(r["state"], "discarded");
    let finished = core.events_of(&sid, "task_finished").await;
    let done = finished.iter().find(|e| e["task_id"] == "worktree-settle").unwrap();
    assert_eq!(done["status"], "failed", "{done}");
    core.wait_card(&pid, &cid, "done").await;
}
