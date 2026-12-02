//! Integration tests for the project manager (`tool_scope: manage`): an advisor without a
//! card, started with `manager.start`, that starts sessions on ready cards with
//! `manage.start`, hears what they do and what happens on the board as core messages,
//! and reports to the user. The scripted `fake` backend is the project's default
//! backend, so the sessions it starts run fake scripts too: a session's script is its
//! card's description, the manager's is its prompt (`@driver call {...}` calls a
//! gateway tool).

#[macro_use]
mod common;

use common::*;
use serde_json::{json, Value};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

/// Open the project with the fake as the default backend and `manager` as the
/// manager settings (no usage budget: the fake reports no plan limits).
async fn project(core: &Core, f: &Fixture, manager: Value) -> String {
    let project = core.open_project(f).await;
    let pid = s(&project["id"]).to_string();
    let mut settings = project["settings"].clone();
    settings["default_backend"] = json!("fake");
    let mut m = manager;
    m["budget_percent"] = json!(0);
    settings["manager"] = m;
    let updated = core
        .call(
            "project.update_settings",
            json!({"project_id": pid, "settings": settings}),
        )
        .await;
    assert_eq!(updated["settings"]["default_backend"], "fake");
    pid
}

async fn set_manager(core: &Core, pid: &str, manager: Value) {
    let project = core.call("project.get", json!({"project_id": pid})).await;
    let mut settings = project["settings"].clone();
    let mut m = manager;
    m["budget_percent"] = json!(0);
    settings["manager"] = m;
    core.call(
        "project.update_settings",
        json!({"project_id": pid, "settings": settings}),
    )
    .await;
}

/// A card in `state` written by the user; returns its id.
async fn card(core: &Core, pid: &str, title: &str, script: &str, state: &str, depends_on: &[&str]) -> String {
    let c = core
        .call(
            "card.create",
            json!({"project_id": pid, "title": title, "description": script, "state": state,
                   "depends_on": depends_on}),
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

async fn manager(core: &Core, pid: &str, script: &str) -> String {
    let sess = core
        .call("manager.start", json!({"project_id": pid, "prompt": script}))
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

/// The board news the manager got (core messages), in order.
async fn news(core: &Core, mgr: &str) -> Vec<String> {
    messages(core, mgr)
        .await
        .into_iter()
        .filter(|(o, t)| o == "core" && t.contains("news from the board"))
        .map(|(_, t)| t)
        .collect()
}

/// Wait for a news message with `needle`.
async fn wait_news(core: &Core, mgr: &str, needle: &str) -> String {
    wait_until!(format!("news {needle:?} for {mgr}"), {
        news(core, mgr).await.into_iter().find(|t| t.contains(needle))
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

/// Auto dispatch: one manager per project, refusals of `manage.start` (backlog, open
/// dependency, the parallel limit), a started session's record and first prompt, news
/// of its turn and merge, board news (a card made ready, a done card letting another
/// start), `manage.status`, the manager's stop leaving its sessions running and the next
/// manager hearing about them, `manage.report` into the inbox, and
/// `manager.get`/`manager.save`.
#[tokio::test(flavor = "multi_thread")]
async fn manager_starts_cards_and_hears_the_board() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = project(&core, &f, json!({"dispatch": "auto", "parallel": 1})).await;
    // `@bash` asks the user (the session waits); `@write` in its worktree does not.
    let a = card(&core, &pid, "Card A", "@bash echo from-a
@write a.txt from A", "ready", &[]).await;
    let b = card(&core, &pid, "Card B", "@bash echo from-b
@write b.txt from B", "ready", &[]).await;
    let c = card(&core, &pid, "Card C", "@write c.txt from C", "ready", &[&a]).await;
    let d = card(&core, &pid, "Card D", "@write d.txt from D", "backlog", &[]).await;

    let script = [
        call_line("manage.start", json!({"card_id": d})),
        call_line("manage.start", json!({"card_id": c})),
        call_line("manage.start", json!({"card_id": a, "prompt": "Keep it small."})),
        call_line("manage.start", json!({"card_id": b})),
    ]
    .join("\n");
    let mid = manager(&core, &pid, &script).await;
    let m = core.session(&mid).await;
    assert_eq!(m["tool_scope"], "manage", "{m}");
    assert_eq!(m["preset"], "advisor", "{m}");
    assert_eq!(m["title"], "Project manager", "{m}");
    assert!(m["card_id"].is_null(), "{m}");
    assert_eq!(m["workspace"]["kind"], "checkout", "{m}");

    // One manager per project, and only through manager.start.
    let e = core
        .call_err("manager.start", json!({"project_id": pid}))
        .await;
    assert!(e.message.contains("already the project manager"), "{e:?}");
    let e = core
        .call_err(
            "session.start",
            json!({"project_id": pid, "backend": "fake", "tool_scope": "manage"}),
        )
        .await;
    assert!(e.message.contains("manager.start"), "{e:?}");

    let t = wait_said(&core, &mid, "(parallel 1)").await;
    assert!(t.contains(&format!("card {d} cannot start: it is in the backlog")), "{t}");
    assert!(t.contains(&format!("card {c} cannot start: it waits on {a} (ready)")), "{t}");
    assert!(t.contains(&format!("on {a} \"Card A\"")), "{t}");
    assert!(t.contains("1 of your sessions already run (parallel 1)"), "B waits: {t}");

    // The session: the card's preset, its parent the manager, the manager's words after
    // the card text.
    let sa = session_on(&core, &pid, &a).await;
    let rec = core.session(&sa).await;
    assert_eq!(rec["parent_session"], mid.as_str(), "{rec}");
    assert_eq!(rec["preset"], "implementer", "{rec}");
    let first = &messages(&core, &sa).await[0].1;
    assert!(first.starts_with("Task: Card A"), "{first}");
    assert!(first.contains("A project manager session started this one"), "{first}");
    assert!(first.contains("From the project manager:\nKeep it small."), "{first}");

    // Its permission request goes to the user; the manager hears about the queued work.
    let pending = core.wait_pending(&pid, 1).await;
    assert_eq!(pending[0]["session_id"], sa.as_str());
    core.call(
        "permission.answer",
        json!({"request_id": pending[0]["id"], "behavior": "allow"}),
    )
    .await;
    wait_news(&core, &mid, &format!("{a} \"Card A\": its work is queued for review")).await;
    let cs_a = core
        .wait_changeset(&pid, &sa, "queued", |c| c["state"] == "queued")
        .await;

    // The user moves D to ready: board news.
    core.call(
        "card.move",
        json!({"project_id": pid, "card_id": d, "state": "ready"}),
    )
    .await;
    wait_news(&core, &mid, &format!("{d} \"Card D\" is ready.")).await;

    // Status: A in review (not counted against parallel), B and D can start, C waits.
    let t = send(&core, &mid, &call_line("manage.status", json!({})), "Backlog: 0").await;
    assert!(t.contains("Dispatch auto (you start sessions); 0 of 1 of your sessions running."), "{t}");
    assert!(t.contains(&format!("{b} \"Card B\": can start")), "{t}");
    assert!(t.contains(&format!("{d} \"Card D\": can start")), "{t}");
    assert!(t.contains(&format!("{c} \"Card C\": not now: it waits on {a} (review)")), "{t}");
    assert!(
        t.contains(&format!(
            "{a} \"Card A\" [review] session {sa} (idle, implementer) changeset {}",
            s(&cs_a["id"])
        )),
        "{t}"
    );
    assert!(t.contains("last message: "), "{t}");

    // The user merges A: the manager hears it, and that C can start now.
    let merged = core
        .call("review.approve", json!({"changeset_id": cs_a["id"]}))
        .await;
    assert_eq!(merged["state"], "merged");
    wait_news(&core, &mid, &format!("{a} \"Card A\": the user merged its work")).await;
    wait_news(
        &core,
        &mid,
        &format!("{a} \"Card A\" is done; these ready cards can start now: {c} \"Card C\"."),
    )
    .await;

    // B starts; then the user stops the manager: B keeps running.
    send(
        &core,
        &mid,
        &call_line("manage.start", json!({"card_id": b})),
        &format!("on {b} \"Card B\""),
    )
    .await;
    let sb = session_on(&core, &pid, &b).await;
    let pending = core.wait_pending(&pid, 1).await;
    assert_eq!(pending[0]["session_id"], sb.as_str());
    core.stop(&mid).await;
    core.wait_stopped(&mid).await;
    assert!(core.pending_permissions(&pid).await.len() == 1, "B still waits for the user");

    // The next manager hears about B, which the first one started.
    let report = call_line(
        "manage.report",
        json!({"summary": "B is in review", "details": "Look at **B**.", "needs_user": true}),
    );
    let m2 = manager(&core, &pid, &report).await;
    wait_said(&core, &m2, "Reported; it is in the user's inbox too.").await;
    core.call(
        "permission.answer",
        json!({"request_id": pending[0]["id"], "behavior": "allow"}),
    )
    .await;
    wait_news(&core, &m2, &format!("{b} \"Card B\": its work is queued for review")).await;

    // The report: an event on the manager, and an inbox item since it needs the user.
    let r = core.events_of(&m2, "manager_report").await;
    assert_eq!(r[0]["summary"], "B is in review", "{r:?}");
    assert_eq!(r[0]["needs_user"], true, "{r:?}");
    let inbox = core.inbox(&pid).await;
    assert!(
        inbox.iter().any(|i| i["title"] == "Project manager: B is in review"),
        "{inbox:?}"
    );

    // Instructions: written, read back, removed.
    let info = core.call("manager.get", json!({"project_id": pid})).await;
    assert_eq!(info["session"]["id"], m2.as_str(), "{info}");
    assert_eq!(info["instructions"], "", "{info}");
    let info = core
        .call(
            "manager.save",
            json!({"project_id": pid, "instructions": "Prefer small cards."}),
        )
        .await;
    assert_eq!(info["instructions"], "Prefer small cards.", "{info}");
    let file = f.repo.join(".driver/manager.md");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "Prefer small cards.");
    core.call("manager.save", json!({"project_id": pid, "instructions": "  "}))
        .await;
    assert!(!file.exists());

    core.shutdown().await;
}

/// Confirm dispatch: each start asks the user (a decline comes back to the manager, an
/// allow starts the session), the settings' card filter and authors, dispatch off, and
/// the manager's own cards going to the backlog where only the user makes them ready.
#[tokio::test(flavor = "multi_thread")]
async fn manager_asks_before_starting_and_follows_its_settings() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let settings = json!({"dispatch": "confirm", "parallel": 2, "cards": "user", "card_filter": "[auto]"});
    let pid = project(&core, &f, settings).await;
    let a = card(&core, &pid, "[AUTO] Card A", "@write a.txt from A", "ready", &[]).await;
    let x = card(&core, &pid, "Card X", "@write x.txt from X", "ready", &[]).await;

    let script = [
        call_line("manage.start", json!({"card_id": x})),
        call_line("manage.start", json!({"card_id": a})),
    ]
    .join("\n");
    let mid = manager(&core, &pid, &script).await;

    // X is filtered out; A asks the user.
    let pending = core.wait_pending(&pid, 1).await;
    assert_eq!(pending[0]["session_id"], mid.as_str(), "{pending:?}");
    assert_eq!(pending[0]["tool_name"], "driver:manage.start", "{pending:?}");
    assert!(
        s(&pending[0]["summary"]).contains(&format!("start a session on {a}")),
        "{pending:?}"
    );

    // Declined: no session, and the manager is told not to ask again.
    core.call(
        "permission.answer",
        json!({"request_id": pending[0]["id"], "behavior": "deny", "message": "Not today."}),
    )
    .await;
    // (The fake says a turn's text when the turn ends.)
    let t = wait_said(&core, &mid, &format!("Do not ask again for card {a}")).await;
    assert!(t.contains("Not today."), "{t}");
    assert!(t.contains(&format!("card {x} cannot start: its title lacks \"[auto]\"")), "{t}");
    assert!(core.card_get(&pid, &a).await["sessions"]
        .as_array()
        .is_none_or(|v| v.is_empty()));

    // Asked again (the user said so), allowed: the session starts.
    core.call(
        "session.send",
        json!({"session_id": mid, "text": call_line("manage.start", json!({"card_id": a}))}),
    )
    .await;
    let pending = core.wait_pending(&pid, 1).await;
    assert_eq!(pending[0]["session_id"], mid.as_str(), "{pending:?}");
    core.call(
        "permission.answer",
        json!({"request_id": pending[0]["id"], "behavior": "allow"}),
    )
    .await;
    wait_said(&core, &mid, &format!("on {a} \"[AUTO] Card A\"")).await;
    let sa = session_on(&core, &pid, &a).await;
    assert_eq!(core.session(&sa).await["parent_session"], mid.as_str());

    // Its cards go to the backlog, unlinked; it may not make them ready.
    let t = send(
        &core,
        &mid,
        &call_line("board.create", json!({"title": "[auto] Follow-up", "state": "ready"})),
        "the user moves them to ready",
    )
    .await;
    let made = t
        .split("Created card ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .unwrap()
        .to_string();
    let c = core.card_get(&pid, &made).await;
    assert_eq!(c["state"], "backlog", "{c}");
    assert_eq!(c["author"], "agent", "{c}");
    assert!(c["sessions"].as_array().is_none_or(|v| v.is_empty()), "{c}");
    send(
        &core,
        &mid,
        &call_line("board.move", json!({"card_id": made, "state": "ready"})),
        "leave moving cards to ready to the user",
    )
    .await;

    // Agent cards only now: the user's card is refused. Then dispatch off.
    set_manager(&core, &pid, json!({"dispatch": "auto", "cards": "agent"})).await;
    let y = card(&core, &pid, "Card Y", "@write y.txt from Y", "ready", &[]).await;
    send(
        &core,
        &mid,
        &call_line("manage.start", json!({"card_id": y})),
        &format!("card {y} cannot start: the user wrote it"),
    )
    .await;
    set_manager(&core, &pid, json!({"dispatch": "off"})).await;
    send(
        &core,
        &mid,
        &call_line("manage.start", json!({"card_id": y})),
        "dispatch off",
    )
    .await;

    core.shutdown().await;
}
