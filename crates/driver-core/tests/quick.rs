//! Integration tests of effort levels (`session.start{effort}`, `default_effort`,
//! `session.set_options`) and of the quick chat (`quick.*`): a core on a test socket
//! with the scripted `fake` backend, which records `--model` / `--effort` in the
//! `backend_started` args like the Claude adapter passes them.

#[macro_use]
mod common;

use common::*;
use serde_json::{json, Value};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

/// The args of every `backend_started` of the session, in order.
async fn starts(core: &Core, sid: &str) -> Vec<(bool, String)> {
    core.events_of(sid, "backend_started")
        .await
        .into_iter()
        .map(|d| {
            let args: Vec<String> = d["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap().to_string())
                .collect();
            (d["resumed"] == true, args.join(" "))
        })
        .collect()
}

async fn update_settings(core: &Core, pid: &str, f: impl FnOnce(&mut Value)) -> Value {
    let p = core.call("project.get", json!({"project_id": pid})).await;
    let mut settings = p["settings"].clone();
    f(&mut settings);
    core.call(
        "project.update_settings",
        json!({"project_id": pid, "settings": settings}),
    )
    .await
}

/// Send to an idle session and wait for the turn to end.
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

/// `quick.send`, then wait for the turn to end; returns the chat.
async fn quick_send(core: &Core, pid: &str, text: &str, extra: Value) -> Value {
    let mut p = json!({"project_id": pid, "text": text});
    if let Value::Object(m) = extra {
        for (k, v) in m {
            p[k] = v;
        }
    }
    let before = match core.call("quick.get", json!({"project_id": pid})).await["chat"]["id"]
        .as_str()
    {
        Some(id) => core.turns(id).await,
        None => 0,
    };
    let chat = core.call("quick.send", p).await;
    let sid = s(&chat["id"]).to_string();
    wait_until!("the quick turn to end", {
        (core.turns(&sid).await > before).then_some(())
    });
    core.wait_state(&sid, &["idle"]).await
}

/// Backend capabilities list the effort levels; `default_effort` applies to a start
/// without one; `session.start{effort}` wins; the level reaches the backend args; an
/// unknown level is refused; `session.set_options` changes model and effort for the
/// next message by resuming the idle process with the new flags (a no-op does not
/// restart), and `null` goes back to the backend default (no flag).
#[tokio::test(flavor = "multi_thread")]
async fn effort_default_start_and_set_options() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();

    let backends = core.call("backend.list", json!({})).await;
    let fake = backends["backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == "fake")
        .unwrap()
        .clone();
    assert_eq!(fake["capabilities"]["effort_selection"], true, "{fake}");
    assert_eq!(
        fake["efforts"],
        json!(["low", "medium", "high", "xhigh", "max"])
    );

    // No default: no flag, no field.
    let a = core.start(&pid, None, "hello").await;
    let a_id = s(&a["id"]).to_string();
    assert!(a.get("effort").is_none(), "{a}");
    core.wait_state(&a_id, &["idle"]).await;
    assert!(!starts(&core, &a_id).await[0].1.contains("--effort"));

    let upd = update_settings(&core, &pid, |st| st["default_effort"] = json!("low")).await;
    assert_eq!(upd["settings"]["default_effort"], "low");
    let b = core.start(&pid, None, "hello").await;
    let b_id = s(&b["id"]).to_string();
    assert_eq!(b["effort"], "low");
    core.wait_state(&b_id, &["idle"]).await;
    assert!(starts(&core, &b_id).await[0].1.contains("--effort low"));
    let started = core.events_of(&b_id, "session_started").await;
    assert_eq!(started[0]["effort"], "low", "{started:?}");

    let c = core
        .call(
            "session.start",
            json!({"project_id": pid, "backend": "fake", "preset": "advisor",
                   "prompt": "hi", "effort": "xhigh", "model": "haiku"}),
        )
        .await;
    let c_id = s(&c["id"]).to_string();
    assert_eq!(c["effort"], "xhigh");
    core.wait_state(&c_id, &["idle"]).await;
    let args = &starts(&core, &c_id).await[0].1;
    assert!(args.contains("--model haiku --effort xhigh"), "{args}");

    let e = core
        .call_err(
            "session.start",
            json!({"project_id": pid, "backend": "fake", "preset": "advisor",
                   "prompt": "hi", "effort": "bogus"}),
        )
        .await;
    assert_eq!(e.code, -32602, "{}", e.message);

    // Live change: the record changes now, the process on the next message.
    let r = core
        .call(
            "session.set_options",
            json!({"session_id": b_id, "effort": "max", "model": "sonnet"}),
        )
        .await;
    assert_eq!(r["effort"], "max");
    assert_eq!(r["model"], "sonnet");
    assert_eq!(starts(&core, &b_id).await.len(), 1, "not restarted yet");
    send(&core, &b_id, "again").await;
    let st = starts(&core, &b_id).await;
    assert_eq!(st.len(), 2, "{st:?}");
    assert!(st[1].0, "resumed: {st:?}");
    assert!(st[1].1.contains("--model sonnet --effort max"), "{st:?}");
    assert_eq!(core.session(&b_id).await["live"], true);

    // Unchanged options: no restart.
    let r = core
        .call(
            "session.set_options",
            json!({"session_id": b_id, "effort": "max"}),
        )
        .await;
    assert_eq!(r["effort"], "max");
    send(&core, &b_id, "same").await;
    assert_eq!(starts(&core, &b_id).await.len(), 2);

    // null: back to the backend default; an absent field stays as it is.
    let r = core
        .call(
            "session.set_options",
            json!({"session_id": b_id, "effort": null}),
        )
        .await;
    assert!(r.get("effort").is_none(), "{r}");
    assert_eq!(r["model"], "sonnet");
    send(&core, &b_id, "default").await;
    let st = starts(&core, &b_id).await;
    assert_eq!(st.len(), 3, "{st:?}");
    assert!(!st[2].1.contains("--effort"), "{st:?}");

    let e = core
        .call_err(
            "session.set_options",
            json!({"session_id": b_id, "effort": "turbo"}),
        )
        .await;
    assert_eq!(e.code, -32602, "{}", e.message);
    let fin = core.stop(&a_id).await;
    assert_eq!(fin["state"], "finished");
    let e = core
        .call_err(
            "session.set_options",
            json!({"session_id": a_id, "effort": "low"}),
        )
        .await;
    assert_eq!(e.code, 1020, "{}", e.message);
    assert_eq!(core.shutdown().await, 0);
}

/// The advisor tool model (`--advisor`): `default_advisor_model` applies to a start
/// without one, an explicit `""` starts without an advisor, `session.set_options`
/// changes it for the next message (`null`: off), and `quick.send` takes one.
#[tokio::test(flavor = "multi_thread")]
async fn advisor_model_default_start_and_set_options() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();

    let backends = core.call("backend.list", json!({})).await;
    let fake = backends["backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == "fake")
        .unwrap()
        .clone();
    assert_eq!(fake["capabilities"]["advisor_selection"], true, "{fake}");
    assert_eq!(fake["advisor_models"], json!(["fake-advisor"]));

    update_settings(&core, &pid, |st| st["default_advisor_model"] = json!("opus")).await;
    let a = core.start(&pid, None, "hello").await;
    let a_id = s(&a["id"]).to_string();
    assert_eq!(a["advisor_model"], "opus", "{a}");
    core.wait_state(&a_id, &["idle"]).await;
    assert!(starts(&core, &a_id).await[0].1.contains("--advisor opus"));
    let started = core.events_of(&a_id, "session_started").await;
    assert_eq!(started[0]["advisor_model"], "opus", "{started:?}");

    // An explicit "" overrides the project default.
    let b = core
        .call(
            "session.start",
            json!({"project_id": pid, "backend": "fake", "preset": "advisor",
                   "prompt": "hi", "advisor_model": ""}),
        )
        .await;
    let b_id = s(&b["id"]).to_string();
    assert!(b.get("advisor_model").is_none(), "{b}");
    core.wait_state(&b_id, &["idle"]).await;
    assert!(!starts(&core, &b_id).await[0].1.contains("--advisor"));

    // Live change on the next message; null turns it off again.
    let r = core
        .call(
            "session.set_options",
            json!({"session_id": b_id, "advisor_model": "fable"}),
        )
        .await;
    assert_eq!(r["advisor_model"], "fable");
    send(&core, &b_id, "again").await;
    let st = starts(&core, &b_id).await;
    assert_eq!(st.len(), 2, "{st:?}");
    assert!(st[1].0 && st[1].1.contains("--advisor fable"), "{st:?}");
    let r = core
        .call(
            "session.set_options",
            json!({"session_id": b_id, "advisor_model": null}),
        )
        .await;
    assert!(r.get("advisor_model").is_none(), "{r}");
    send(&core, &b_id, "off").await;
    let st = starts(&core, &b_id).await;
    assert_eq!(st.len(), 3, "{st:?}");
    assert!(!st[2].1.contains("--advisor"), "{st:?}");

    let chat = quick_send(&core, &pid, "hi", json!({"advisor_model": "sonnet"})).await;
    assert_eq!(chat["advisor_model"], "sonnet", "{chat}");
    let q = s(&chat["id"]).to_string();
    assert!(starts(&core, &q).await[0].1.contains("--advisor sonnet"));
    assert_eq!(core.shutdown().await, 0);
}

/// The quick chat: lazy start on the first message in the checkout, Pair permissions
/// (Bash asks, labelled in the inbox), multi-turn, model/effort per message, no card,
/// branch, changeset or review, not in `session.list` / the snapshot, not blocking a
/// Pair session on the checkout, `quick.new` / `quick.list` / `quick.open`, refused
/// `session.stop`, and everything back after a core restart.
#[tokio::test(flavor = "multi_thread")]
async fn quick_chat_lifecycle() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    update_settings(&core, &pid, |st| {
        st["default_backend"] = json!("fake");
        st["session_cap"] = json!(1);
    })
    .await;

    let g = core.call("quick.get", json!({"project_id": pid})).await;
    assert!(g["chat"].is_null(), "{g}");
    let l = core.call("quick.list", json!({"project_id": pid})).await;
    assert!(l["active"].is_null() && l["archived"] == json!([]), "{l}");
    let e = core
        .call_err("quick.send", json!({"project_id": pid, "text": "  "}))
        .await;
    assert_eq!(e.code, -32602);
    // Only quick.send makes a chat.
    let e = core
        .call_err(
            "session.start",
            json!({"project_id": pid, "backend": "fake", "preset": "pair", "prompt": "hi", "tool_scope": "quick"}),
        )
        .await;
    assert_eq!(e.code, -32602, "{}", e.message);

    // First message: the chat starts; Bash asks like Pair in the checkout.
    let chat = core
        .call(
            "quick.send",
            json!({"project_id": pid, "text": "@bash echo quick", "effort": "low"}),
        )
        .await;
    let q1 = s(&chat["id"]).to_string();
    assert_eq!(chat["tool_scope"], "quick", "{chat}");
    assert_eq!(chat["preset"], "pair");
    assert_eq!(chat["workspace"]["kind"], "checkout");
    assert_eq!(chat["effort"], "low");
    assert!(chat["card_id"].is_null(), "{chat}");
    let req = core.wait_pending(&pid, 1).await.remove(0);
    assert_eq!(req["session_id"], q1.as_str());
    let item = core
        .inbox(&pid)
        .await
        .into_iter()
        .find(|i| i["kind"] == "permission_request")
        .expect("inbox item");
    assert!(
        s(&item["detail"]).starts_with("Quick chat: "),
        "labelled: {item}"
    );

    // While it waits: not in the session list or the snapshot; a Pair session on the
    // checkout is not blocked by it, and the session cap does not count it.
    let list = core.call("session.list", json!({"project_id": pid})).await;
    assert_eq!(list["sessions"], json!([]), "{list}");
    let snap = core
        .call("project.snapshot", json!({"project_id": pid}))
        .await;
    assert_eq!(snap["sessions"], json!([]), "{snap}");
    let pair = core
        .call(
            "session.start",
            json!({"project_id": pid, "backend": "fake", "preset": "pair", "prompt": "hello"}),
        )
        .await;
    let pair_id = s(&pair["id"]).to_string();
    core.wait_state(&pair_id, &["idle"]).await;
    core.stop(&pair_id).await;

    core.call(
        "permission.answer",
        json!({"request_id": req["id"], "behavior": "allow"}),
    )
    .await;
    core.wait_state(&q1, &["idle"]).await;
    let results = core.events_of(&q1, "tool_result").await;
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(f.driver_branches().is_empty());
    assert!(core.queue(&pid, true).await.is_empty());
    let cards = core.call("card.list", json!({"project_id": pid})).await;
    assert_eq!(cards["cards"], json!([]));

    // Second message: same chat, same process; a changed effort resumes with it.
    let again = quick_send(&core, &pid, "second", json!({})).await;
    assert_eq!(again["id"], q1.as_str());
    assert_eq!(core.turns(&q1).await, 2);
    let third = quick_send(&core, &pid, "third", json!({"effort": "high"})).await;
    assert_eq!(third["effort"], "high");
    let st = starts(&core, &q1).await;
    assert_eq!(st.len(), 2, "{st:?}");
    assert!(st[1].0 && st[1].1.contains("--effort high"), "{st:?}");

    // Stop / take over are refused.
    let e = core
        .call_err("session.stop", json!({"session_id": q1}))
        .await;
    assert_eq!(e.code, -32602, "{}", e.message);
    let e = core
        .call_err("session.take_over", json!({"session_id": q1}))
        .await;
    assert_eq!(e.code, -32602, "{}", e.message);

    // New chat: the old one is archived (process down), the next message starts one.
    core.call("quick.new", json!({"project_id": pid})).await;
    let g = core.call("quick.get", json!({"project_id": pid})).await;
    assert!(g["chat"].is_null(), "{g}");
    let old = core.session(&q1).await;
    assert_eq!(old["archived"], true, "{old}");
    assert_eq!(old["live"], false, "{old}");
    let second = quick_send(&core, &pid, "new topic", json!({})).await;
    let q2 = s(&second["id"]).to_string();
    assert_ne!(q1, q2);
    assert_eq!(core.turns(&q2).await, 1);
    let l = core.call("quick.list", json!({"project_id": pid})).await;
    assert_eq!(l["active"]["id"], q2.as_str(), "{l}");
    assert_eq!(l["archived"].as_array().unwrap().len(), 1, "{l}");
    assert_eq!(l["archived"][0]["id"], q1.as_str());

    // Reopen the first: it resumes; the second is archived.
    let opened = core
        .call("quick.open", json!({"project_id": pid, "session_id": q1}))
        .await;
    assert_eq!(opened["id"], q1.as_str());
    assert!(opened.get("archived").is_none(), "{opened}");
    let l = core.call("quick.list", json!({"project_id": pid})).await;
    assert_eq!(l["active"]["id"], q1.as_str());
    assert_eq!(l["archived"][0]["id"], q2.as_str());
    quick_send(&core, &pid, "back again", json!({})).await;
    assert_eq!(core.turns(&q1).await, 4);
    let st = starts(&core, &q1).await;
    assert!(st.last().unwrap().0, "resumed: {st:?}");

    // quick.open refuses a session that is not a quick chat.
    let e = core
        .call_err(
            "quick.open",
            json!({"project_id": pid, "session_id": pair_id}),
        )
        .await;
    assert_eq!(e.code, -32602, "{}", e.message);

    // The session-count hint does not count quick chats.
    let sig = core.call("audit.signals", json!({"project_id": pid})).await;
    assert_eq!(sig["sessions"], 1, "only the pair session: {sig}");

    // Core restart: the chats are still there and the active one resumes.
    assert_eq!(core.shutdown().await, 0);
    let core = start_core(&f).await;
    let g = core.call("quick.get", json!({"project_id": pid})).await;
    assert_eq!(g["chat"]["id"], q1.as_str(), "{g}");
    assert_eq!(g["chat"]["live"], false);
    let l = core.call("quick.list", json!({"project_id": pid})).await;
    assert_eq!(l["archived"][0]["id"], q2.as_str(), "{l}");
    let list = core.call("session.list", json!({"project_id": pid})).await;
    assert_eq!(list["sessions"], json!([]), "{list}");
    quick_send(&core, &pid, "after restart", json!({})).await;
    assert_eq!(core.turns(&q1).await, 5);
    let st = starts(&core, &q1).await;
    assert!(st.last().unwrap().0, "resumed after restart: {st:?}");
    assert_eq!(core.shutdown().await, 0);
}

/// Archiving a chat with a running turn cuts it off; reopened, `quick.send` continues
/// it. `session.interrupt` works on a quick chat.
#[tokio::test(flavor = "multi_thread")]
async fn quick_chat_interrupt_and_archive_while_running() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    update_settings(&core, &pid, |st| st["default_backend"] = json!("fake")).await;

    let chat = core
        .call("quick.send", json!({"project_id": pid, "text": "@sleep 60000"}))
        .await;
    let q = s(&chat["id"]).to_string();
    core.wait_state(&q, &["running"]).await;
    wait_until!("backend session id", {
        let sb = core.session(&q).await;
        sb["backend_session_id"].is_string().then_some(())
    });
    core.call("session.interrupt", json!({"session_id": q}))
        .await;
    core.wait_state(&q, &["idle", "interrupted"]).await;

    core.call("quick.send", json!({"project_id": pid, "text": "@sleep 60000"}))
        .await;
    core.wait_state(&q, &["running"]).await;
    core.call("quick.new", json!({"project_id": pid})).await;
    let old = core.session(&q).await;
    assert_eq!(old["state"], "interrupted", "{old}");
    assert_eq!(old["archived"], true);
    core.call("quick.open", json!({"project_id": pid, "session_id": q}))
        .await;
    let back = quick_send(&core, &pid, "go on", json!({})).await;
    assert_eq!(back["id"], q.as_str());
    assert_eq!(back["state"], "idle");
    assert_eq!(core.shutdown().await, 0);
}

/// A quick chat writes cards for ideas that come up (create, update, move) but never
/// works on them: the cards wait in ready or backlog, are not linked to the chat, and
/// `this_session`, `board.focus` and `board.include` are refused.
#[tokio::test(flavor = "multi_thread")]
async fn quick_chat_writes_cards_but_never_takes_them() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    update_settings(&core, &pid, |st| st["default_backend"] = json!("fake")).await;

    let chat = quick_send(
        &core,
        &pid,
        "@driver call {\"tool\":\"board.create\",\"arguments\":{\"title\":\"Dark mode\",\"description\":\"from the chat\"}}\n\
         @driver call {\"tool\":\"board.create\",\"arguments\":{\"title\":\"Mine now\",\"this_session\":true}}",
        json!({}),
    )
    .await;
    let q = s(&chat["id"]).to_string();
    let cards = core.call("card.list", json!({"project_id": pid})).await["cards"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(cards.len(), 1, "this_session is refused before a card exists: {cards:?}");
    let card = &cards[0];
    let cid = s(&card["id"]).to_string();
    assert_eq!(card["title"], "Dark mode");
    assert_eq!(card["state"], "ready");
    assert_eq!(card["author"], "agent");
    assert_eq!(card["sessions"], json!([]), "not linked to the chat: {card}");
    let created = core.events_of(&q, "card_created").await;
    assert_eq!(created.len(), 1, "{created:?}");

    quick_send(
        &core,
        &pid,
        &format!(
            "@driver call {{\"tool\":\"board.update\",\"arguments\":{{\"card_id\":\"{cid}\",\"acceptance\":\"a toggle\"}}}}\n\
             @driver call {{\"tool\":\"board.move\",\"arguments\":{{\"card_id\":\"{cid}\",\"state\":\"backlog\"}}}}\n\
             @driver call {{\"tool\":\"board.focus\",\"arguments\":{{\"card_id\":\"{cid}\"}}}}\n\
             @driver call {{\"tool\":\"board.include\",\"arguments\":{{\"card_id\":\"{cid}\"}}}}"
        ),
        json!({}),
    )
    .await;
    let card = core.card_get(&pid, &cid).await;
    assert_eq!(card["state"], "backlog", "{card}");
    assert_eq!(card["acceptance"], "a toggle", "{card}");
    let chat = core.session(&q).await;
    assert!(chat["card_id"].is_null(), "{chat}");
    assert!(chat.get("also_card_ids").map_or(true, |a| a == &json!([])), "{chat}");

    let text: Vec<String> = core
        .events_of(&q, "assistant_text")
        .await
        .into_iter()
        .filter_map(|d| d["text"].as_str().map(str::to_string))
        .collect();
    let all = text.join("\n");
    assert!(all.contains("a quick chat does not work on cards"), "{all}");
    assert!(all.contains("waits on the board for a task session"), "{all}");
    assert_eq!(core.shutdown().await, 0);
}

const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";

/// Images: `quick.send` and `session.send` take them (an image-only message too), the
/// event log keeps references to blobs stored once, `blob.path` finds the file, the
/// backend gets them, a tool result's image becomes a blob too, and an unsupported or
/// oversized image is refused without a message being recorded.
#[tokio::test(flavor = "multi_thread")]
async fn images_with_messages_and_tool_results() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    update_settings(&core, &pid, |st| st["default_backend"] = json!("fake")).await;

    let png = json!({"media_type": "image/png", "data": PNG_1X1});
    let chat = quick_send(&core, &pid, "what is this?", json!({"images": [png.clone()]})).await;
    let sid = s(&chat["id"]).to_string();
    let users = core.events_of(&sid, "user_message").await;
    assert_eq!(users.len(), 1, "{users:?}");
    let im = &users[0]["images"][0];
    assert_eq!(im["media_type"], "image/png");
    assert_eq!(im["size"], 70);
    assert!(!users[0].to_string().contains(PNG_1X1), "no base64 in the event log");
    let hash = s(&im["sha256"]).to_string();
    let b = core.call("blob.path", json!({"sha256": hash})).await;
    let path = s(&b["path"]).to_string();
    assert!(path.ends_with(&format!("blobs/{hash}.png")), "{path}");
    assert_eq!(std::fs::read(&path).unwrap().len(), 70);
    // The fake backend sees the images as one more line.
    let said: Vec<String> = core
        .events_of(&sid, "assistant_text")
        .await
        .iter()
        .map(|d| d["text"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(said.iter().any(|t| t.contains("[1 image(s)]")), "{said:?}");

    // Image only, on the same chat through session.send.
    core.wait_state(&sid, &["idle"]).await;
    let before = core.turns(&sid).await;
    core.call("session.send", json!({"session_id": sid, "text": "", "images": [png.clone()]}))
        .await;
    wait_until!("the turn to end", {
        (core.turns(&sid).await > before).then_some(())
    });
    core.wait_state(&sid, &["idle"]).await;
    let users = core.events_of(&sid, "user_message").await;
    assert_eq!(users.len(), 2);
    assert_eq!(users[1]["images"][0]["sha256"], json!(hash));
    assert_eq!(users[1]["text"], "");

    // A tool result with an image.
    send(&core, &sid, "@image docs/shot.png").await;
    let results = core.events_of(&sid, "tool_result").await;
    let r = results.iter().find(|r| r["images"].is_array()).expect("a result with images");
    assert_eq!(r["content"], "[image]");
    assert_eq!(r["images"][0]["sha256"], json!(hash), "same bytes, same blob");

    // Refusals change nothing.
    let n = core.events_of(&sid, "user_message").await.len();
    let bmp = json!({"media_type": "image/bmp", "data": PNG_1X1});
    let e = core
        .call_err("session.send", json!({"session_id": sid, "text": "x", "images": [bmp]}))
        .await;
    assert_eq!(e.code, -32602);
    assert!(e.message.contains("unsupported image type"), "{}", e.message);
    let big = json!({"media_type": "image/png", "data": "A".repeat(7 * 1024 * 1024)});
    let e = core
        .call_err("quick.send", json!({"project_id": pid, "text": "x", "images": [big]}))
        .await;
    assert_eq!(e.code, -32602);
    assert!(e.message.contains("too large"), "{}", e.message);
    assert_eq!(core.events_of(&sid, "user_message").await.len(), n);
    let e = core.call_err("blob.path", json!({"sha256": "../../core.token"})).await;
    assert_eq!(e.code, 1004);

    // A new chat may start with images only.
    core.call("quick.new", json!({"project_id": pid})).await;
    let chat = quick_send(&core, &pid, "", json!({"images": [png]})).await;
    let q = s(&chat["id"]).to_string();
    assert_ne!(q, sid);
    assert_eq!(chat["title"], "Image");
    let users = core.events_of(&q, "user_message").await;
    assert_eq!(users[0]["images"][0]["sha256"], json!(hash), "{users:?}");
}
