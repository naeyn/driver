//! Init mode: learn from the project's Claude Code history (`~/.claude/projects/`).
//!
//! `init.preview` lists the transcripts without a model call. `init.start` digests
//! them, writes the init brief and starts a read-only (advisor) session with tool scope
//! `init`; the session reads transcripts with `init.history_page` and hands in its
//! findings once with `init.submit`. The core validates them (every item must cite
//! evidence that exists) into a pending outcome; nothing is created until the user
//! applies it (`init.apply`). Skill proposals go through the normal proposal inbox.
//!
//! The run-once marker (`<appdata>/projects/<id>/init-state.json`) records which transcripts
//! were imported, so a later run reads only new or grown ones.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use driver_audit::history::{aggregate, claude_config_dir, TranscriptFile};
use driver_audit::init::{
    import_history, init_brief, merge_outcomes, outcome_report, parse_init_output,
    plugin_suggestion_to_card, validate_init_output, InitBriefInput, InitContext, InitMarker,
    InitTools, DEFAULT_INIT_BRIEF_TOKENS,
};
use driver_audit::proposals::{self as dprop, should_raise};
use driver_audit::skills::{list_skills, SKILLS_DIR};
use driver_proto::audit::{CardSuggestion, InitOutcome, InitRejection, SuggestedCardState};
use driver_proto::methods::{
    CliSessionInfo, InitApplyParams, InitApplyResult, InitOutcomeResult, InitPreviewParams,
    InitPreviewResult, InitStartParams, InitState, InitStatusInfo, ProjectRef,
    SessionStartParams,
};
use driver_proto::notifications::{InitUpdated, InitUpdatedParams};
use driver_proto::{
    Author, Card, CardState, EventData, InboxAction, InboxKind, MessageOrigin, Preset, Session,
    SessionId, SessionStartExtra, ToolScope,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    announce_proposal, finished_work_sessions, init_gate, kv_json, kv_key, load_events,
    load_state, proposal_err, proposal_store, EST,
};
use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::inbox;
use crate::review::blocking;
use crate::sessions::{self, StartOpts};
use crate::util;

/// Project kv (`.<sid>`): the transcripts an init session may read.
pub(crate) const KV_RUN: &str = "init.run";
/// Project kv: the last validated outcome ([`InitOutcomeResult`]).
const KV_OUTCOME: &str = "init.outcome";
/// Overrides where the Claude Code history is read from (tests, other profiles).
pub const HISTORY_DIR_ENV: &str = "DRIVER_CLAUDE_HISTORY_DIR";
/// A pattern counts in the aggregate when it shows in this many sessions.
const MIN_SESSIONS: usize = 2;

static INIT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What an init session may read: the digested transcripts and their line counts.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct RunData {
    pub files: Vec<TranscriptFile>,
    pub known: BTreeMap<String, u64>,
}

pub(crate) fn run_data(p: &ProjectCtx, sid: &SessionId) -> Option<RunData> {
    kv_json(p, &kv_key(KV_RUN, sid))
}

fn history_dir() -> CoreResult<PathBuf> {
    if let Some(d) = std::env::var_os(HISTORY_DIR_ENV).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(d));
    }
    claude_config_dir().ok_or_else(|| {
        CoreError::invalid_state("no Claude Code configuration folder (set CLAUDE_CONFIG_DIR)")
    })
}

fn root_str(p: &ProjectCtx) -> String {
    p.root.to_string_lossy().into_owned()
}

fn load_marker(app: &App, p: &ProjectCtx) -> Option<InitMarker> {
    match InitMarker::load_for(&app.paths.root, p.id.as_str()) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(project = %p.id, "init marker unreadable: {e}");
            None
        }
    }
}

fn save_marker(app: &App, p: &ProjectCtx, m: &InitMarker) {
    if let Err(e) = m.save_for(&app.paths.root, p.id.as_str()) {
        tracing::warn!(project = %p.id, "cannot save the init marker: {e}");
    }
}

fn stored_outcome(p: &ProjectCtx) -> Option<InitOutcomeResult> {
    kv_json(p, KV_OUTCOME)
}

fn store_outcome(p: &ProjectCtx, o: &InitOutcomeResult) -> CoreResult<()> {
    let s = serde_json::to_string(o).map_err(|e| CoreError::Other(e.into()))?;
    p.store.kv_set(KV_OUTCOME, &s)
}

pub(crate) fn status_sync(app: &App, p: &ProjectCtx) -> InitStatusInfo {
    let marker = load_marker(app, p);
    let out = stored_outcome(p);
    let mut st = InitStatusInfo::default();
    if let Some(m) = &marker {
        st.started_at = m.started_at.clone();
        st.completed_at = m.completed_at.clone();
        st.runs = m.runs;
        st.imported_files = m.files.len() as u32;
        st.session_id = m.session_id.clone().map(SessionId::new);
    }
    let running = marker.as_ref().is_some_and(|m| {
        m.completed_at.is_none()
            && m.session_id.as_deref().is_some_and(|sid| {
                app.session(&SessionId::new(sid))
                    .is_ok_and(|s| !s.snapshot().state.is_final())
            })
    });
    st.state = if out
        .as_ref()
        .is_some_and(|o| !o.applied && o.outcome.is_some())
    {
        InitState::OutcomeReady
    } else if running {
        InitState::Running
    } else if marker
        .as_ref()
        .is_some_and(|m| m.completed_at.is_some() || !m.files.is_empty())
    {
        InitState::Done
    } else {
        InitState::NotStarted
    };
    st
}

/// Publish `init.updated` with the current status (and the pending outcome).
pub(crate) fn publish_status(app: &App, p: &ProjectCtx) {
    let status = status_sync(app, p);
    let outcome = stored_outcome(p)
        .filter(|o| !o.applied)
        .and_then(|o| o.outcome);
    app.bus.publish::<InitUpdated>(
        Some(&p.id),
        None,
        &InitUpdatedParams {
            project_id: p.id.clone(),
            status,
            outcome,
        },
    );
}

/// `init.status`.
pub async fn status(app: &Arc<App>, r: ProjectRef) -> CoreResult<InitStatusInfo> {
    let p = app.project(&r.project_id)?;
    Ok(status_sync(app, &p))
}

/// `init.outcome`.
pub async fn outcome(app: &Arc<App>, r: ProjectRef) -> CoreResult<InitOutcomeResult> {
    let p = app.project(&r.project_id)?;
    Ok(stored_outcome(&p).unwrap_or_default())
}

/// `init.preview`: the transcripts init would read. No model call.
pub async fn preview(app: &Arc<App>, params: InitPreviewParams) -> CoreResult<InitPreviewResult> {
    let p = app.project(&params.project_id)?;
    let cfg = history_dir()?;
    let a2 = app.clone();
    blocking(move || {
        let marker = load_marker(&a2, &p);
        let imp = import_history(&cfg, &root_str(&p), &params.extra_roots, None, MIN_SESSIONS)
            .map_err(CoreError::invalid_state)?;
        let digests: BTreeMap<&str, _> = imp
            .digests
            .iter()
            .map(|d| (d.cli_session_id.as_str(), d))
            .collect();
        let mut sessions = Vec::new();
        for f in &imp.scan.files {
            let d = digests.get(f.session_id.as_str());
            let imported = marker
                .as_ref()
                .and_then(|m| m.files.get(&f.session_id))
                .is_some_and(|i| i.size >= f.size);
            sessions.push(CliSessionInfo {
                id: f.session_id.clone(),
                path: util::slash(&f.path),
                bytes: f.size,
                modified: f.modified.clone(),
                started: d.and_then(|d| d.started_at.clone()),
                ended: d.and_then(|d| d.ended_at.clone()),
                first_prompt: d
                    .and_then(|d| d.prompts.first())
                    .map(|pr| driver_audit::text::clip(&pr.text, 200)),
                messages: d.map_or(0, |d| d.prompt_count + d.assistant_messages),
                files_touched: d
                    .map(|d| d.files_edited.iter().map(|f| f.path.clone()).collect())
                    .unwrap_or_default(),
                imported,
                match_kind: serde_json::to_value(f.matched_by)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default(),
            });
        }
        let mut skipped: Vec<String> = imp
            .scan
            .skipped
            .iter()
            .map(|s| format!("{}: {}", util::slash(&s.path), s.reason))
            .collect();
        skipped.extend(
            imp.failed
                .iter()
                .map(|(path, e)| format!("{}: {e}", util::slash(path))),
        );
        Ok(InitPreviewResult {
            source_dir: util::slash(&cfg.join("projects")),
            sessions,
            skipped,
            first: imp.aggregate.first_at.clone(),
            last: imp.aggregate.last_at.clone(),
            status: status_sync(&a2, &p),
        })
    })
    .await
}

/// `init.start`: digest the history and start the init session.
pub async fn start(app: &Arc<App>, params: InitStartParams) -> CoreResult<Session> {
    let p = app.project(&params.project_id)?;
    let _g = INIT_LOCK.lock().await;
    match status_sync(app, &p).state {
        InitState::Running => {
            return Err(CoreError::invalid_state("an init session is already running"))
        }
        InitState::OutcomeReady => {
            return Err(CoreError::invalid_state(
                "the last init outcome is not applied yet (init.apply, also with nothing kept)",
            ))
        }
        _ => {}
    }
    let cfg = history_dir()?;
    let (a2, p2) = (app.clone(), p.clone());
    let (brief, run) = blocking(move || {
        let marker = load_marker(&a2, &p2).filter(|m| !m.files.is_empty());
        let mut imp = import_history(
            &cfg,
            &root_str(&p2),
            &params.extra_roots,
            marker.as_ref(),
            MIN_SESSIONS,
        )
        .map_err(CoreError::invalid_state)?;
        if !params.exclude.is_empty() {
            imp.digests
                .retain(|d| !params.exclude.contains(&d.cli_session_id));
            imp.aggregate = aggregate(&imp.digests, MIN_SESSIONS);
        }
        if imp.digests.is_empty() {
            return Err(CoreError::invalid_state(if marker.is_some() {
                "no new or grown Claude Code sessions since the last init"
            } else {
                "no Claude Code sessions found for this project"
            }));
        }
        let files: Vec<TranscriptFile> = imp
            .digested_files()
            .into_iter()
            .filter(|f| imp.digests.iter().any(|d| d.cli_session_id == f.session_id))
            .collect();
        let run = RunData {
            files,
            known: imp.known_sessions(),
        };
        let settings = p2.settings().audit;
        let skills: Vec<String> = list_skills(&p2.root.join(SKILLS_DIR))
            .into_iter()
            .map(|s| s.name)
            .collect();
        let cards: Vec<String> = p2
            .board
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|c| c.title)
            .collect();
        let pending = proposal_store(&a2, &p2)?.pending().map_err(proposal_err)?;
        let name = crate::project::display_name(&p2.root);
        let brief = init_brief(&InitBriefInput {
            project_name: &name,
            aggregate: &imp.aggregate,
            digests: &imp.digests,
            existing_skills: &skills,
            existing_cards: &cards,
            proposals: &pending,
            app_sessions: finished_work_sessions(&p2).len() as u32,
            page_tokens: settings.page_tokens,
            token_limit: settings.audit_token_limit,
            tools: InitTools {
                page: super::tools::HISTORY_PAGE,
                submit: super::tools::SUBMIT,
                excerpt: Some(super::tools::EXCERPT),
            },
            max_tokens: DEFAULT_INIT_BRIEF_TOKENS,
            estimator: &EST,
        });
        Ok((brief, run))
    })
    .await?;
    let kv = vec![(
        KV_RUN.to_string(),
        serde_json::to_string(&run).map_err(|e| CoreError::Other(e.into()))?,
    )];
    let limit = p.settings().audit.audit_token_limit;
    let s = sessions::start_with(
        app,
        SessionStartParams {
            project_id: p.id.clone(),
            card_id: None,
            backend: params.backend.clone(),
            preset: Some(Preset::Advisor),
            model: params.model.clone(),
            effort: None,
            advisor_model: None,
            prompt: Some(brief),
            review_changeset: None,
            goal: None,
        },
        SessionStartExtra {
            cards: None,
            tool_scope: Some(ToolScope::Init),
            permission_classifier: None,
        },
        StartOpts {
            title: Some("Init: project history".to_string()),
            origin: Some(MessageOrigin::Core),
            kv,
            ..StartOpts::default()
        },
    )
    .await?;
    let s = init_gate(app, &s.id, limit).unwrap_or(s);
    let mut marker = load_marker(app, &p).unwrap_or_default();
    marker.begin(&util::now(), Some(&s.id));
    save_marker(app, &p, &marker);
    tracing::info!(project = %p.id, session = %s.id, transcripts = run.files.len(), "init started");
    publish_status(app, &p);
    Ok(s)
}

/// `init.submit` (gateway tool of init sessions): validate the findings into the
/// pending outcome. Returns the report shown to the agent.
pub(crate) fn submit(app: &App, p: &ProjectCtx, sid: &SessionId, args: &Value) -> Result<String, String> {
    let run = run_data(p, sid).ok_or("this session has no init run (it ended or was not started by init.start)")?;
    let raw = parse_init_output(&args.to_string())?;
    let events = load_events(p).map_err(|e| e.to_string())?;
    let checker = dprop::log_evidence_checker(&events, &p.root);
    let store = proposal_store(app, p).map_err(|e| e.to_string())?;
    let mut open = store.open_fingerprints().map_err(|e| e.to_string())?;
    let cards: Vec<String> = p
        .board
        .list()
        .unwrap_or_default()
        .into_iter()
        .map(|c| c.title)
        .collect();
    let now = util::now();
    let mut outcome = validate_init_output(
        raw,
        &InitContext {
            project_root: &p.root,
            cli_sessions: &run.known,
            app_evidence: Some(&checker),
            session_id: Some(sid.clone()),
            existing_cards: &cards,
            open_fingerprints: &open,
            estimator: &EST,
            now: &now,
        },
    );
    // Skill proposals become ordinary pending proposals (the user decides each).
    let state = {
        let _g = super::hint_lock();
        load_state(app, p)
    };
    let mut kept = Vec::new();
    for prop in std::mem::take(&mut outcome.skill_proposals) {
        if !should_raise(&state, &open, &prop) {
            outcome.rejected.push(InitRejection {
                item: format!("proposal {:?}", prop.title),
                reason: "the same change is pending or was rejected without new evidence since"
                    .into(),
            });
            continue;
        }
        if let Err(e) = store.save(&prop) {
            outcome.rejected.push(InitRejection {
                item: format!("proposal {:?}", prop.title),
                reason: format!("not stored: {e}"),
            });
            continue;
        }
        open.insert(prop.fingerprint.clone());
        announce_proposal(app, p, &prop);
        kept.push(prop);
    }
    outcome.skill_proposals = kept;
    let report = outcome_report(&outcome);
    let merged = match stored_outcome(p) {
        Some(mut prev)
            if !prev.applied && prev.session_id.as_ref() == Some(sid) && prev.outcome.is_some() =>
        {
            let mut o = prev.outcome.take().unwrap_or_default();
            merge_outcomes(&mut o, outcome);
            o
        }
        _ => outcome,
    };
    store_outcome(
        p,
        &InitOutcomeResult {
            session_id: Some(sid.clone()),
            outcome: Some(merged.clone()),
            applied: false,
        },
    )
    .map_err(|e| e.to_string())?;
    let mut marker = load_marker(app, p).unwrap_or_default();
    marker.complete(&now, &run.files, &[]);
    for (id, lines) in &run.known {
        if let Some(f) = marker.files.get_mut(id) {
            f.lines = *lines;
        }
    }
    save_marker(app, p, &marker);
    let mut item = inbox::new_item(p, InboxKind::InitOutcome, "Init results ready");
    item.detail = outcome_report(&merged);
    item.session_id = Some(sid.clone());
    item.actions = vec![InboxAction::Dismiss];
    inbox::add(app, p, item);
    publish_status(app, p);
    tracing::info!(
        project = %p.id,
        session = %sid,
        cards = merged.cards.len(),
        proposals = merged.skill_proposals.len(),
        rejected = merged.rejected.len(),
        "init outcome stored"
    );
    Ok(report)
}

fn suggestion_description(c: &CardSuggestion) -> String {
    let mut d = c.description.trim().to_string();
    if !c.evidence.is_empty() {
        if !d.is_empty() {
            d.push_str("\n\n");
        }
        d.push_str("Evidence (from the project history):\n");
        for e in c.evidence.iter().take(10) {
            let note = util::one_line(&e.note, 200);
            d.push_str(&format!(
                "- {} - {note}\n",
                driver_audit::audit_run::evidence_label(&e.source)
            ));
        }
    }
    d
}

struct NewCard {
    title: String,
    description: String,
    acceptance: String,
    state: CardState,
}

fn plan_cards(o: &InitOutcome, params: &InitApplyParams) -> CoreResult<Vec<NewCard>> {
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for e in &params.edits {
        if !params.cards.contains(&e.index) {
            return Err(CoreError::invalid_params(format!(
                "edit for card {} which is not in cards",
                e.index
            )));
        }
    }
    for &i in &params.cards {
        if seen.contains(&i) {
            return Err(CoreError::invalid_params(format!("card {i} listed twice")));
        }
        seen.push(i);
        let c = o.cards.get(i as usize).ok_or_else(|| {
            CoreError::invalid_params(format!(
                "no suggested card {i} (the outcome has {})",
                o.cards.len()
            ))
        })?;
        let edit = params.edits.iter().rev().find(|e| e.index == i);
        let state = edit.and_then(|e| e.state).unwrap_or(match c.suggested_state {
            SuggestedCardState::Ready => CardState::Ready,
            SuggestedCardState::Backlog => CardState::Backlog,
        });
        out.push(NewCard {
            title: edit
                .and_then(|e| e.title.clone())
                .unwrap_or_else(|| c.title.clone()),
            description: edit
                .and_then(|e| e.description.clone())
                .unwrap_or_else(|| suggestion_description(c)),
            acceptance: edit
                .and_then(|e| e.acceptance.clone())
                .unwrap_or_else(|| c.acceptance.clone()),
            state,
        });
    }
    let mut seen = Vec::new();
    for &i in &params.plugin_suggestions {
        if seen.contains(&i) {
            return Err(CoreError::invalid_params(format!(
                "plugin suggestion {i} listed twice"
            )));
        }
        seen.push(i);
        let s = o.plugin_suggestions.get(i as usize).ok_or_else(|| {
            CoreError::invalid_params(format!(
                "no plugin suggestion {i} (the outcome has {})",
                o.plugin_suggestions.len()
            ))
        })?;
        let c = plugin_suggestion_to_card(s);
        out.push(NewCard {
            title: c.title.clone(),
            description: suggestion_description(&c),
            acceptance: c.acceptance.clone(),
            state: CardState::Backlog,
        });
    }
    for x in &params.extra {
        out.push(NewCard {
            title: x.title.clone(),
            description: x.description.clone(),
            acceptance: x.acceptance.clone(),
            state: x.state.unwrap_or(CardState::Backlog),
        });
    }
    for c in &out {
        if c.title.trim().is_empty() {
            return Err(CoreError::invalid_params("card title is empty"));
        }
        if c.state == CardState::Done {
            return Err(CoreError::invalid_params("a new card cannot start in done"));
        }
    }
    Ok(out)
}

/// `init.apply`: create the cards the user kept (with their edits and extra cards) and
/// close the outcome. Everything is validated before the first card is created.
pub async fn apply(app: &Arc<App>, params: InitApplyParams) -> CoreResult<InitApplyResult> {
    let p = app.project(&params.project_id)?;
    let _g = INIT_LOCK.lock().await;
    let Some(mut stored) = stored_outcome(&p).filter(|o| o.outcome.is_some()) else {
        return Err(CoreError::invalid_state("there is no init outcome to apply"));
    };
    if stored.applied {
        return Err(CoreError::invalid_state("the init outcome was already applied"));
    }
    let outcome = stored.outcome.clone().unwrap_or_default();
    let plan = plan_cards(&outcome, &params)?;
    let mut created: Vec<Card> = Vec::new();
    for c in plan {
        let card = {
            let _b = p.board_lock.lock().unwrap();
            p.board.create(
                &c.title,
                &c.description,
                &c.acceptance,
                Some(c.state),
                Author::User,
            )?
        };
        app.record(
            &p,
            None,
            EventData::CardCreated {
                card_id: card.id.clone(),
                title: card.title.clone(),
            },
        );
        app.publish_card(&p, &card);
        created.push(card);
    }
    stored.applied = true;
    store_outcome(&p, &stored)?;
    let sid = stored.session_id.clone();
    inbox::resolve_where(app, &p, "applied", |i| {
        i.kind == InboxKind::InitOutcome && (sid.is_none() || i.session_id == sid)
    });
    publish_status(app, &p);
    tracing::info!(project = %p.id, cards = created.len(), "init outcome applied");
    Ok(InitApplyResult { cards: created })
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver_proto::audit::{Evidence, EvidenceSource, PluginSuggestion};
    use driver_proto::methods::{InitCardEdit, InitExtraCard};
    use driver_proto::ProjectId;

    fn outcome() -> InitOutcome {
        InitOutcome {
            cards: vec![CardSuggestion {
                title: "Fix flaky test".into(),
                description: "It fails on CI".into(),
                acceptance: "Green 10 times".into(),
                suggested_state: SuggestedCardState::Ready,
                evidence: vec![Evidence {
                    source: EvidenceSource::CliSession {
                        cli_session_id: "abc".into(),
                        line: Some(3),
                        uuid: None,
                    },
                    note: "user asked".into(),
                }],
            }],
            plugin_suggestions: vec![PluginSuggestion {
                name: "jira".into(),
                summary: "Look up issues".into(),
                tools: vec!["get_issue".into()],
                panel: None,
                benefit: "fewer lookups".into(),
                evidence: Vec::new(),
            }],
            ..Default::default()
        }
    }

    fn params() -> InitApplyParams {
        InitApplyParams {
            project_id: ProjectId::new("p"),
            cards: vec![0],
            plugin_suggestions: vec![0],
            edits: Vec::new(),
            extra: Vec::new(),
        }
    }

    #[test]
    fn plan_uses_suggestions_edits_and_extras() {
        let mut ps = params();
        ps.edits.push(InitCardEdit {
            index: 0,
            title: Some("Fix the flaky test".into()),
            state: Some(CardState::Backlog),
            ..Default::default()
        });
        ps.extra.push(InitExtraCard {
            title: "Extra".into(),
            ..Default::default()
        });
        let plan = plan_cards(&outcome(), &ps).unwrap();
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0].title, "Fix the flaky test");
        assert_eq!(plan[0].state, CardState::Backlog);
        assert!(plan[0].description.contains("Evidence"));
        assert_eq!(plan[1].state, CardState::Backlog);
        assert_eq!(plan[2].title, "Extra");
    }

    #[test]
    fn plan_refuses_bad_input_before_creating_anything() {
        let mut ps = params();
        ps.cards = vec![5];
        assert!(plan_cards(&outcome(), &ps).is_err());
        let mut ps = params();
        ps.edits.push(InitCardEdit {
            index: 0,
            state: Some(CardState::Done),
            ..Default::default()
        });
        assert!(plan_cards(&outcome(), &ps).is_err());
        let mut ps = params();
        ps.cards = vec![];
        ps.edits.push(InitCardEdit {
            index: 0,
            ..Default::default()
        });
        assert!(plan_cards(&outcome(), &ps).is_err());
        let mut ps = params();
        ps.extra.push(InitExtraCard::default());
        assert!(plan_cards(&outcome(), &ps).is_err());
    }
}
