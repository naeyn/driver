//! Integration tests of review guides (`review.guide`, `review.write_guide`) with the
//! fake backend, whose one-off answers are built from the diff in the prompt.

#[macro_use]
mod common;

use common::*;
use serde_json::{json, Value};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

/// Write the guide and wait until it is done; returns `review.guide`.
async fn write(core: &Core, cs: &str) -> Value {
    let r = core.call("review.write_guide", json!({"changeset_id": cs})).await;
    assert_eq!(r["writing"], true, "{r}");
    wait_until!("the guide", {
        let g = core.call("review.guide", json!({"changeset_id": cs})).await;
        (g["writing"] == false).then_some(g)
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn guides_are_written_kept_and_go_stale() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sess = core.start(&pid, None, "@write src/a.txt alpha\n@write b.txt GUIDE_ONCE").await;
    let sid = s(&sess["id"]).to_string();
    core.wait_state(&sid, &["idle"]).await;
    core.stop(&sid).await;
    let cs = core.wait_changeset(&pid, &sid, "queued", |c| c["state"] == "queued").await;
    let cs = s(&cs["id"]).to_string();

    let none = core.call("review.guide", json!({"changeset_id": cs})).await;
    assert!(none["guide"].is_null() && none["stale"] == false && none["writing"] == false, "{none}");

    // The first answer is not JSON (GUIDE_ONCE): asked again once, then read.
    let g = write(&core, &cs).await;
    assert!(g["error"].is_null(), "{g}");
    let guide = &g["guide"];
    let paths: Vec<&str> = guide["stops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|st| s(&st["excerpts"][0]["path"]))
        .collect();
    assert!(paths.contains(&"src/a.txt") && paths.contains(&"b.txt"), "{guide}");
    assert_eq!(guide["questions"][0], "Is this tested?");
    assert_eq!(guide["stops"][0]["attention"], "none");
    assert_eq!(guide["revision"], 1);
    assert!(guide["cost_usd"].as_f64().unwrap() > 0.0);
    assert_eq!(g["stale"], false);

    // A user edit bumps the revision: the guide is stale until it is rewritten.
    core.call(
        "review.edit",
        json!({"changeset_id": cs, "path": "src/a.txt", "content": "beta\n"}),
    )
    .await;
    let g = core.call("review.guide", json!({"changeset_id": cs})).await;
    assert_eq!(g["stale"], true, "{g}");
    let g = write(&core, &cs).await;
    assert_eq!(g["stale"], false, "{g}");
    assert_eq!(g["guide"]["revision"], 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_guide_is_tried_twice_then_fails() {
    let f = Fixture::new();
    let core = start_core(&f).await;
    let pid = s(&core.open_project(&f).await["id"]).to_string();
    let sess = core.start(&pid, None, "@write a.txt GUIDE_GARBAGE").await;
    let sid = s(&sess["id"]).to_string();
    core.wait_state(&sid, &["idle"]).await;
    core.stop(&sid).await;
    let cs = core.wait_changeset(&pid, &sid, "queued", |c| c["state"] == "queued").await;
    let cs = s(&cs["id"]).to_string();
    let g = write(&core, &cs).await;
    assert!(g["guide"].is_null(), "{g}");
    let err = s(&g["error"]);
    assert!(err.contains("could not be read") && err.contains("no JSON"), "{err}");
    // The error is kept until the guide is written again; starting a rewrite clears it.
    let r = core.call("review.write_guide", json!({"changeset_id": cs})).await;
    assert!(r["error"].is_null(), "{r}");
}
