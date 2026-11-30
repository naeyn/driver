//! Integration tests of session goals (`session.start` with `goal`, `Session.goal`) with
//! the fake backend, which answers `/goal` like Claude Code: the goal is sent after the
//! first turn, read back from the backend's goal messages, and sent again after a stop.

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

async fn goal_texts(core: &Core, sid: &str) -> Vec<String> {
    core.events_of(sid, "assistant_text")
        .await
        .into_iter()
        .filter_map(|d| d["text"].as_str().map(str::to_string))
        .filter(|t| t.starts_with("Goal "))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_goal_is_set_after_the_first_turn_read_back_and_kept_across_a_stop() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sess = core
        .call(
            "session.start",
            json!({"project_id": pid, "backend": "fake", "preset": "implementer",
                   "prompt": "@write a.txt one", "goal": "the tests pass\nand nothing else"}),
        )
        .await;
    let sid = s(&sess["id"]).to_string();
    assert_eq!(sess["goal"]["pending"], true, "{sess}");

    // The first turn runs the task; the goal follows as a core message.
    let set = wait_until!("the goal to be set", {
        let r = core.session(&sid).await;
        (r["goal"]["condition"].is_string() && r["goal"]["pending"].is_null() && r["state"] == "idle")
            .then_some(r)
    });
    assert_eq!(set["goal"]["condition"], "the tests pass and nothing else");
    let users: Vec<Value> = core.events_of(&sid, "user_message").await;
    assert_eq!(users[0]["text"], "@write a.txt one");
    assert_eq!(users[1]["text"], "/goal the tests pass and nothing else");
    assert_eq!(users[1]["origin"], "core");

    // Status reports update the row: condition, note and turns.
    send(&core, &sid, "some work").await;
    let r = send(&core, &sid, "/goal").await;
    assert_eq!(r["goal"]["status"], "1 turns", "{r}");
    assert_eq!(r["goal"]["turns"], 1);

    // Stop (work left for review, so the session stays) keeps the goal; the next process
    // gets it again after its first turn.
    let stopped = core.stop(&sid).await;
    assert_eq!(stopped["goal"]["condition"], "the tests pass and nothing else");
    assert_eq!(stopped["goal"]["pending"], true);
    core.call("session.send", json!({"session_id": sid, "text": "again"}))
        .await;
    wait_until!("the goal to be sent again", {
        let sets = goal_texts(&core, &sid)
            .await
            .into_iter()
            .filter(|t| t.starts_with("Goal set:"))
            .count();
        (sets == 2).then_some(())
    });
    let r = wait_until!("the goal back", {
        let r = core.session(&sid).await;
        (r["goal"]["pending"].is_null() && r["state"] == "idle").then_some(r)
    });
    assert_eq!(r["goal"]["condition"], "the tests pass and nothing else");

    // Clearing it removes the row.
    let r = send(&core, &sid, "/goal clear").await;
    assert!(r["goal"].is_null(), "{r}");
    assert_eq!(goal_texts(&core, &sid).await.last().unwrap(), "Goal cleared: the tests pass and nothing else");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_goal_means_no_goal_message() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = s(&core.start(&pid, None, "first").await["id"]).to_string();
    core.wait_state(&sid, &["idle"]).await;
    let r = send(&core, &sid, "second").await;
    assert!(r["goal"].is_null());
    assert_eq!(core.events_of(&sid, "user_message").await.len(), 2);
}
