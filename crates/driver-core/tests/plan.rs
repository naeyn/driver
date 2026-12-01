//! Integration tests for orchestrator sessions (`tool_scope: plan`): an advisor on a
//! card that starts sessions on the card's steps with `plan.start`, hears what they do
//! as core messages, and stops them when it stops. The scripted `fake` backend is the
//! project's default backend, so steps run fake scripts too: a step's script is its
//! card's description (the card text opens its first prompt), the orchestrator's is
//! its prompt (`@driver call {...}` calls a gateway tool).

#[macro_use]
mod common;

use common::*;
use serde_json::{json, Value};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

/// Open the project with the fake as the default backend.
async fn project(core: &Core, f: &Fixture, plan_parallel: Option<u32>) -> String {
    let project = core.open_project(f).await;
    let pid = s(&project["id"]).to_string();
    let mut settings = project["settings"].clone();
    settings["default_backend"] = json!("fake");
    if let Some(n) = plan_parallel {
        settings["plan_parallel"] = json!(n);
    }
    let updated = core
        .call(
            "project.update_settings",
            json!({"project_id": pid, "settings": settings}),
        )
        .await;
    assert_eq!(updated["settings"]["default_backend"], "fake");
    pid
}

/// A ready card; returns its id.
async fn card(
    core: &Core,
    pid: &str,
    title: &str,
    script: &str,
    parent: Option<&str>,
    depends_on: &[&str],
) -> String {
    let c = core
        .call(
            "card.create",
            json!({"project_id": pid, "title": title, "description": script, "state": "ready",
                   "parent": parent, "depends_on": depends_on}),
        )
        .await;
    s(&c["id"]).to_string()
}

fn call_line(tool: &str, args: Value) -> String {
    format!(
        "@driver call {}",
        serde_json::to_string(&json!({"tool": tool, "arguments": args})).unwrap()
    )
}

async fn orchestrator(core: &Core, pid: &str, card: &str, script: &str) -> String {
    let sess = core
        .call(
            "session.start",
            json!({"project_id": pid, "card_id": card, "backend": "fake", "tool_scope": "plan", "prompt": script}),
        )
        .await;
    s(&sess["id"]).to_string()
}

/// Everything the fake said in a session, one text.
async fn all_text(core: &Core, sid: &str) -> String {
    core.events_of(sid, "assistant_text")
        .await
        .iter()
        .filter_map(|d| d["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Wait for an assistant text with `needle`; returns all text.
async fn wait_said(core: &Core, sid: &str, needle: &str) -> String {
    core.wait_text(sid, needle).await;
    all_text(core, sid).await
}

/// User messages of a session as (origin, text), in order.
async fn messages(core: &Core, sid: &str) -> Vec<(String, String)> {
    core.events_of(sid, "user_message")
        .await
        .iter()
        .map(|d| {
            (
                d["origin"].as_str().unwrap_or_default().to_string(),
                d["text"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

/// The plan news the orchestrator got (core messages), in order.
async fn news(core: &Core, orch: &str) -> Vec<String> {
    messages(core, orch)
        .await
        .into_iter()
        .filter(|(o, t)| o == "core" && t.contains("news from your plan"))
        .map(|(_, t)| t)
        .collect()
}

/// Wait for a news message with `needle`.
async fn wait_news(core: &Core, orch: &str, needle: &str) -> String {
    wait_until!(format!("news {needle:?} for {orch}"), {
        news(core, orch).await.into_iter().find(|t| t.contains(needle))
    })
}

/// The newest session on a card, once there is one.
async fn session_on(core: &Core, pid: &str, card: &str) -> String {
    wait_until!(format!("a session on {card}"), {
        core.card_get(pid, card).await["sessions"]
            .as_array()
            .and_then(|v| v.last())
            .and_then(Value::as_str)
            .map(str::to_string)
    })
}

/// Send to a session (it may be busy: messages queue) and wait for its answer.
async fn send(core: &Core, sid: &str, text: &str, answer: &str) -> String {
    core.call("session.send", json!({"session_id": sid, "text": text}))
        .await;
    wait_said(core, sid, answer).await
}

/// Refusals of `plan.start`, a step's first prompt and record, permission requests
/// going to the user, news after a step's turn (a wait replaced by what came after it),
/// `plan.status`, the parallel limit, and a dependent step starting once its
/// dependency is merged.
#[tokio::test(flavor = "multi_thread")]
async fn orchestrator_starts_steps_and_hears_their_news() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = project(&core, &f, Some(1)).await;
    let plan = card(&core, &pid, "Ship the feature", "made by a test", None, &[]).await;
    let a = card(
        &core,
        &pid,
        "Step A",
        "@bash echo from-a\n@write a.txt from A",
        Some(&plan),
        &[],
    )
    .await;
    let b = card(&core, &pid, "Step B", "@write b.txt from B", Some(&plan), &[]).await;
    let c = card(&core, &pid, "Step C", "@write c.txt from C", Some(&plan), &[&a]).await;
    let x = card(&core, &pid, "Elsewhere", "made by a test", None, &[]).await;

    let script = [
        call_line("plan.start", json!({"card_id": x})),
        call_line("plan.start", json!({"card_id": c})),
        call_line("plan.start", json!({"card_id": a, "prompt": "Keep it small."})),
        call_line("plan.start", json!({"card_id": b})),
    ]
    .join("\n");
    let orch = orchestrator(&core, &pid, &plan, &script).await;
    let o = core.session(&orch).await;
    assert_eq!(o["tool_scope"], "plan", "{o}");
    assert_eq!(o["preset"], "advisor", "an orchestrator is an advisor: {o}");
    assert_eq!(o["workspace"]["kind"], "checkout", "{o}");

    // One orchestrator per card.
    let e = core
        .call_err(
            "session.start",
            json!({"project_id": pid, "card_id": plan, "backend": "fake", "tool_scope": "plan"}),
        )
        .await;
    assert!(e.message.contains("already runs the plan"), "{e:?}");

    let t = wait_said(&core, &orch, "plan_parallel 1").await;
    assert!(t.contains(&format!("card {x} is not a step of {plan}")), "{t}");
    assert!(t.contains(&format!("card {c} waits on {a} (ready)")), "{t}");
    assert!(t.contains(&format!("on {a} \"Step A\"")), "{t}");
    assert!(
        t.contains("1 steps already run (plan_parallel 1)"),
        "A runs, so B waits: {t}"
    );

    // The step: an implementer started by the orchestrator, with its instructions after
    // the card text.
    let sa = session_on(&core, &pid, &a).await;
    let rec = core.session(&sa).await;
    assert_eq!(rec["parent_session"], orch.as_str(), "{rec}");
    assert_eq!(rec["preset"], "implementer", "{rec}");
    assert_eq!(rec["workspace"]["kind"], "worktree", "{rec}");
    let started = core.events_of(&sa, "session_started").await;
    assert_eq!(started[0]["parent_session"], orch.as_str());
    let first = &messages(&core, &sa).await[0].1;
    assert!(first.starts_with("Task: Step A"), "{first}");
    assert!(first.contains(&format!("This card is a step of {plan}")), "{first}");
    assert!(first.contains("From the orchestrator:\nKeep it small."), "{first}");
    assert!(core.card_get(&pid, &b).await["sessions"]
        .as_array()
        .is_none_or(|v| v.is_empty()));

    // The step's permission request goes to the user; the orchestrator is not woken
    // for it, and the wait is replaced by the queued work in its news.
    let pending = core.wait_pending(&pid, 1).await;
    assert_eq!(pending[0]["session_id"], sa.as_str());
    core.call(
        "permission.answer",
        json!({"request_id": pending[0]["id"], "behavior": "allow"}),
    )
    .await;
    let n = wait_news(&core, &orch, &format!("{a} \"Step A\": its work is queued for review")).await;
    assert!(n.contains("revision 1"), "{n}");
    assert!(!n.contains("waits for the user"), "{n}");
    assert_eq!(news(&core, &orch).await.len(), 1, "one batch");
    let cs_a = core
        .wait_changeset(&pid, &sa, "queued", |c| c["state"] == "queued")
        .await;

    // Status: A in review with its changeset and last message; A in review does not
    // count against plan_parallel, so B starts; C still waits on A.
    let t = send(
        &core,
        &orch,
        &[
            call_line("plan.status", json!({})),
            call_line("plan.start", json!({"card_id": b})),
            call_line("plan.start", json!({"card_id": c})),
        ]
        .join("\n"),
        &format!("waits on {a} (review)"),
    )
    .await;
    assert!(t.contains(&format!("Plan of {plan}: 0/3 done; 0 of 1 running.")), "{t}");
    assert!(
        t.contains(&format!("{a} [review] \"Step A\" session {sa} (idle, implementer) changeset {}", s(&cs_a["id"]))),
        "{t}"
    );
    assert!(t.contains("last message: "), "{t}");
    assert!(t.contains(&format!("{c} [ready] \"Step C\" waits on: {a} no session yet")), "{t}");
    assert!(t.contains(&format!("on {b} \"Step B\"")), "{t}");
    let sb = session_on(&core, &pid, &b).await;
    wait_news(&core, &orch, &format!("{b} \"Step B\": its work is queued for review")).await;

    // The user merges A: its session finishes, the orchestrator hears it, and C can start.
    let merged = core
        .call("review.approve", json!({"changeset_id": cs_a["id"]}))
        .await;
    assert_eq!(merged["state"], "merged");
    wait_news(
        &core,
        &orch,
        &format!(
            "{a} \"Step A\": the user merged its work (changeset {}); the card is done.",
            s(&cs_a["id"])
        ),
    )
    .await;
    send(
        &core,
        &orch,
        &call_line("plan.start", json!({"card_id": c})),
        &format!("on {c} \"Step C\""),
    )
    .await;
    let sc = session_on(&core, &pid, &c).await;
    assert_ne!(sc, sb);
    wait_news(&core, &orch, &format!("{c} \"Step C\": its work is queued for review")).await;
    let t = send(
        &core,
        &orch,
        &call_line("plan.status", json!({})),
        &format!("Plan of {plan}: 1/3 done"),
    )
    .await;
    assert!(t.contains(&format!("{a} [done]")), "{t}");

    core.shutdown().await;
}

/// `plan.send` and `plan.stop` on the orchestrator's own steps only, a stop by the user
/// told and one by the orchestrator not, plan edits told before the next message, an
/// agent card turning into the user's when the user edits it, a turn with nothing to
/// review, the orchestrator's stop taking its steps with it, and usage counted under
/// the orchestrator.
#[tokio::test(flavor = "multi_thread")]
async fn orchestrator_sends_stops_and_hears_plan_edits() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = project(&core, &f, None).await;
    let plan = card(&core, &pid, "Ship the feature", "made by a test", None, &[]).await;
    let a = card(&core, &pid, "Step A", "@write a.txt from A", Some(&plan), &[]).await;
    let b = card(&core, &pid, "Step B", "@write b.txt from B", Some(&plan), &[]).await;

    let script = [
        call_line("plan.start", json!({"card_id": a})),
        call_line("plan.start", json!({"card_id": b})),
        call_line(
            "board.create",
            json!({"title": "Step E", "description": "made by the orchestrator"}),
        ),
    ]
    .join("\n");
    let orch = orchestrator(&core, &pid, &plan, &script).await;
    core.wait_text(&orch, "driver call: Created").await;
    let sa = session_on(&core, &pid, &a).await;
    let sb = session_on(&core, &pid, &b).await;
    wait_news(&core, &orch, &format!("{a} \"Step A\": its work is queued")).await;
    wait_news(&core, &orch, &format!("{b} \"Step B\": its work is queued")).await;

    // board.create from an orchestrator adds a step to its plan, written by an agent;
    // the user's edit makes it the user's.
    let cards = core.call("card.list", json!({"project_id": pid})).await["cards"].clone();
    let ecard = cards
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["title"] == "Step E")
        .cloned()
        .expect("the orchestrator's card");
    let e = s(&ecard["id"]).to_string();
    assert_eq!(ecard["parent"], plan.as_str(), "{ecard}");
    assert_eq!(ecard["author"], "agent", "{ecard}");
    let edited = core
        .call(
            "card.update",
            json!({"project_id": pid, "card_id": e, "title": "Step E, by the user"}),
        )
        .await;
    assert_eq!(edited["author"], "user", "{edited}");

    // More plan edits by the user: none wakes the orchestrator...
    let d = card(&core, &pid, "Step D", "made by a test", Some(&plan), &[]).await;
    core.call(
        "card.update",
        json!({"project_id": pid, "card_id": b, "acceptance": "b.txt exists"}),
    )
    .await;
    let sd = core.start(&pid, Some(&d), "hello").await;
    let sd = s(&sd["id"]).to_string();
    core.wait_state(&sd, &["idle"]).await;

    // ...they go first when the orchestrator gets its next message.
    let t = send(
        &core,
        &orch,
        &[
            call_line("plan.send", json!({"card_id": a, "text": "Also add a test."})),
            call_line("plan.stop", json!({"card_id": b})),
            call_line("plan.send", json!({"card_id": d, "text": "hi"})),
            call_line("plan.start", json!({"card_id": d})),
            call_line("plan.status", json!({})),
        ]
        .join("\n"),
        "driver call: Plan of",
    )
    .await;
    let msgs = messages(&core, &orch).await;
    let mine = msgs
        .iter()
        .position(|(o, t)| o == "user" && t.contains("plan.status"))
        .expect("the user's message");
    let edits = msgs
        .iter()
        .position(|(o, t)| o == "core" && t.contains(&format!("the user added step {d} \"Step D\"")))
        .expect("the edits as news");
    assert!(edits < mine, "the edits went before the message: {msgs:?}");
    let n = &msgs[edits].1;
    assert!(
        n.contains(&format!("the user changed step {e} \"Step E, by the user\": title.")),
        "{n}"
    );
    assert!(n.contains(&format!("the user changed step {b} \"Step B\": acceptance.")), "{n}");
    assert!(!n.contains(&format!("the user added step {e}")), "its own card: {n}");

    assert!(t.contains(&format!("Sent to session {sa} on {a}")), "{t}");
    assert!(t.contains(&format!("Stopping session {sb} on {b}; its work goes to review.")), "{t}");
    assert!(
        t.contains(&format!("session {sd} on {d} was not started by this plan; the user runs it")),
        "{t}"
    );
    assert!(t.contains(&format!("session {sd} already works on card {d}")), "{t}");
    assert!(t.contains(&format!("session {sd} (idle, implementer, not yours)")), "{t}");

    // The step got the message as the orchestrator's.
    wait_until!("A's message from the orchestrator", {
        messages(&core, &sa)
            .await
            .into_iter()
            .find(|(o, t)| o == "orchestrator" && t == "From the orchestrator:\nAlso add a test.")
    });
    let b_now = core.wait_stopped(&sb).await;
    assert_eq!(b_now["live"], false, "{b_now}");

    // The user stops A themselves: the orchestrator hears it.
    wait_until!("A's second turn", {
        (core.turns(&sa).await >= 2).then_some(())
    });
    core.wait_state(&sa, &["idle"]).await;
    core.stop(&sa).await;
    wait_news(&core, &orch, &format!("{a} \"Step A\": the user stopped session {sa}; the card is in review.")).await;

    // A step whose turn queues nothing.
    send(
        &core,
        &orch,
        &call_line("plan.start", json!({"card_id": e})),
        &format!("on {e} \"Step E, by the user\""),
    )
    .await;
    let se = session_on(&core, &pid, &e).await;
    wait_news(
        &core,
        &orch,
        &format!("{e} \"Step E, by the user\": ended its turn; nothing waits for review."),
    )
    .await;
    assert!(
        news(&core, &orch)
            .await
            .iter()
            .all(|n| !n.contains(&format!("stopped session {sb}"))),
        "plan.stop is not news to the orchestrator that asked for it"
    );

    // Stopping the orchestrator stops the steps it started, not the user's session.
    core.wait_state(&orch, &["idle"]).await;
    core.stop(&orch).await;
    let e_now = core.wait_stopped(&se).await;
    assert_eq!(e_now["live"], false, "{e_now}");
    assert_eq!(core.card_get(&pid, &e).await["state"], "ready", "no work: back to ready");
    assert_eq!(core.session(&sd).await["live"], true, "the user's session runs on");

    // The orchestrator's usage counts its steps (A, B, E), not the user's session on D.
    let sum = core
        .call("usage.summary", json!({"project_id": pid, "session_id": orch}))
        .await;
    assert_eq!(sum["sessions"], 4, "{sum}");

    core.shutdown().await;
}
