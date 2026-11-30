//! Integration tests of usage-limit stops (`session.usage_limit`,
//! `session.limit_action`, `usage_limit_action`): the fake backend's `@limit <time>`
//! reports a `rejected` rate-limit status and fails the turn like Claude Code does.

#[macro_use]
mod common;

use chrono::{Duration, SecondsFormat, Utc};
use common::*;
use serde_json::{json, Value};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

/// A reset time `secs` from now (negative: in the past).
fn reset_in(secs: i64) -> String {
    (Utc::now() + Duration::seconds(secs)).to_rfc3339_opts(SecondsFormat::Secs, true)
}

async fn advisor(core: &Core, pid: &str) -> String {
    let sess = core
        .call(
            "session.start",
            json!({"project_id": pid, "backend": "fake", "preset": "advisor", "prompt": "hi"}),
        )
        .await;
    let sid = s(&sess["id"]).to_string();
    core.wait_state(&sid, &["idle"]).await;
    sid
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

async fn set_default(core: &Core, pid: &str, action: &str) {
    let p = core.call("project.get", json!({"project_id": pid})).await;
    let mut settings = p["settings"].clone();
    settings["usage_limit_action"] = json!(action);
    let upd = core
        .call(
            "project.update_settings",
            json!({"project_id": pid, "settings": settings}),
        )
        .await;
    assert_eq!(upd["settings"]["usage_limit_action"], action, "{upd}");
}

async fn wait_reset(core: &Core, sid: &str) -> Value {
    wait_until!("the usage-limit timer to fire", {
        core.events_of(sid, "limit_reset").await.into_iter().next()
    })
}

/// A limit stop is offered (`off`), can be armed and disarmed, and is cleared by the
/// next message; with the project default `resume` an overdue reset resumes the
/// session at once with the continue note.
#[tokio::test(flavor = "multi_thread")]
async fn limit_stop_offer_arm_and_resume() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = advisor(&core, &pid).await;

    let err = core
        .call_err("session.limit_action", json!({"session_id": sid, "action": "resume"}))
        .await;
    assert!(err.message.contains("no usage limit"), "{}", err.message);

    let at = reset_in(3600);
    let sess = send(&core, &sid, &format!("@limit {at}")).await;
    let stop = &sess["usage_limit"];
    assert_eq!(stop["resets_at"], at.as_str(), "{sess}");
    assert_eq!(stop["action"], "off");
    assert_eq!(stop["limit_type"], "five_hour");
    assert_eq!(stop["turn"], 2);
    assert!(s(&stop["fire_at"]) > at.as_str());

    let armed = core
        .call("session.limit_action", json!({"session_id": sid, "action": "snooze"}))
        .await;
    assert_eq!(armed["usage_limit"]["action"], "snooze");
    let off = core
        .call("session.limit_action", json!({"session_id": sid, "action": "off"}))
        .await;
    assert_eq!(off["usage_limit"]["action"], "off");

    let sess = send(&core, &sid, "carry on").await;
    assert!(sess.get("usage_limit").is_none(), "{sess}");

    // Project default `resume`, reset already past: resumed right away.
    set_default(&core, &pid, "resume").await;
    send(&core, &sid, &format!("@limit {}", reset_in(-600))).await;
    let ev = wait_reset(&core, &sid).await;
    assert_eq!(ev["outcome"], "resumed", "{ev}");
    assert_eq!(ev["action"], "resume");
    core.wait_text(&sid, "The usage limit has reset").await;
    let users = core.events_of(&sid, "user_message").await;
    assert_eq!(users.last().unwrap()["origin"], "core", "{users:?}");
    assert!(core.saw_notification("session.limit_reset"));
    let sess = core.wait_state(&sid, &["idle"]).await;
    assert!(sess.get("usage_limit").is_none(), "{sess}");
}

/// An armed timer is kept in the session record: after a core restart it is armed
/// again and fires (the session, interrupted by the restart, is resumed).
#[tokio::test(flavor = "multi_thread")]
async fn armed_limit_timer_survives_a_restart() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    set_default(&core, &pid, "resume").await;
    let sid = advisor(&core, &pid).await;
    // Fires 12 s from now (the margin is 90 s).
    let sess = send(&core, &sid, &format!("@limit {}", reset_in(12 - 90))).await;
    assert_eq!(sess["usage_limit"]["action"], "resume", "{sess}");
    assert_eq!(core.shutdown().await, 0);

    let core = start_core(&f).await;
    let sess = core.session(&sid).await;
    assert_eq!(sess["usage_limit"]["action"], "resume", "kept across the restart: {sess}");
    let ev = wait_reset(&core, &sid).await;
    assert_eq!(ev["outcome"], "resumed", "{ev}");
    core.wait_text(&sid, "The usage limit has reset").await;
}

/// `usage.limits`: the backend's plan limits, cached until `refresh`; an unknown backend
/// is an error. (The fake backend; Claude Code would start its CLI.)
#[tokio::test(flavor = "multi_thread")]
async fn plan_limits_are_reported_and_cached() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let a = core.call("usage.limits", json!({"backend": "fake"})).await;
    assert_eq!(a["backend"], "fake");
    assert_eq!(a["available"], true, "{a}");
    assert_eq!(a["limits"][0]["kind"], "session");
    assert_eq!(a["limits"][0]["percent"], 42.0);
    assert_eq!(a["limits"][1]["label"], "This week, all models");
    assert!(a["limits"][0]["resets_at"].is_string());
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let b = core.call("usage.limits", json!({"backend": "fake"})).await;
    assert_eq!(a["fetched_at"], b["fetched_at"], "served from the cache");
    let c = core
        .call("usage.limits", json!({"backend": "fake", "refresh": true}))
        .await;
    assert_ne!(a["fetched_at"], c["fetched_at"], "asked again");
    let e = core.call_err("usage.limits", json!({"backend": "nope"})).await;
    assert!(e.message.contains("unknown backend"), "{e:?}");
}
