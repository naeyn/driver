//! Integration tests of per-turn checkpoints and "Edit from here" (`session.edit_from`)
//! with the fake backend: every turn of an implementer worktree is kept under
//! `refs/driver/checkpoints/<session>/turn/<n>`, and editing a user message puts the
//! files back to the state before it and resumes the conversation there.

#[macro_use]
mod common;

use common::*;
use serde_json::{json, Value};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

/// Send and wait for the turn to end; returns the session.
async fn send(core: &Core, sid: &str, text: &str) -> Value {
    let before = core.turns(sid).await;
    core.call("session.send", json!({"session_id": sid, "text": text}))
        .await;
    wait_until!("the turn to end", {
        (core.turns(sid).await > before).then_some(())
    });
    core.wait_state(sid, &["idle"]).await
}

/// `seq` of the session's user messages, oldest first.
async fn user_messages(core: &Core, sid: &str) -> Vec<(i64, String)> {
    let page = core
        .call(
            "session.transcript",
            json!({"session_id": sid, "limit": 500}),
        )
        .await;
    page["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["data"]["type"] == "user_message")
        .map(|e| (e["seq"].as_i64().unwrap(), s(&e["data"]["text"]).to_string()))
        .collect()
}

fn has_ref(f: &Fixture, refname: &str) -> bool {
    git_raw(&f.repo, &["rev-parse", "-q", "--verify", refname])
        .status
        .success()
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_from_restores_files_and_resumes_the_conversation() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sess = core.start(&pid, None, "@write a.txt one").await;
    let sid = s(&sess["id"]).to_string();
    let wt = path_of(&sess["workspace"]["path"]);
    core.wait_state(&sid, &["idle"]).await;
    let turn1 = format!("refs/driver/checkpoints/{sid}/turn/1");
    wait_until!("checkpoint 1", has_ref(&f, &turn1).then_some(()));

    send(&core, &sid, "@write a.txt two\n@write b.txt bee").await;
    let turn2 = format!("refs/driver/checkpoints/{sid}/turn/2");
    wait_until!("checkpoint 2", has_ref(&f, &turn2).then_some(()));
    // The capture after each turn committed the work; checkpoints sit on top of it.
    assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "two");
    let msgs = user_messages(&core, &sid).await;
    assert_eq!(msgs.len(), 2, "{msgs:?}");

    // Edit the second message: back to the state after turn 1.
    let r = core
        .call("session.edit_from", json!({"session_id": sid, "seq": msgs[1].0}))
        .await;
    assert_eq!(r["draft"], msgs[1].1);
    assert_eq!(r["turn"], 1);
    assert_eq!(r["conversation_rewound"], true, "{r}");
    assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "one");
    assert!(!wt.join("b.txt").exists());
    let ev = core.events_of(&sid, "edit_from").await;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0]["files_removed"], 1);
    // The next message resumes the conversation at turn 1's last message.
    send(&core, &sid, "@write c.txt see").await;
    let started = core.events_of(&sid, "backend_started").await;
    let last = started.last().unwrap();
    assert_eq!(last["resumed"], true);
    let args = last["args"].to_string();
    assert!(args.contains("--resume-at fake-msg-"), "{args}");

    // Edit the message just sent: back to turn 1 again, not to the abandoned turn 2.
    let msgs = user_messages(&core, &sid).await;
    assert_eq!(msgs.len(), 3, "{msgs:?}");
    let r = core
        .call("session.edit_from", json!({"session_id": sid, "seq": msgs[2].0}))
        .await;
    assert_eq!(r["conversation_rewound"], true, "{r}");
    assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "one");
    assert!(!wt.join("b.txt").exists());
    assert!(!wt.join("c.txt").exists());
    send(&core, &sid, "@write d.txt dee").await;
    let started = core.events_of(&sid, "backend_started").await;
    let args = started.last().unwrap()["args"].to_string();
    assert!(args.contains("--resume-at fake-msg-"), "{args}");

    // The first message goes back to the base commit; the conversation stays.
    let r = core
        .call("session.edit_from", json!({"session_id": sid, "seq": msgs[0].0}))
        .await;
    assert!(r["turn"].is_null());
    assert_eq!(r["conversation_rewound"], false);
    assert!(s(&r["note"]).contains("first message"), "{r}");
    assert!(!wt.join("a.txt").exists());
    assert!(!wt.join("c.txt").exists());
    assert!(wt.join("README.md").exists());

    // Not a user message of this session.
    let err = core
        .call_err("session.edit_from", json!({"session_id": sid, "seq": 1}))
        .await;
    assert!(err.message.contains("no user message"), "{}", err.message);

    // Checkpoints go with the session.
    let stopped = core.stop(&sid).await;
    if let Some(cs) = stopped["changeset_id"].as_str() {
        let c = core.call("review.get", json!({"changeset_id": cs})).await;
        if c["state"] != "discarded" && c["state"] != "merged" {
            core.call("review.discard", json!({"changeset_id": cs})).await;
        }
    }
    wait_until!("checkpoints removed", (!has_ref(&f, &turn1)).then_some(()));
    assert!(!has_ref(&f, &turn2));
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_from_is_refused_in_a_shared_checkout() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sess = core
        .call(
            "session.start",
            json!({"project_id": pid, "backend": "fake", "preset": "advisor", "prompt": "hi"}),
        )
        .await;
    let sid = s(&sess["id"]).to_string();
    core.wait_state(&sid, &["idle"]).await;
    let msgs = user_messages(&core, &sid).await;
    let err = core
        .call_err("session.edit_from", json!({"session_id": sid, "seq": msgs[0].0}))
        .await;
    assert!(err.message.contains("own worktree"), "{}", err.message);
}
