//! Integration tests of questions to the user (`AskUserQuestion`, plan approval): a core
//! on a test socket with the scripted `fake` backend. `@ask <json>` makes an
//! `AskUserQuestion` call and `@plan <text>` an `ExitPlanMode` call; both go through
//! the real `driver-core mcp-bridge` like any permission prompt.

#[macro_use]
mod common;

use common::*;
use serde_json::{json, Value};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

/// A one-question, two-option `@ask` line.
fn colour_ask() -> String {
    let input = json!({"questions": [{
        "question": "Which colour?",
        "header": "Colour",
        "multiSelect": false,
        "options": [
            {"label": "Red", "description": "warm"},
            {"label": "Blue", "description": "cool"}
        ]
    }]});
    format!("@ask {input}")
}

async fn questions(core: &Core, pid: &str, include_resolved: bool) -> Vec<Value> {
    let r = core
        .call(
            "question.list",
            json!({"project_id": pid, "include_resolved": include_resolved}),
        )
        .await;
    r["questions"].as_array().unwrap().clone()
}

/// Wait until exactly `n` questions are pending in the project.
async fn wait_questions(core: &Core, pid: &str, n: usize) -> Vec<Value> {
    wait_until!(format!("{n} pending question(s)"), {
        let v = questions(core, pid, false).await;
        (v.len() == n).then_some(v)
    })
}

async fn add_agreement_rule(core: &Core, pid: &str, rule: Value) {
    let mut a = core.call("agreement.get", json!({"project_id": pid})).await["agreement"].clone();
    if !a["rules"].is_array() {
        a["rules"] = json!([]);
    }
    a["rules"].as_array_mut().unwrap().push(rule);
    core.call("agreement.set", json!({"project_id": pid, "agreement": a}))
        .await;
}

/// asked → pending (`waiting_answer`, inbox item, notification, not a permission) →
/// answered → the agent receives the answers keyed by question text; the transcript
/// records both ends; a settled question cannot be answered again.
#[tokio::test(flavor = "multi_thread")]
async fn question_round_trip_reaches_the_agent() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = s(&core.start(&pid, None, &colour_ask()).await["id"]).to_string();

    let q = wait_questions(&core, &pid, 1).await.remove(0);
    assert_eq!(q["session_id"], sid.as_str());
    assert_eq!(q["kind"], "ask");
    assert_eq!(q["tool_name"], "AskUserQuestion");
    assert_eq!(q["state"], "pending");
    assert_eq!(q["questions"][0]["question"], "Which colour?");
    assert_eq!(q["questions"][0]["header"], "Colour");
    assert_eq!(q["questions"][0]["multi_select"], false);
    assert_eq!(
        q["questions"][0]["options"],
        json!([{"label": "Red", "description": "warm"}, {"label": "Blue", "description": "cool"}])
    );
    let st = core.session(&sid).await;
    assert_eq!(st["state"], "waiting_answer", "{st}");
    assert!(
        core.pending_permissions(&pid).await.is_empty(),
        "a question is not a permission request"
    );
    assert!(core.saw_notification("question.requested"));
    let item = core
        .inbox(&pid)
        .await
        .into_iter()
        .find(|i| i["kind"] == "question")
        .expect("inbox item");
    assert_eq!(item["question"]["id"], q["id"]);
    assert_eq!(item["session_id"], sid.as_str());
    assert_eq!(item["title"], "Which colour?");
    let snap = core
        .call("project.snapshot", json!({"project_id": pid}))
        .await;
    assert_eq!(snap["questions"][0]["id"], q["id"], "{snap}");

    // Invalid answers are refused and leave the question open.
    for bad in [
        json!([{"selected": ["Green"]}]),
        json!([{"selected": ["Red", "Blue"]}]),
        json!([{"selected": [], "other": "  "}]),
        json!([]),
    ] {
        let e = core
            .call_err(
                "question.answer",
                json!({"request_id": q["id"], "answers": bad}),
            )
            .await;
        assert_eq!(e.code, -32602, "{bad}: {}", e.message);
    }
    assert_eq!(core.session(&sid).await["state"], "waiting_answer");

    let ans = core
        .call(
            "question.answer",
            json!({"request_id": q["id"], "answers": [{"selected": ["Blue"]}]}),
        )
        .await;
    assert_eq!(ans["state"], "answered", "{ans}");
    assert_eq!(ans["answers"], json!([{"selected": ["Blue"]}]), "{ans}");
    let text = core
        .wait_text(&sid, "ask: Your questions have been answered")
        .await;
    assert!(text.contains("\"Which colour?\"=\"Blue\""), "{text}");
    core.wait_state(&sid, &["idle"]).await;
    assert!(core.saw_notification("question.resolved"));
    assert!(questions(&core, &pid, false).await.is_empty());
    let all = questions(&core, &pid, true).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0]["state"], "answered");
    assert!(
        !core.inbox(&pid).await.iter().any(|i| i["kind"] == "question"),
        "inbox item resolved"
    );

    // The transcript shows the question and the answer; the tool call went to the bridge.
    let asked = core.events_of(&sid, "question_asked").await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0]["request_id"], q["id"]);
    assert_eq!(asked[0]["questions"][0]["question"], "Which colour?");
    let resolved = core.events_of(&sid, "question_resolved").await;
    assert_eq!(resolved.len(), 1, "{resolved:?}");
    assert_eq!(resolved[0]["state"], "answered");
    assert_eq!(resolved[0]["answers"][0]["selected"], json!(["Blue"]));
    assert!(core.events_of(&sid, "permission_decided").await.is_empty());
    let changes = core.events_of(&sid, "session_state_changed").await;
    assert!(
        changes.iter().any(|c| c["to"] == "waiting_answer"),
        "{changes:?}"
    );

    let e = core
        .call_err(
            "question.answer",
            json!({"request_id": q["id"], "answers": [{"selected": ["Red"]}]}),
        )
        .await;
    assert_eq!(e.code, 1020, "a settled question cannot be answered again");

    // Several questions, multi-select and free text in one call.
    let input = json!({"questions": [
        {"question": "Which colour?", "header": "Colour", "options": ["Red", "Blue"]},
        {"question": "Which sizes?", "header": "Size", "multiSelect": true,
         "options": [{"label": "S", "description": "small"}, {"label": "M", "description": "medium"}, {"label": "L", "description": "large"}]}
    ]});
    core.call(
        "session.send",
        json!({"session_id": sid, "text": format!("@ask {input}")}),
    )
    .await;
    let q = wait_questions(&core, &pid, 1).await.remove(0);
    assert_eq!(q["questions"][1]["multi_select"], true);
    assert_eq!(q["questions"][0]["options"][0]["label"], "Red");
    core.call(
        "question.answer",
        json!({"request_id": q["id"], "answers": [
            {"selected": [], "other": "Green, please"},
            {"selected": ["S", "L"], "other": "and XL"}
        ]}),
    )
    .await;
    let text = core.wait_text(&sid, "\"Which sizes?\"").await;
    assert!(text.contains("\"Which colour?\"=\"Green, please\""), "{text}");
    assert!(text.contains("\"Which sizes?\"=\"S, L, and XL\""), "{text}");
    core.wait_state(&sid, &["idle"]).await;
    assert_eq!(core.shutdown().await, 0);
}

/// Skipping (`question.answer` with `skip`, or dismissing the inbox item) tells the
/// agent clearly that the user declined to answer.
#[tokio::test(flavor = "multi_thread")]
async fn skipped_question_tells_the_agent() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = s(&core.start(&pid, None, &colour_ask()).await["id"]).to_string();
    let q = wait_questions(&core, &pid, 1).await.remove(0);
    let ans = core
        .call(
            "question.answer",
            json!({"request_id": q["id"], "skip": true, "message": "pick yourself"}),
        )
        .await;
    assert_eq!(ans["state"], "skipped", "{ans}");
    let text = core.wait_text(&sid, "ask failed:").await;
    assert!(text.contains("The user declined to answer."), "{text}");
    assert!(text.contains("The user's note: pick yourself"), "{text}");
    core.wait_state(&sid, &["idle"]).await;
    let resolved = core.events_of(&sid, "question_resolved").await;
    assert_eq!(resolved[0]["state"], "skipped", "{resolved:?}");
    assert_eq!(resolved[0]["message"], "pick yourself", "{resolved:?}");

    // From the inbox: dismiss skips.
    core.call(
        "session.send",
        json!({"session_id": sid, "text": colour_ask()}),
    )
    .await;
    let q = wait_questions(&core, &pid, 1).await.remove(0);
    let item = core
        .inbox(&pid)
        .await
        .into_iter()
        .find(|i| i["kind"] == "question" && i["question"]["id"] == q["id"])
        .expect("inbox item");
    assert_eq!(item["actions"], json!(["dismiss"]));
    let done = core
        .call(
            "inbox.resolve",
            json!({"item_id": item["id"], "action": "dismiss"}),
        )
        .await;
    assert_eq!(done["state"], "resolved", "{done}");
    wait_until!("the second skip to reach the agent", {
        let n = core
            .events_of(&sid, "assistant_text")
            .await
            .iter()
            .filter(|t| s(&t["text"]).contains("The user declined to answer."))
            .count();
        (n == 2).then_some(())
    });
    let all = questions(&core, &pid, true).await;
    assert_eq!(all[1]["state"], "skipped", "{all:?}");
    core.wait_state(&sid, &["idle"]).await;
    assert_eq!(core.shutdown().await, 0);
}

/// Questions are never answered by a rule: not by an agreement allow rule, not by a
/// session "always allow" rule, not by the classifier option.
#[tokio::test(flavor = "multi_thread")]
async fn questions_are_never_auto_allowed() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let project = core.open_project(&f).await;
    let pid = s(&project["id"]).to_string();
    let mut settings = project["settings"].clone();
    settings["permission_classifier"] = json!(true);
    core.call(
        "project.update_settings",
        json!({"project_id": pid, "settings": settings}),
    )
    .await;
    for tool in ["AskUserQuestion", "ExitPlanMode"] {
        add_agreement_rule(&core, &pid, json!({"action": "allow", "tool": tool})).await;
    }

    // A shell command that mentions `.driver` is asked even with the classifier; allow
    // it "for the session" with a rule that would cover the question tool if it were a
    // permission.
    let sess = core.start(&pid, None, "@bash echo .driver").await;
    let sid = s(&sess["id"]).to_string();
    assert_eq!(sess["permission_classifier"], true, "{sess}");
    let req = core.wait_pending(&pid, 1).await.remove(0);
    let ans = core
        .call(
            "permission.answer",
            json!({"request_id": req["id"], "behavior": "allow", "always_allow": true,
                   "rule": {"action": "allow", "tool": "AskUserQuestion"}}),
        )
        .await;
    assert_eq!(ans["decision"]["rule"]["tool"], "AskUserQuestion", "{ans}");
    core.wait_state(&sid, &["idle"]).await;

    core.call(
        "session.send",
        json!({"session_id": sid, "text": colour_ask()}),
    )
    .await;
    let q = wait_questions(&core, &pid, 1).await.remove(0);
    assert_eq!(core.session(&sid).await["state"], "waiting_answer");
    // Still waiting a moment later: nothing answered it.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(questions(&core, &pid, false).await.len(), 1);
    assert!(core.events_of(&sid, "question_resolved").await.is_empty());
    core.call(
        "question.answer",
        json!({"request_id": q["id"], "answers": [{"selected": ["Red"]}]}),
    )
    .await;
    core.wait_text(&sid, "\"Which colour?\"=\"Red\"").await;
    core.wait_state(&sid, &["idle"]).await;

    // Plan approval: the same.
    core.call(
        "session.send",
        json!({"session_id": sid, "text": "@plan 1. write b.txt"}),
    )
    .await;
    let q = wait_questions(&core, &pid, 1).await.remove(0);
    assert_eq!(q["kind"], "plan");
    let results = core.events_of(&sid, "tool_result").await;
    assert!(
        !results
            .iter()
            .any(|r| r["permission"] == "accept/classifier"),
        "{results:?}"
    );
    core.call(
        "question.answer",
        json!({"request_id": q["id"], "skip": true}),
    )
    .await;
    core.wait_text(&sid, "plan not approved").await;
    core.wait_state(&sid, &["idle"]).await;
    assert_eq!(core.shutdown().await, 0);
}

/// Plan approval (`ExitPlanMode`): approve lets the agent go on; "Keep planning" with a
/// note denies with the feedback.
#[tokio::test(flavor = "multi_thread")]
async fn plan_approval_approve_and_keep_planning() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = s(&core
        .start(&pid, None, "@plan 1. Add a.txt\\n2. Test it")
        .await["id"])
    .to_string();
    let q = wait_questions(&core, &pid, 1).await.remove(0);
    assert_eq!(q["kind"], "plan");
    assert_eq!(q["tool_name"], "ExitPlanMode");
    assert_eq!(q["plan"], "1. Add a.txt\n2. Test it");
    assert_eq!(q["questions"][0]["options"][0]["label"], "Approve");
    assert_eq!(q["questions"][0]["options"][1]["label"], "Keep planning");
    assert_eq!(core.session(&sid).await["state"], "waiting_answer");
    let item = core
        .inbox(&pid)
        .await
        .into_iter()
        .find(|i| i["kind"] == "question")
        .unwrap();
    assert_eq!(item["title"], "Approve the plan?");
    let e = core
        .call_err(
            "question.answer",
            json!({"request_id": q["id"], "answers": [{"selected": ["Approve"], "other": "but faster"}]}),
        )
        .await;
    assert_eq!(e.code, -32602, "{}", e.message);
    core.call(
        "question.answer",
        json!({"request_id": q["id"], "answers": [{"selected": ["Approve"]}]}),
    )
    .await;
    core.wait_text(&sid, "plan approved: User has approved exiting plan mode")
        .await;
    core.wait_state(&sid, &["idle"]).await;
    let asked = core.events_of(&sid, "question_asked").await;
    assert_eq!(asked[0]["plan"], "1. Add a.txt\n2. Test it", "{asked:?}");

    core.call(
        "session.send",
        json!({"session_id": sid, "text": "@plan 1. Rewrite everything"}),
    )
    .await;
    let q = wait_questions(&core, &pid, 1).await.remove(0);
    core.call(
        "question.answer",
        json!({"request_id": q["id"], "answers": [{"selected": ["Keep planning"], "other": "smaller steps"}]}),
    )
    .await;
    let text = core.wait_text(&sid, "plan not approved").await;
    assert!(text.contains("did not approve the plan"), "{text}");
    assert!(text.contains("Their feedback: smaller steps"), "{text}");
    core.wait_state(&sid, &["idle"]).await;
    assert_eq!(core.shutdown().await, 0);
}

/// Every preset can ask: advisor, reviewer, pair and implementer.
#[tokio::test(flavor = "multi_thread")]
async fn every_preset_can_ask() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    for preset in ["advisor", "reviewer", "pair", "implementer"] {
        let sess = core
            .call(
                "session.start",
                json!({"project_id": pid, "backend": "fake", "preset": preset, "prompt": colour_ask()}),
            )
            .await;
        let sid = s(&sess["id"]).to_string();
        let q = wait_questions(&core, &pid, 1).await.remove(0);
        assert_eq!(q["session_id"], sid.as_str(), "{preset}");
        assert_eq!(core.session(&sid).await["state"], "waiting_answer", "{preset}");
        core.call(
            "question.answer",
            json!({"request_id": q["id"], "answers": [{"selected": ["Red"]}]}),
        )
        .await;
        core.wait_text(&sid, "\"Which colour?\"=\"Red\"").await;
        core.wait_state(&sid, &["idle"]).await;
        core.stop(&sid).await;
    }
    assert_eq!(core.shutdown().await, 0);
}

/// A message sent while a question is open is queued by the backend and does not hide
/// the wait: the session stays `waiting_answer` until the question is answered, and the
/// message runs after that.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_while_asking_keeps_waiting_answer() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = s(&core.start(&pid, None, &colour_ask()).await["id"]).to_string();
    let q = wait_questions(&core, &pid, 1).await.remove(0);
    assert_eq!(core.session(&sid).await["state"], "waiting_answer");
    let sess = core
        .call("session.send", json!({"session_id": sid, "text": "also hurry"}))
        .await;
    assert_eq!(sess["state"], "waiting_answer", "{sess}");
    assert_eq!(core.session(&sid).await["state"], "waiting_answer");
    core.call(
        "question.answer",
        json!({"request_id": q["id"], "answers": [{"selected": ["Red"]}]}),
    )
    .await;
    core.wait_text(&sid, "\"Which colour?\"=\"Red\"").await;
    core.wait_text(&sid, "ack: also hurry").await;
    core.wait_state(&sid, &["idle"]).await;
    assert_eq!(core.shutdown().await, 0);
}

/// An interrupt withdraws the open question: the agent is told, the inbox item goes,
/// the question cannot be answered any more. A permission request that arrives while a
/// question is open keeps the session in `waiting_answer`.
#[tokio::test(flavor = "multi_thread")]
async fn interrupt_withdraws_the_question() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = s(&core.start(&pid, None, &colour_ask()).await["id"]).to_string();
    let q = wait_questions(&core, &pid, 1).await.remove(0);
    core.call("session.interrupt", json!({"session_id": sid}))
        .await;
    wait_until!("the question to be withdrawn", {
        questions(&core, &pid, false).await.is_empty().then_some(())
    });
    let all = questions(&core, &pid, true).await;
    assert_eq!(all[0]["state"], "cancelled", "{all:?}");
    assert!(
        s(&all[0]["message"]).contains("interrupted") || s(&all[0]["message"]).contains("withdrawn"),
        "{all:?}"
    );
    assert!(!core.inbox(&pid).await.iter().any(|i| i["kind"] == "question"));
    core.wait_state(&sid, &["idle", "interrupted"]).await;
    let e = core
        .call_err(
            "question.answer",
            json!({"request_id": q["id"], "answers": [{"selected": ["Red"]}]}),
        )
        .await;
    assert_eq!(e.code, 1020);
    assert_eq!(core.shutdown().await, 0);
}

/// A question open while the core stops is withdrawn; after the restart the session is
/// interrupted, and `session.resume` sends a continue prompt that says the question
/// was never answered.
#[tokio::test(flavor = "multi_thread")]
async fn core_restart_withdraws_and_resume_says_so() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sid = s(&core.start(&pid, None, &colour_ask()).await["id"]).to_string();
    wait_questions(&core, &pid, 1).await;
    assert_eq!(core.shutdown().await, 0);

    let core = start_core(&f).await;
    let all = questions(&core, &pid, true).await;
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0]["state"], "cancelled", "{all:?}");
    assert!(s(&all[0]["message"]).contains("stopping"), "{all:?}");
    assert!(!core.inbox(&pid).await.iter().any(|i| i["kind"] == "question"));
    let st = core.session(&sid).await;
    assert_eq!(st["state"], "interrupted", "{st}");
    core.call("session.resume", json!({"session_id": sid})).await;
    core.wait_state(&sid, &["idle"]).await;
    let msgs = core.events_of(&sid, "user_message").await;
    let last = msgs.last().unwrap();
    assert_eq!(last["origin"], "core", "{msgs:?}");
    let t = s(&last["text"]);
    assert!(t.starts_with("Continue where you left off"), "{t}");
    assert!(t.contains("(Which colour?) was never answered"), "{t}");
    assert_eq!(core.shutdown().await, 0);
}
