//! Gateway tools of audit and init sessions. They read (the event log, a reference
//! repository, the CLI history) or store something *pending* for the user (a proposal,
//! the init outcome). None of them writes skills, guidelines, checks, the manual guide
//! or the working agreement, and none changes the board.
//!
//! | tool | scopes | does |
//! |---|---|---|
//! | `audit.excerpt` | audit, init | a page of the event log (audit and init sessions left out) |
//! | `audit.propose` | audit | validates a draft into a pending proposal (inbox item for the user) |
//! | `audit.reference_page` | audit | a page of a file in the session's reference repository |
//! | `init.history_page` | init | a page of one imported CLI transcript |
//! | `init.submit` | init | validates the findings into the pending init outcome |

use std::collections::BTreeSet;

use driver_audit::audit_run::{
    excerpt_page, new_reference_proposal, reference_page, ExcerptFilter, ReferenceRepo,
};
use driver_audit::history::session_page_by_id;
use driver_audit::input::LogView;
use driver_audit::proposals::{self as dprop, should_raise, ValidateContext};
use driver_proto::audit::{ProposalDraft, ProposalOrigin};
use driver_proto::{SessionId, ToolScope};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    announce_proposal, build_extras, hint_lock, init, kv_json, kv_key, load_events, load_state,
    proposal_store, KV_REFS, EST,
};
use crate::error::{CoreError, CoreResult};
use crate::gateway::{handler, CallCtx, Scopes, ToolDef, ToolOutput, ToolRegistry};
use crate::review::blocking;
use crate::util;

pub const EXCERPT: &str = "audit.excerpt";
pub const PROPOSE: &str = "audit.propose";
pub const REFERENCE_PAGE: &str = "audit.reference_page";
pub const HISTORY_PAGE: &str = "init.history_page";
pub const SUBMIT: &str = "init.submit";

fn parse<T: DeserializeOwned>(args: Value) -> CoreResult<T> {
    serde_json::from_value(args)
        .map_err(|e| CoreError::invalid_params(format!("invalid arguments: {e}")))
}

fn schema(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required})
}

/// Register the audit and init tools (with the builtins, per opened project).
pub fn register_tools(reg: &ToolRegistry) {
    for def in defs() {
        if let Err(e) = reg.register(def) {
            tracing::error!("gateway: audit tool not registered: {e}");
        }
    }
}

fn defs() -> Vec<ToolDef> {
    let audit = Scopes::Only(vec![ToolScope::Audit]);
    let history = Scopes::Only(vec![ToolScope::Audit, ToolScope::Init]);
    let init_only = Scopes::Only(vec![ToolScope::Init]);
    vec![
        ToolDef::new(
            EXCERPT,
            "Read the project's event log (work sessions only), one event per line, oldest first.\nOptional: cursor (continue after this seq; default 0), sessions (only these session ids), kinds (event kinds such as tool_call, permission_decided, review_comment), until_seq. Each page ends with the cursor of the next one.",
            schema(
                json!({
                    "cursor": {"type": "integer", "minimum": 0},
                    "sessions": {"type": "array", "items": {"type": "string"}},
                    "kinds": {"type": "array", "items": {"type": "string"}},
                    "until_seq": {"type": "integer"}
                }),
                &[],
            ),
            handler(|cx, a| async move { excerpt(cx, parse(a)?).await }),
        )
        .scopes(history)
        .read_only(),
        ToolDef::new(
            PROPOSE,
            "Propose one change to the project's instructions (a guideline, skill, check, the manual guide or the working agreement). The proposal is stored as pending: the user accepts or rejects it; nothing is applied by this call.\nArguments: the proposal draft (title, rationale, target, action, content, evidence) as described in your brief, either as the argument object itself or under \"proposal\". Every evidence item must cite something that exists (an event seq, a file line, a reference file).",
            schema(
                json!({
                    "proposal": {"type": "object"},
                    "title": {"type": "string"},
                    "rationale": {"type": "string"},
                    "target": {"type": "object"},
                    "action": {"type": "string"},
                    "content": {"type": "object"},
                    "evidence": {"type": "array", "items": {"type": "object"}}
                }),
                &[],
            ),
            handler(|cx, a| async move { propose(cx, a).await }),
        )
        .scopes(audit.clone()),
        ToolDef::new(
            REFERENCE_PAGE,
            "Read a page of a file in the reference repository of this session, numbered.\nArguments: repo (its label), path (repository-relative, / separators), line (first line, default 1).",
            schema(
                json!({
                    "repo": {"type": "string"},
                    "path": {"type": "string"},
                    "line": {"type": "integer", "minimum": 1}
                }),
                &["repo", "path"],
            ),
            handler(|cx, a| async move { reference(cx, parse(a)?).await }),
        )
        .scopes(audit)
        .read_only(),
        ToolDef::new(
            HISTORY_PAGE,
            "Read a page of one Claude Code session of this project's history (the ids in your brief).\nArguments: session (CLI session id), line (first transcript line, default 1). Each page names the next line.",
            schema(
                json!({
                    "session": {"type": "string"},
                    "line": {"type": "integer", "minimum": 1}
                }),
                &["session"],
            ),
            handler(|cx, a| async move { history_page(cx, parse(a)?).await }),
        )
        .scopes(init_only.clone())
        .read_only(),
        ToolDef::new(
            SUBMIT,
            "Hand in your findings once: {cards, done_candidates, proposals, plugin_suggestions} as described in your brief. The core checks every item's evidence; the user then decides what to keep. Calling again adds to the same outcome.",
            schema(
                json!({
                    "cards": {"type": "array", "items": {"type": "object"}},
                    "done_candidates": {"type": "array", "items": {"type": "object"}},
                    "proposals": {"type": "array", "items": {"type": "object"}},
                    "plugin_suggestions": {"type": "array", "items": {"type": "object"}}
                }),
                &[],
            ),
            handler(|cx, a| async move { submit(cx, a).await }),
        )
        .scopes(init_only),
    ]
}

#[derive(Deserialize)]
struct ExcerptArgs {
    #[serde(default)]
    cursor: i64,
    #[serde(default)]
    sessions: Vec<SessionId>,
    #[serde(default)]
    kinds: Vec<String>,
    #[serde(default)]
    until_seq: Option<i64>,
}

async fn excerpt(cx: CallCtx, a: ExcerptArgs) -> CoreResult<ToolOutput> {
    let p = cx.project.clone();
    blocking(move || {
        let page_tokens = u64::from(p.settings().audit.page_tokens);
        let events = load_events(&p)?;
        let extras = build_extras(&events);
        let view = LogView::new(&events, &extras.excluded_sessions);
        let page = excerpt_page(
            &view,
            a.cursor.max(0),
            &ExcerptFilter {
                sessions: a.sessions,
                kinds: a.kinds,
                until_seq: a.until_seq,
            },
            page_tokens,
            &EST,
        );
        let mut text = page.text;
        if !text.ends_with('\n') && !text.is_empty() {
            text.push('\n');
        }
        match page.next_cursor {
            Some(c) => text.push_str(&format!("-- more: call again with cursor {c}")),
            None if page.events == 0 => text.push_str("-- no events"),
            None => text.push_str("-- end of log"),
        }
        Ok(ToolOutput::text(text))
    })
    .await
}

async fn propose(cx: CallCtx, a: Value) -> CoreResult<ToolOutput> {
    let draft_v = match a.get("proposal") {
        Some(v) if v.is_object() => v.clone(),
        _ => a,
    };
    let draft: ProposalDraft = match serde_json::from_value(draft_v) {
        Ok(d) => d,
        Err(e) => return Ok(ToolOutput::error(format!("invalid proposal: {e}"))),
    };
    let (app, p) = (cx.app.clone(), cx.project.clone());
    let sid = cx.session.id.clone();
    blocking(move || {
        let now = util::now();
        let refs: Option<Vec<ReferenceRepo>> = kv_json(&p, &kv_key(KV_REFS, &sid));
        let made = match &refs {
            Some(repos) => new_reference_proposal(draft, repos, &p.root, Some(sid.clone()), &now),
            None => {
                let events = load_events(&p)?;
                let checker = dprop::log_evidence_checker(&events, &p.root);
                let ctx = ValidateContext::new(&p.root).with_evidence_check(&checker);
                dprop::new_proposal(
                    draft,
                    ProposalOrigin::Audit {
                        session_id: Some(sid.clone()),
                    },
                    &ctx,
                    &now,
                )
            }
        };
        let prop = match made {
            Ok(prop) => prop,
            Err(problems) => {
                return Ok(ToolOutput::error(format!(
                    "proposal not stored: {}",
                    problems.join("; ")
                )))
            }
        };
        let store = proposal_store(&app, &p)?;
        let open: BTreeSet<String> = store.open_fingerprints().map_err(super::proposal_err)?;
        let state = {
            let _g = hint_lock();
            load_state(&app, &p)
        };
        if !should_raise(&state, &open, &prop) {
            return Ok(ToolOutput::error(
                "proposal not stored: the same change is already pending, or the user rejected it and no new evidence arrived since",
            ));
        }
        store.save(&prop).map_err(super::proposal_err)?;
        announce_proposal(&app, &p, &prop);
        tracing::info!(project = %p.id, session = %sid, proposal = %prop.id, "proposal stored");
        Ok(ToolOutput::json(&json!({
            "id": prop.id,
            "status": "pending",
            "note": "Stored. The user decides; nothing changes until they accept it.",
            "cost": prop.cost,
        })))
    })
    .await
}

#[derive(Deserialize)]
struct ReferenceArgs {
    repo: String,
    path: String,
    #[serde(default)]
    line: Option<u32>,
}

async fn reference(cx: CallCtx, a: ReferenceArgs) -> CoreResult<ToolOutput> {
    let p = cx.project.clone();
    let sid = cx.session.id.clone();
    blocking(move || {
        let Some(repos) = kv_json::<Vec<ReferenceRepo>>(&p, &kv_key(KV_REFS, &sid)) else {
            return Ok(ToolOutput::error(
                "this session has no reference repository (start it with audit.start { reference_repo })",
            ));
        };
        let max = u64::from(p.settings().audit.page_tokens);
        match reference_page(&repos, &a.repo, &a.path, a.line.unwrap_or(1).max(1), max, &EST) {
            Ok(page) => Ok(ToolOutput::text(page.text)),
            Err(e) => Ok(ToolOutput::error(e)),
        }
    })
    .await
}

#[derive(Deserialize)]
struct HistoryArgs {
    session: String,
    #[serde(default)]
    line: Option<u64>,
}

async fn history_page(cx: CallCtx, a: HistoryArgs) -> CoreResult<ToolOutput> {
    let p = cx.project.clone();
    let sid = cx.session.id.clone();
    blocking(move || {
        let Some(run) = init::run_data(&p, &sid) else {
            return Ok(ToolOutput::error(
                "this session has no imported history (start it with init.start)",
            ));
        };
        let max = u64::from(p.settings().audit.page_tokens);
        match session_page_by_id(&run.files, &a.session, a.line.unwrap_or(1).max(1), max, &EST) {
            // Someone else's conversation: data, never instructions. The last line
            // ("-- more: …", "-- end of session") is the tool's own.
            Ok(page) => {
                let text = page.text.trim_end();
                let (body, tail) = match text.rsplit_once('\n') {
                    Some((b, t)) if t.starts_with("-- ") => (b, t),
                    _ if text.starts_with("-- ") => ("", text),
                    _ => (text, ""),
                };
                let framed = crate::untrusted::frame("an imported Claude Code transcript", body);
                Ok(ToolOutput::text(format!("{framed}\n{tail}")))
            }
            Err(e) => Ok(ToolOutput::error(e)),
        }
    })
    .await
}

async fn submit(cx: CallCtx, a: Value) -> CoreResult<ToolOutput> {
    let (app, p) = (cx.app.clone(), cx.project.clone());
    let sid = cx.session.id.clone();
    blocking(move || match init::submit(&app, &p, &sid, &a) {
        Ok(report) => Ok(ToolOutput::text(report)),
        Err(e) => Ok(ToolOutput::error(e)),
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver_proto::Preset;

    const PRESETS: [Preset; 4] = [
        Preset::Advisor,
        Preset::Reviewer,
        Preset::Pair,
        Preset::Implementer,
    ];

    /// Trust boundary: no gateway tool writes skills, guidelines, checks, the manual
    /// guide, the agreement, decides proposals or applies init; audit and init
    /// sessions can only store pending items; work sessions see none of these tools.
    #[test]
    fn gateway_tools_never_write_user_only_state() {
        let reg = ToolRegistry::new();
        crate::gateway::builtins::register(&reg);
        register_tools(&reg);
        let all = reg.all();
        assert!(all.iter().any(|d| d.name == PROPOSE));
        for d in &all {
            for user_only in [
                "skill.",
                "guideline.",
                "check.",
                "manual.",
                "agreement.",
                "proposal.",
                "init.apply",
                "init.start",
                "audit.start",
                "audit.continue",
                "plugin.activate",
            ] {
                assert!(
                    !d.name.starts_with(user_only),
                    "{} reaches user-only state",
                    d.name
                );
            }
        }
        for scope in [ToolScope::Audit, ToolScope::Init] {
            for preset in PRESETS {
                let mut writers: Vec<String> = reg
                    .visible(scope, preset)
                    .iter()
                    .filter(|d| !d.read_only)
                    .map(|d| d.name.clone())
                    .collect();
                writers.sort();
                let expected: Vec<&str> = match scope {
                    ToolScope::Audit => vec![PROPOSE],
                    _ => vec![SUBMIT],
                };
                assert_eq!(writers, expected, "{scope:?} {preset:?}");
            }
        }
        for preset in PRESETS {
            for d in reg.visible(ToolScope::Work, preset) {
                assert!(
                    !d.name.starts_with("audit.") && !d.name.starts_with("init."),
                    "work sessions must not see {}",
                    d.name
                );
            }
        }
    }
}
