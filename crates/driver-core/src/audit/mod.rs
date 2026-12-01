//! The audit loop, wired into the core: signals and hints, proposals, project checks,
//! skills, guidelines and the manual guide, audit sessions and init mode. The pure
//! logic lives in the `driver-audit` crate; this module feeds it the event log and the
//! project's files and carries out what it decides (inbox items, events,
//! notifications, file writes the user accepted).
//!
//! Trust boundary: every RPC here is user-only (the bridge role gets `Forbidden`).
//! Agents reach the audit loop only through the gateway tools in [`tools`]: they read
//! the log and reference files, and store *pending* proposals or an init outcome. Work
//! sessions get one of them, `instructions.propose` (origin `work_session`).
//! Nothing an agent sends is applied before the user accepts it (`proposal.decide`,
//! `init.apply`).
//!
//! | piece | where | when |
//! |---|---|---|
//! | hints | [`check_hints`] | after a work session finishes, at project open, `audit.check` |
//! | model-free proposals | [`check_hints`] | same (unused skills, rules a check enforces; manual guide on `audit.check`) |
//! | proposals | [`decide`] | `proposal.decide`, inbox accept / reject |
//! | checks | [`checks`] | changeset enters review, each new revision, `check.run` |
//! | audit sessions | [`start`], [`on_turn_end`], [`continue_session`] | `audit.start`, token gate |
//! | skills | [`skills`] | `skill.*` |
//! | init mode | [`init`] | `init.*` |
//!
//! Session purpose is the session's `tool_scope`: audit and init sessions are left out
//! of everything mined from the log (signals, hints, skill usage). Quick chats
//! (`tool_scope: quick`) are mined like work sessions (their tool usage and permission
//! signals count) but never count toward the session-count hint: only finished work
//! sessions do.

pub mod checks;
pub mod init;
pub mod skills;
pub mod tools;

pub use checks::schedule_checks;
pub use tools::register_tools;

use std::path::Path;
use std::sync::{Arc, Mutex};

use driver_audit::audit_run::{
    self, audit_brief, evidence_label, extended_limit, reference_brief, target_label,
    token_gate, BriefInput, BriefTools, ReferenceRepo, DEFAULT_BRIEF_TOKENS,
    DEFAULT_REFERENCE_BRIEF_TOKENS,
};
use driver_audit::deadref::RepoFacts;
use driver_audit::fsutil::{self, RepoIndex};
use driver_audit::guidelines::{self, RenderTarget};
use driver_audit::hints::{compute_hints, AuditState, HintInput};
use driver_audit::input::{self as ainput, Extras, LogView, UserEdit};
use driver_audit::instructions::{Coverage, InstructionSet, MANUAL_FILE};
use driver_audit::manual::{self, ManualFacts};
use driver_audit::proposals::{
    self as dprop, action_str, ApplyOptions, AutoDraft, Decision, ProposalError, ProposalStore,
    ValidateContext,
};
use driver_audit::signals::{compute_signals, SignalInput};
use driver_audit::skills::{
    self as dskills, PlacementAction, PlacementMode, SkillError, GENERATED_MARKER,
};
use driver_audit::text::CharEstimator;
use driver_proto::audit::{
    ApplyOutcome, Hint, Proposal, ProposalAction, ProposalContent, ProposalOrigin,
    ProposalTarget, Signal,
};
use driver_proto::methods::{
    AuditCheckResult, AuditSignalsResult, AuditStartParams, GuidelineInfo, GuidelineListResult,
    ManualGetResult, ManualInfo, ProjectRef, ProposalDecideParams, ProposalDecideResult,
    ProposalListParams, ProposalListResult, ProposalRef, ProposalVerdict, SessionRef,
    SessionStartParams,
};
use driver_proto::notifications::{
    InstructionsUpdated, InstructionsUpdatedParams, ProjectUpdated, ProposalUpdated,
    ProposalUpdatedParams, SkillUpdated, SkillUpdatedParams,
};
use driver_proto::{
    ErrorCode, Event, EventData, InboxAction, InboxKind, MessageOrigin, PermissionRule, Preset,
    Session, SessionId, SessionStartExtra, SessionState, ToolScope, TurnOutcome,
};
use serde_json::json;

use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::inbox;
use crate::review::blocking;
use crate::sessions::{self, SessionEntry, StartOpts};
use crate::store::{kind, MAX_LIMIT};
use crate::util;

/// Token estimate used everywhere in the core's audit loop.
pub(crate) static EST: CharEstimator = CharEstimator;

/// Serializes read-modify-write of the audit state file (hints, rejections, audits).
static HINT_LOCK: Mutex<()> = Mutex::new(());

fn hint_lock() -> std::sync::MutexGuard<'static, ()> {
    HINT_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Evidence lines shown in an inbox item.
const INBOX_EVIDENCE: usize = 10;

/// Project kv: the token limit of a session after `audit.continue` (`.<sid>`).
pub(crate) const KV_LIMIT: &str = "audit.limit";
/// Project kv: the reference repositories of an extraction session (`.<sid>`).
pub(crate) const KV_REFS: &str = "audit.refs";

pub(crate) fn kv_key(prefix: &str, sid: &SessionId) -> String {
    format!("{prefix}.{sid}")
}

pub(crate) fn kv_json<T: serde::de::DeserializeOwned>(p: &ProjectCtx, key: &str) -> Option<T> {
    p.store
        .kv_get(key)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
}

// ---------------------------------------------------------------------------
// reading the log

/// The whole event log, oldest first.
pub(crate) fn load_events(p: &ProjectCtx) -> CoreResult<Vec<Event>> {
    let mut out: Vec<Event> = Vec::new();
    let mut after = 0i64;
    loop {
        let page = p.store.query(None, Some(after), Some(MAX_LIMIT), None)?;
        let n = page.events.len();
        if let Some(last) = page.events.last() {
            after = last.seq;
        }
        out.extend(page.events);
        if !page.more || n == 0 {
            break;
        }
    }
    Ok(out)
}

/// What the miners need beyond the raw events: sessions to leave out (audit, init),
/// the skills each session could see, the user's review edits and check runs.
pub(crate) fn build_extras(events: &[Event]) -> Extras {
    let mut x = Extras::default();
    for e in events {
        match &e.data {
            EventData::SessionStarted { tool_scope, .. } if tool_scope.is_audit_like() => {
                if let Some(s) = &e.session_id {
                    x.excluded_sessions.insert(s.clone());
                }
            }
            EventData::BackendInit { skills, .. } if !skills.is_empty() => {
                if let Some(s) = &e.session_id {
                    x.skills_available.insert(s.clone(), skills.clone());
                }
            }
            EventData::ReviewEdited {
                changeset_id,
                path,
                start_line,
                end_line,
                ..
            } => x.user_edits.push(UserEdit {
                session_id: e.session_id.clone(),
                changeset_id: Some(changeset_id.clone()),
                path: path.clone(),
                start_line: *start_line,
                end_line: *end_line,
                seq: Some(e.seq),
                at: Some(e.at.clone()),
            }),
            EventData::CheckRun {
                check,
                rule,
                status,
                changeset_id,
                message,
                ..
            } => x.check_runs.push(ainput::CheckRun {
                check: check.clone(),
                rule: rule.clone(),
                status: *status,
                session_id: e.session_id.clone(),
                changeset_id: changeset_id.clone(),
                seq: Some(e.seq),
                at: Some(e.at.clone()),
                message: message.clone(),
            }),
            _ => {}
        }
    }
    x
}

/// Finished work sessions, oldest first (what the session-count hint counts). Audit,
/// init and quick-chat sessions are not counted.
pub(crate) fn finished_work_sessions(p: &ProjectCtx) -> Vec<SessionId> {
    let mut v: Vec<Session> = p.store.all(kind::SESSION).unwrap_or_default();
    v.retain(|s| s.state == SessionState::Finished && s.tool_scope.is_work());
    v.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    v.into_iter().map(|s| s.id).collect()
}

/// The log and the project's instruction files at one moment.
pub(crate) struct Snapshot {
    pub events: Vec<Event>,
    pub extras: Extras,
    pub set: InstructionSet,
    pub repo: RepoIndex,
    pub facts: RepoFacts,
}

impl Snapshot {
    pub fn load(p: &ProjectCtx) -> CoreResult<Snapshot> {
        let events = load_events(p)?;
        let extras = build_extras(&events);
        let set = InstructionSet::load(&p.root);
        let repo = RepoIndex::scan(&p.root);
        let facts = RepoFacts::scan(&p.root, &repo);
        Ok(Snapshot {
            events,
            extras,
            set,
            repo,
            facts,
        })
    }

    pub fn signals(&self, settings: &driver_proto::audit::AuditSettings) -> Vec<Signal> {
        compute_signals(&SignalInput {
            events: &self.events,
            extras: &self.extras,
            settings,
            instructions: Some(&self.set),
            repo: Some((&self.repo, &self.facts)),
            estimator: &EST,
        })
    }

    pub fn view(&self) -> LogView<'_> {
        LogView::new(&self.events, &self.extras.excluded_sessions)
    }
}

// ---------------------------------------------------------------------------
// errors, stores, state

pub(crate) fn proposal_err(e: ProposalError) -> CoreError {
    match e {
        ProposalError::Invalid(problems) => CoreError::with_data(
            ErrorCode::ProposalInvalid,
            format!("invalid proposal: {}", problems.join("; ")),
            json!({ "problems": problems }),
        ),
        ProposalError::Refused(m) => CoreError::with_data(
            ErrorCode::ProposalInvalid,
            format!("refused: {m}"),
            json!({ "problems": [m] }),
        ),
        ProposalError::Stale(m) => CoreError::new(
            ErrorCode::ProposalStale,
            format!("the target changed since the proposal was made: {m}"),
        ),
        ProposalError::State(m) => CoreError::invalid_state(m),
        ProposalError::NotFound(id) => CoreError::not_found(format!("proposal {id}")),
        ProposalError::Io(e) => CoreError::Other(anyhow::anyhow!(e)),
        ProposalError::Json(e) => CoreError::Other(anyhow::anyhow!(e)),
    }
}

pub(crate) fn skill_err(e: SkillError) -> CoreError {
    match e {
        SkillError::InvalidName(m) => CoreError::with_data(
            ErrorCode::ProposalInvalid,
            format!("invalid skill name: {m}"),
            json!({ "problems": [m] }),
        ),
        SkillError::Refused(m) => CoreError::with_data(
            ErrorCode::ProposalInvalid,
            format!("refused: {m}"),
            json!({ "problems": [m] }),
        ),
        SkillError::NotFound(n) => CoreError::not_found(format!("skill {n}")),
        e @ SkillError::AlreadyExists(_) => CoreError::invalid_state(e.to_string()),
        SkillError::Io(e) => CoreError::Other(anyhow::anyhow!(e)),
    }
}

pub(crate) fn proposal_store(app: &App, p: &ProjectCtx) -> CoreResult<ProposalStore> {
    ProposalStore::for_project(&app.paths.root, p.id.as_str()).map_err(proposal_err)
}

fn state_path(app: &App, p: &ProjectCtx) -> CoreResult<std::path::PathBuf> {
    driver_audit::audit_state_path(&app.paths.root, p.id.as_str())
        .map_err(|e| CoreError::Other(anyhow::anyhow!(e)))
}

/// The audit state; a corrupt file is logged and replaced by a fresh state.
pub(crate) fn load_state(app: &App, p: &ProjectCtx) -> AuditState {
    let Ok(path) = state_path(app, p) else {
        return AuditState::default();
    };
    match AuditState::load(&path) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(project = %p.id, "audit state unreadable, starting fresh: {e}");
            AuditState::default()
        }
    }
}

fn save_state(app: &App, p: &ProjectCtx, s: &AuditState) {
    match state_path(app, p) {
        Ok(path) => {
            if let Err(e) = s.save(&path) {
                tracing::warn!(project = %p.id, "cannot save the audit state: {e}");
            }
        }
        Err(e) => tracing::warn!(project = %p.id, "no audit state path: {e}"),
    }
}

// ---------------------------------------------------------------------------
// announcing

fn origin_session(o: &ProposalOrigin) -> Option<SessionId> {
    match o {
        ProposalOrigin::Audit { session_id }
        | ProposalOrigin::Init { session_id }
        | ProposalOrigin::ReferenceRepos { session_id, .. } => session_id.clone(),
        ProposalOrigin::WorkSession { session_id } => Some(session_id.clone()),
        ProposalOrigin::Automatic { .. } => None,
    }
}

/// Inbox text of a proposal: rationale, target, standing cost, evidence.
pub(crate) fn proposal_detail(prop: &Proposal) -> String {
    let mut d = String::new();
    if !prop.rationale.trim().is_empty() {
        d.push_str(prop.rationale.trim());
        d.push_str("\n\n");
    }
    d.push_str(&format!(
        "Target: {} ({})\n",
        target_label(&prop.target),
        action_str(prop.action)
    ));
    d.push_str(&format!(
        "Context cost: {:+} tokens per session (est. {} -> {})\n",
        prop.cost.delta_tokens, prop.cost.before_tokens, prop.cost.after_tokens
    ));
    if !prop.evidence.is_empty() {
        d.push_str("Evidence:\n");
        for e in prop.evidence.iter().take(INBOX_EVIDENCE) {
            let note = util::one_line(&e.note, 200);
            if note.is_empty() {
                d.push_str(&format!("- {}\n", evidence_label(&e.source)));
            } else {
                d.push_str(&format!("- {} - {note}\n", evidence_label(&e.source)));
            }
        }
        if prop.evidence.len() > INBOX_EVIDENCE {
            d.push_str(&format!(
                "- ... and {} more\n",
                prop.evidence.len() - INBOX_EVIDENCE
            ));
        }
    }
    d
}

fn publish_proposal(app: &App, p: &ProjectCtx, prop: &Proposal) {
    app.bus.publish::<ProposalUpdated>(
        Some(&p.id),
        None,
        &ProposalUpdatedParams {
            project_id: p.id.clone(),
            proposal: prop.clone(),
        },
    );
}

/// A stored pending proposal: `proposal_created`, an inbox item (accept / reject),
/// `proposal.updated`.
pub(crate) fn announce_proposal(app: &App, p: &ProjectCtx, prop: &Proposal) {
    let sid = origin_session(&prop.origin);
    app.record(
        p,
        sid.as_ref(),
        EventData::ProposalCreated {
            proposal_id: prop.id.clone(),
            title: prop.title.clone(),
            target: prop.target.clone(),
            action: prop.action,
            origin: prop.origin.clone(),
        },
    );
    let mut item = inbox::new_item(
        p,
        InboxKind::Proposal,
        &format!("Proposal: {}", util::one_line(&prop.title, 120)),
    );
    item.detail = proposal_detail(prop);
    item.session_id = sid;
    item.proposal = Some(prop.clone());
    item.actions = vec![InboxAction::Accept, InboxAction::Reject];
    inbox::add(app, p, item);
    publish_proposal(app, p, prop);
}

/// An inbox item for a hint (start an audit / dismiss) and a `hint_raised` event.
fn raise_hint(app: &App, p: &ProjectCtx, h: &Hint) {
    let mut item = inbox::new_item(
        p,
        InboxKind::Hint,
        &format!("Audit hint: {}", util::one_line(&h.title, 120)),
    );
    let mut d = h.summary.trim().to_string();
    // name the sessions (cards) the evidence comes from, not just their ids
    let mut seen = std::collections::BTreeSet::new();
    let titles: Vec<String> = h
        .evidence
        .iter()
        .filter_map(|e| match &e.source {
            driver_proto::audit::EvidenceSource::Event { session_id: Some(s), .. }
            | driver_proto::audit::EvidenceSource::Session { session_id: s } => Some(s),
            _ => None,
        })
        .filter(|s| seen.insert((*s).clone()))
        .filter_map(|s| app.session(s).ok().map(|e| util::one_line(&e.snapshot().title, 80)))
        .filter(|t| !t.is_empty())
        .take(5)
        .collect();
    if !titles.is_empty() {
        d.push_str(&format!("

In: {}", titles.iter().map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(", ")));
    }
    if !h.evidence.is_empty() {
        d.push_str("\n\nEvidence:\n");
        for e in h.evidence.iter().take(INBOX_EVIDENCE) {
            let note = util::one_line(&e.note, 200);
            d.push_str(&format!("- {} - {note}\n", evidence_label(&e.source)));
        }
        if h.evidence.len() > INBOX_EVIDENCE {
            d.push_str(&format!("- ... and {} more\n", h.evidence.len() - INBOX_EVIDENCE));
        }
    }
    item.detail = d;
    item.hint = Some(h.clone());
    item.actions = vec![InboxAction::StartAudit, InboxAction::Dismiss];
    inbox::add(app, p, item);
    app.record(
        p,
        None,
        EventData::HintRaised {
            hint_id: h.id.clone(),
            trigger: h.trigger.clone(),
            title: h.title.clone(),
        },
    );
}

/// Validate, filter (pending duplicates, rejections without new evidence) and store
/// model-free drafts; each stored one is announced.
fn raise_drafts(
    app: &App,
    p: &ProjectCtx,
    events: &[Event],
    state: &AuditState,
    drafts: Vec<AutoDraft>,
) -> CoreResult<Vec<Proposal>> {
    if drafts.is_empty() {
        return Ok(Vec::new());
    }
    let store = proposal_store(app, p)?;
    let mut open = store.open_fingerprints().map_err(proposal_err)?;
    let checker = dprop::log_evidence_checker(events, &p.root);
    let ctx = ValidateContext::new(&p.root).with_evidence_check(&checker);
    let now = util::now();
    let mut out = Vec::new();
    for d in drafts {
        match dprop::new_proposal(d.draft, d.origin, &ctx, &now) {
            Ok(prop) => {
                if !dprop::should_raise(state, &open, &prop) {
                    continue;
                }
                store.save(&prop).map_err(proposal_err)?;
                open.insert(prop.fingerprint.clone());
                announce_proposal(app, p, &prop);
                out.push(prop);
            }
            Err(problems) => tracing::warn!(
                project = %p.id,
                "automatic proposal dropped: {}",
                problems.join("; ")
            ),
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// hints

/// Compute signals and hints; raise new hints and model-free proposals. Runs after
/// every finished work session, at project open and on `audit.check` (`force`: also
/// the manual-guide draft).
pub async fn check_hints(
    app: &Arc<App>,
    p: &Arc<ProjectCtx>,
    force: bool,
) -> CoreResult<AuditCheckResult> {
    let (app, p) = (app.clone(), p.clone());
    blocking(move || check_hints_sync(&app, &p, force)).await
}

fn check_hints_sync(app: &App, p: &ProjectCtx, force: bool) -> CoreResult<AuditCheckResult> {
    let _g = hint_lock();
    let settings = p.settings().audit;
    let mut state = load_state(app, p);
    let snap = Snapshot::load(p)?;
    let signals = snap.signals(&settings);
    let coverage = Coverage::build(&snap.set, Some(&snap.repo));
    let finished = finished_work_sessions(p);
    let hints = compute_hints(
        &HintInput {
            signals: &signals,
            coverage: &coverage,
            finished_sessions: &finished,
            settings: &settings,
            now: util::now(),
        },
        &state,
    );
    for h in &hints {
        raise_hint(app, p, h);
    }
    state.mark_shown(&hints);
    let view = snap.view();
    let on_disk = dskills::list_skills(&p.root.join(dskills::SKILLS_DIR));
    let mut drafts =
        dprop::unused_skill_removals(&view, &snap.extras, &on_disk, &settings, &state);
    drafts.extend(dprop::enforced_rule_removals(&snap.set));
    if force {
        let name = crate::project::display_name(&p.root);
        if let Some(d) = manual::manual_draft(&p.root, &name, &snap.set) {
            drafts.push(d);
        }
    }
    let proposals = raise_drafts(app, p, &snap.events, &state, drafts)?;
    save_state(app, p, &state);
    if !hints.is_empty() || !proposals.is_empty() {
        tracing::info!(
            project = %p.id,
            hints = hints.len(),
            proposals = proposals.len(),
            "audit check raised items"
        );
    }
    Ok(AuditCheckResult {
        hints,
        proposals,
        signals: signals.len() as u32,
    })
}

/// `audit.check`.
pub async fn check(app: &Arc<App>, r: ProjectRef) -> CoreResult<AuditCheckResult> {
    let p = app.project(&r.project_id)?;
    check_hints(app, &p, true).await
}

/// `audit.signals`: signals only, nothing raised.
pub async fn signals(app: &Arc<App>, r: ProjectRef) -> CoreResult<AuditSignalsResult> {
    let p = app.project(&r.project_id)?;
    blocking(move || {
        let settings = p.settings().audit;
        let snap = Snapshot::load(&p)?;
        Ok(AuditSignalsResult {
            signals: snap.signals(&settings),
            sessions: finished_work_sessions(&p).len() as u32,
        })
    })
    .await
}

// ---------------------------------------------------------------------------
// proposals

/// `proposal.list`: newest first.
pub async fn proposal_list(
    app: &Arc<App>,
    params: ProposalListParams,
) -> CoreResult<ProposalListResult> {
    let p = app.project(&params.project_id)?;
    let store = proposal_store(app, &p)?;
    blocking(move || {
        let (mut v, problems) = store.list().map_err(proposal_err)?;
        if !params.include_decided {
            v.retain(|x| x.state == driver_proto::audit::ProposalState::Pending);
        }
        v.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| b.id.cmp(&a.id)));
        Ok(ProposalListResult {
            proposals: v,
            problems,
        })
    })
    .await
}

/// `proposal.get`.
pub async fn proposal_get(app: &Arc<App>, r: ProposalRef) -> CoreResult<Proposal> {
    let p = app.project(&r.project_id)?;
    let store = proposal_store(app, &p)?;
    blocking(move || store.load(&r.proposal_id).map_err(proposal_err)).await
}

/// `proposal.decide` (and the inbox's accept / reject).
pub async fn decide(
    app: &Arc<App>,
    params: ProposalDecideParams,
) -> CoreResult<ProposalDecideResult> {
    let p = app.project(&params.project_id)?;
    // Accepting writes into the user's checkout, like a merge.
    let _g = p.op_lock.lock().await;
    let (a2, p2) = (app.clone(), p.clone());
    let (res, preset_changed) = blocking(move || match params.decision {
        ProposalVerdict::Reject => reject_sync(&a2, &p2, &params.proposal_id, params.note)
            .map(|r| (r, false)),
        ProposalVerdict::Accept => {
            accept_sync(&a2, &p2, &params.proposal_id, params.content, params.note)
        }
    })
    .await?;
    drop(_g);
    if preset_changed {
        let view = app.project_view(&p).await;
        app.bus.publish::<ProjectUpdated>(Some(&p.id), None, &view);
    }
    // Existing worktree sessions on that branch take the commit in (in the background).
    if let Some(c) = &res.commit {
        crate::review::propagate::spawn_propagation(app, &p, c.branch.clone());
    }
    Ok(res)
}

fn reject_sync(
    app: &App,
    p: &ProjectCtx,
    id: &str,
    note: Option<String>,
) -> CoreResult<ProposalDecideResult> {
    let store = proposal_store(app, p)?;
    let now = util::now();
    let prop = store
        .decide(id, Decision::Reject { note }, &ValidateContext::new(&p.root), &now)
        .map_err(proposal_err)?;
    {
        let _g = hint_lock();
        let mut state = load_state(app, p);
        state.record_rejection(&prop, p.store.last_seq().unwrap_or(0));
        save_state(app, p, &state);
    }
    app.record(
        p,
        None,
        EventData::ProposalDecided {
            proposal_id: prop.id.clone(),
            state: prop.state,
            note: prop.decision_note.clone(),
        },
    );
    publish_proposal(app, p, &prop);
    let pid = prop.id.clone();
    inbox::resolve_where(app, p, "rejected", |i| {
        i.kind == InboxKind::Proposal && i.proposal.as_ref().is_some_and(|x| x.id == pid)
    });
    Ok(ProposalDecideResult {
        proposal: prop,
        outcome: None,
        commit: None,
        commit_skipped: None,
    })
}

fn same_rule(a: &PermissionRule, b: &PermissionRule) -> bool {
    a.action == b.action && a.tool == b.tool && a.pattern == b.pattern
}

/// Merge an accepted agreement change into the project's agreement. Returns whether
/// the preset changed.
fn apply_agreement(
    app: &App,
    p: &ProjectCtx,
    action: ProposalAction,
    change: &driver_proto::audit::AgreementChange,
) -> CoreResult<bool> {
    let mut a = p.agreement();
    match action {
        ProposalAction::Add => {
            for r in &change.rules {
                if !a.rules.iter().any(|x| same_rule(x, r)) {
                    a.rules.push(r.clone());
                }
            }
        }
        ProposalAction::Edit => {
            for r in &change.rules {
                match a
                    .rules
                    .iter_mut()
                    .find(|x| x.tool == r.tool && x.pattern == r.pattern)
                {
                    Some(x) => *x = r.clone(),
                    None => a.rules.push(r.clone()),
                }
            }
        }
        ProposalAction::Remove => {
            a.rules
                .retain(|x| !change.rules.iter().any(|r| same_rule(x, r)));
        }
    }
    let mut preset_changed = false;
    if action != ProposalAction::Remove {
        if let Some(pr) = change.preset {
            if pr != a.preset {
                a.preset = pr;
                preset_changed = true;
            }
        }
    }
    app.set_agreement(p, a)?;
    if preset_changed {
        let mut s = p.settings.lock().unwrap();
        if let Some(pr) = change.preset {
            s.default_preset = pr;
        }
        crate::project::save_settings(&p.root, &s)?;
    }
    Ok(preset_changed)
}

fn accept_sync(
    app: &App,
    p: &ProjectCtx,
    id: &str,
    content: Option<ProposalContent>,
    note: Option<String>,
) -> CoreResult<(ProposalDecideResult, bool)> {
    let store = proposal_store(app, p)?;
    let now = util::now();
    let mut prop = store.load(id).map_err(proposal_err)?;
    let decision = match content {
        Some(c) => Decision::AcceptEdited(c),
        None => Decision::Accept,
    };
    dprop::decide(&mut prop, decision, &ValidateContext::new(&p.root), &now)
        .map_err(proposal_err)?;
    if note.is_some() {
        prop.decision_note = note;
    }
    // What the user had uncommitted before the apply: those files are not committed.
    let dirty = crate::review::propagate::dirty_before(p);
    // Write first: when the target changed since (stale) nothing is saved and the
    // proposal stays pending.
    let backup = store.backup_dir(&prop.id).map_err(proposal_err)?;
    let outcome: ApplyOutcome = dprop::apply_with(
        &prop,
        &p.root,
        &ApplyOptions {
            backup_dir: Some(backup),
        },
    )
    .map_err(proposal_err)?;
    let mut preset_changed = false;
    if let Some(change) = &outcome.agreement {
        preset_changed = apply_agreement(app, p, prop.action, change)?;
    }
    prop.applied = Some(util::now());
    store.save(&prop).map_err(proposal_err)?;
    app.record(
        p,
        None,
        EventData::ProposalDecided {
            proposal_id: prop.id.clone(),
            state: prop.state,
            note: prop.decision_note.clone(),
        },
    );
    let files: Vec<String> = outcome.changes.iter().map(|c| c.path.clone()).collect();
    app.record(
        p,
        None,
        EventData::ProposalApplied {
            proposal_id: prop.id.clone(),
            files: files.clone(),
        },
    );
    let mut paths = files;
    if let Some(rendered) = render_claude_md(app, p, matches!(prop.target, ProposalTarget::Guideline { .. })) {
        paths.push(rendered);
    }
    if let ProposalTarget::Skill { name } = &prop.target {
        paths.extend(place_skills(app, p));
        app.bus.publish::<SkillUpdated>(
            Some(&p.id),
            None,
            &SkillUpdatedParams {
                project_id: p.id.clone(),
                names: vec![name.clone()],
            },
        );
    }
    let (commit, commit_skipped) =
        crate::review::propagate::commit_accepted(app, p, &prop.id, &prop.title, &paths, dirty);
    if !paths.is_empty() {
        publish_instructions(app, p, paths);
    }
    publish_proposal(app, p, &prop);
    let pid = prop.id.clone();
    inbox::resolve_where(app, p, "accepted", |i| {
        i.kind == InboxKind::Proposal && i.proposal.as_ref().is_some_and(|x| x.id == pid)
    });
    Ok((
        ProposalDecideResult {
            proposal: prop,
            outcome: Some(outcome),
            commit,
            commit_skipped,
        },
        preset_changed,
    ))
}

pub(crate) fn publish_instructions(app: &App, p: &ProjectCtx, mut paths: Vec<String>) {
    paths.sort();
    paths.dedup();
    app.bus.publish::<InstructionsUpdated>(
        Some(&p.id),
        None,
        &InstructionsUpdatedParams {
            project_id: p.id.clone(),
            paths,
        },
    );
}

/// Re-render the guideline block in `CLAUDE.md`. Records `instructions_rendered` when
/// the block changed (or `always`); returns `CLAUDE.md` when the file changed.
pub(crate) fn render_claude_md(app: &App, p: &ProjectCtx, always: bool) -> Option<String> {
    match guidelines::render_into(&p.root, RenderTarget::ClaudeMd, &EST) {
        Ok(out) => {
            for w in &out.warnings {
                tracing::warn!(project = %p.id, "CLAUDE.md: {w}");
            }
            if out.changed || always {
                app.record(
                    p,
                    None,
                    EventData::InstructionsRendered {
                        target: RenderTarget::ClaudeMd.file_name().to_string(),
                        est_tokens: out.block_tokens,
                        changed: out.changed,
                    },
                );
            }
            out.changed
                .then(|| RenderTarget::ClaudeMd.file_name().to_string())
        }
        Err(e) => {
            inbox::notice(
                app,
                p,
                "CLAUDE.md not updated",
                &format!("The guideline block could not be written: {e}"),
            );
            None
        }
    }
}

/// Place the project skills under `.claude/skills/` (generated copies). Returns the
/// changed folders (repository-relative); conflicts become one notice.
pub(crate) fn place_skills(app: &App, p: &ProjectCtx) -> Vec<String> {
    let rel = |d: &Path| util::slash(d.strip_prefix(&p.root).unwrap_or(d));
    let mut changed = Vec::new();
    let mut problems = Vec::new();
    for a in dskills::plan_claude_placement(&p.root, PlacementMode::Copy) {
        match a {
            PlacementAction::Copy {
                skill,
                source,
                dest,
                marker,
                overwrites_edits,
            } => {
                let r = dskills::mirror_dir(&source, &dest).and_then(|_| {
                    fsutil::atomic_write(&dest.join(GENERATED_MARKER), marker.as_bytes())
                        .map_err(SkillError::Io)
                });
                match r {
                    Ok(()) => {
                        changed.push(rel(&dest));
                        if overwrites_edits {
                            problems.push(format!(
                                "{skill}: hand edits in {} were replaced from {}/{skill}",
                                rel(&dest),
                                dskills::SKILLS_DIR
                            ));
                        }
                    }
                    Err(e) => problems.push(format!("{skill}: {e}")),
                }
            }
            PlacementAction::Remove { skill, dest } => match std::fs::remove_dir_all(&dest) {
                Ok(()) => changed.push(rel(&dest)),
                Err(e) => problems.push(format!("{skill}: cannot remove {}: {e}", rel(&dest))),
            },
            PlacementAction::Conflict {
                skill,
                dest,
                reason,
            } => problems.push(format!("{skill} ({}): {reason}", rel(&dest))),
            PlacementAction::Unchanged { .. } | PlacementAction::Link { .. } => {}
        }
    }
    if !problems.is_empty() {
        inbox::notice(app, p, "Skills placement", &problems.join("\n"));
    }
    changed
}

// ---------------------------------------------------------------------------
// audit sessions

/// `audit.start`: a read-only (advisor) session with tool scope `audit`. The first
/// message is the audit brief, or the extraction brief with `reference_repo`.
pub async fn start(app: &Arc<App>, params: AuditStartParams) -> CoreResult<Session> {
    let p = app.project(&params.project_id)?;
    let settings = p.settings().audit;
    let (title, brief, kv) = match params.reference_repo.clone() {
        Some(repo) => reference_setup(&p, &repo, params.reference_label.clone()).await?,
        None => {
            let (a2, p2, hint_id) = (app.clone(), p.clone(), params.hint_id.clone());
            let brief = blocking(move || audit_setup(&a2, &p2, hint_id.as_deref())).await?;
            ("Audit".to_string(), brief, Vec::new())
        }
    };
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
            tool_scope: Some(ToolScope::Audit),
            permission_classifier: None,
        },
        StartOpts {
            title: Some(title),
            origin: Some(MessageOrigin::Core),
            kv,
            ..StartOpts::default()
        },
    )
    .await?;
    let s = init_gate(app, &s.id, settings.audit_token_limit).unwrap_or(s);
    if params.reference_repo.is_none() {
        let only = params.hint_id.clone();
        inbox::resolve_where(app, &p, "audit started", |i| {
            i.kind == InboxKind::Hint
                && only
                    .as_ref()
                    .is_none_or(|h| i.hint.as_ref().is_some_and(|x| &x.id == h))
        });
    }
    Ok(s)
}

/// Show the token gate from the start (unless the first turn already set it).
pub(crate) fn init_gate(app: &App, sid: &SessionId, limit: u64) -> Option<Session> {
    let entry = app.session(sid).ok()?;
    Some(entry.update(app, |r| {
        if r.token_gate.is_none() {
            r.token_gate = Some(token_gate(0, limit));
        }
    }))
}

fn audit_setup(app: &App, p: &ProjectCtx, hint_id: Option<&str>) -> CoreResult<String> {
    let settings = p.settings().audit;
    let snap = Snapshot::load(p)?;
    let signals = snap.signals(&settings);
    let mut hints: Vec<Hint> = inbox::list(p, false)
        .into_iter()
        .filter(|i| i.kind == InboxKind::Hint)
        .filter_map(|i| i.hint)
        .collect();
    if let Some(h) = hint_id {
        hints.retain(|x| x.id == h);
        if hints.is_empty() {
            return Err(CoreError::not_found(format!("open hint {h}")));
        }
    }
    let store = proposal_store(app, p)?;
    let pending = store.pending().map_err(proposal_err)?;
    let library = dskills::library_skills_dir(&app.paths.root);
    let skills = dskills::skill_inventory(&dskills::InventoryInput {
        project_skills: &p.root.join(dskills::SKILLS_DIR),
        library_skills: Some(&library),
        events: &snap.events,
        extras: &snap.extras,
        proposals: &pending,
        estimator: &EST,
    });
    let state = load_state(app, p);
    let view = snap.view();
    let name = crate::project::display_name(&p.root);
    Ok(audit_brief(&BriefInput {
        project_name: &name,
        view: &view,
        settings: &settings,
        signals: &signals,
        hints: &hints,
        instructions: &snap.set,
        skills: &skills,
        proposals: &pending,
        state: &state,
        tokens_used: 0,
        tools: BriefTools {
            excerpt: tools::EXCERPT,
            submit: tools::PROPOSE,
        },
        max_tokens: DEFAULT_BRIEF_TOKENS,
        estimator: &EST,
    }))
}

/// Extraction from a reference repository: title, brief, kv (`audit.refs`).
async fn reference_setup(
    p: &Arc<ProjectCtx>,
    repo: &str,
    label: Option<String>,
) -> CoreResult<(String, String, Vec<(String, String)>)> {
    let root = std::path::PathBuf::from(repo);
    if !root.is_absolute() || !root.is_dir() {
        return Err(CoreError::invalid_params(format!(
            "reference_repo must be an existing absolute folder: {repo}"
        )));
    }
    let root = util::canonical(&root);
    if root == util::canonical(&p.root) {
        return Err(CoreError::invalid_params(
            "reference_repo is the project itself; use audit.start without it",
        ));
    }
    let label = match label {
        Some(l) => l.trim().to_string(),
        None => root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    audit_run::validate_reference_label(&label)
        .map_err(|e| CoreError::invalid_params(format!("{e} (pass reference_label)")))?;
    let repos = vec![ReferenceRepo {
        label: label.clone(),
        root,
    }];
    let p2 = p.clone();
    let r2 = repos.clone();
    let brief = blocking(move || {
        let set = InstructionSet::load(&p2.root);
        Ok(reference_brief(
            &r2,
            Some(&set),
            DEFAULT_REFERENCE_BRIEF_TOKENS,
            tools::REFERENCE_PAGE,
            tools::PROPOSE,
            &EST,
        ))
    })
    .await?;
    if brief.included.is_empty() {
        let mut msg = format!("{label} has no instruction files to learn from");
        if !brief.problems.is_empty() {
            msg.push_str(&format!(" ({})", brief.problems.join("; ")));
        }
        return Err(CoreError::invalid_params(msg));
    }
    let kv = vec![(
        KV_REFS.to_string(),
        serde_json::to_string(&repos).map_err(|e| CoreError::Other(e.into()))?,
    )];
    Ok((format!("Audit: reference {label}"), brief.text, kv))
}

/// Tokens a session used against its gate: input, cache writes and output (cache
/// reads are excluded, as in `driver-audit`).
fn gate_tokens(s: &Session) -> u64 {
    s.usage.input_tokens + s.usage.cache_creation_tokens + s.usage.output_tokens
}

/// After each turn of an audit or init session: update the token gate; pause with an
/// inbox item at the limit; record a completed audit.
pub fn on_turn_end(app: &Arc<App>, s: &Arc<SessionEntry>, outcome: TurnOutcome) {
    let rec = s.snapshot();
    if !rec.tool_scope.is_audit_like() {
        return;
    }
    let p = s.project.clone();
    let settings = p.settings().audit;
    let limit = p
        .store
        .kv_get(&kv_key(KV_LIMIT, &s.id))
        .ok()
        .flatten()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(settings.audit_token_limit);
    let gate = token_gate(gate_tokens(&rec), limit);
    s.update(app, |r| r.token_gate = Some(gate));
    if gate.pause {
        let what = if rec.tool_scope == ToolScope::Init {
            "Init"
        } else {
            "Audit"
        };
        let mut item = inbox::new_item(
            &p,
            InboxKind::TokenGate,
            &format!("{what} paused at token limit"),
        );
        item.detail = format!(
            "{} used {} of {} tokens. Continue raises the limit by {}; Stop ends the session.",
            rec.title,
            gate.used_tokens,
            gate.limit_tokens,
            settings.audit_token_limit
        );
        item.session_id = Some(s.id.clone());
        item.token_gate = Some(gate);
        item.actions = vec![InboxAction::Continue, InboxAction::Stop];
        inbox::add(app, &p, item);
        tracing::info!(session = %s.id, used = gate.used_tokens, limit = gate.limit_tokens, "token gate: paused");
    } else if rec.tool_scope == ToolScope::Audit && outcome == TurnOutcome::Completed {
        let app = app.clone();
        tokio::task::spawn_blocking(move || {
            let _g = hint_lock();
            let finished = finished_work_sessions(&p).len() as u64;
            let mut state = load_state(&app, &p);
            state.record_audit(finished, p.store.last_seq().unwrap_or(0));
            save_state(&app, &p, &state);
        });
    }
}

/// `audit.continue`: raise the limit of a paused audit or init session and resume it.
pub async fn continue_session(app: &Arc<App>, sid: &SessionId) -> CoreResult<Session> {
    let s = app.session(sid)?;
    let rec = s.snapshot();
    if !rec.tool_scope.is_audit_like() {
        return Err(CoreError::invalid_state(
            "not an audit or init session",
        ));
    }
    let Some(gate) = rec.token_gate.filter(|g| g.pause) else {
        return Err(CoreError::invalid_state(
            "the session is not paused at its token limit",
        ));
    };
    let settings = s.project.settings().audit;
    let limit = extended_limit(&gate, &settings);
    s.project
        .store
        .kv_set(&kv_key(KV_LIMIT, sid), &limit.to_string())?;
    s.update(app, |r| r.token_gate = Some(token_gate(gate.used_tokens, limit)));
    inbox::resolve_where(app, &s.project, "continued", |i| {
        i.kind == InboxKind::TokenGate && i.session_id.as_ref() == Some(sid)
    });
    sessions::send(
        app,
        &s,
        &format!(
            "The user raised your token limit to {limit}. Continue where you stopped."
        ),
        MessageOrigin::Core,
    )
    .await
}

/// `audit.continue` RPC.
pub async fn audit_continue(app: &Arc<App>, r: SessionRef) -> CoreResult<Session> {
    continue_session(app, &r.session_id).await
}

/// A session finished. Work sessions: run the hint check in the background. Audit and
/// init sessions: resolve their token gate and forget their kv.
pub fn session_finished(app: &Arc<App>, s: &Arc<SessionEntry>) {
    let rec = s.snapshot();
    let p = s.project.clone();
    if rec.tool_scope.is_quick() {
        return;
    }
    if rec.tool_scope.is_work() {
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(e) = check_hints(&app, &p, false).await {
                tracing::warn!(project = %p.id, "hint check failed: {e}");
            }
        });
        return;
    }
    inbox::resolve_where(app, &p, "session ended", |i| {
        i.kind == InboxKind::TokenGate && i.session_id.as_ref() == Some(&rec.id)
    });
    for k in [KV_LIMIT, KV_REFS, init::KV_RUN] {
        let _ = p.store.kv_delete(&kv_key(k, &rec.id));
    }
    if rec.tool_scope == ToolScope::Init {
        init::publish_status(app, &p);
    }
}

// ---------------------------------------------------------------------------
// guidelines, manual guide

/// `guideline.list`.
pub async fn guideline_list(app: &Arc<App>, r: ProjectRef) -> CoreResult<GuidelineListResult> {
    let p = app.project(&r.project_id)?;
    blocking(move || {
        let gs = guidelines::load_guidelines(&p.root)?;
        let mut out = Vec::new();
        for g in &gs {
            let rel = format!("{}/{}", guidelines::GUIDELINES_DIR, g.file);
            let text = std::fs::read_to_string(p.root.join(&rel)).unwrap_or_default();
            let rendered = if g.body.trim().is_empty() {
                String::new()
            } else {
                format!(
                    "## {}\n\n{}\n\n",
                    driver_audit::text::one_line(&g.title),
                    g.body.trim_matches('\n')
                )
            };
            out.push(GuidelineInfo {
                name: g.name.clone(),
                path: rel,
                text,
                standing_tokens: guidelines::standing_cost(&rendered, &EST),
                rendered,
                problems: g.problems.clone(),
            });
        }
        let empty = gs.iter().all(|g| g.body.trim().is_empty());
        Ok(GuidelineListResult {
            guidelines: out,
            rendered: if empty {
                String::new()
            } else {
                guidelines::render_block(&gs)
            },
            standing_tokens: guidelines::guidelines_cost(&gs, &EST),
        })
    })
    .await
}

fn manual_info(text: String, created: bool) -> ManualInfo {
    ManualInfo {
        path: MANUAL_FILE.to_string(),
        standing_tokens: 0,
        template: manual::is_template(&text),
        text,
        created,
    }
}

/// `manual.get`.
pub async fn manual_get(app: &Arc<App>, r: ProjectRef) -> CoreResult<ManualGetResult> {
    let p = app.project(&r.project_id)?;
    blocking(move || {
        let path = p.root.join(MANUAL_FILE);
        match std::fs::read_to_string(&path) {
            Ok(t) => Ok(ManualGetResult {
                manual: Some(manual_info(t, false)),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(ManualGetResult { manual: None })
            }
            Err(e) => Err(e.into()),
        }
    })
    .await
}

/// `manual.ensure`: write the template when the manual guide does not exist.
pub async fn manual_ensure(app: &Arc<App>, r: ProjectRef) -> CoreResult<ManualInfo> {
    let p = app.project(&r.project_id)?;
    let (a2, p2) = (app.clone(), p.clone());
    let info = blocking(move || {
        let path = p2.root.join(MANUAL_FILE);
        if let Ok(t) = std::fs::read_to_string(&path) {
            return Ok(manual_info(t, false));
        }
        let parts: Vec<String> = MANUAL_FILE.split('/').map(str::to_string).collect();
        fsutil::ensure_no_links(&p2.root, &parts).map_err(CoreError::invalid_state)?;
        let repo = RepoIndex::scan(&p2.root);
        let facts = ManualFacts::scan(&p2.root, &repo);
        let set = InstructionSet::load(&p2.root);
        let text = manual::manual_template(&crate::project::display_name(&p2.root), &facts, &set);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        fsutil::atomic_write(&path, text.as_bytes())?;
        publish_instructions(&a2, &p2, vec![MANUAL_FILE.to_string()]);
        Ok(manual_info(text, true))
    })
    .await?;
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver_proto::audit::CheckStatus;
    use driver_proto::{ProjectId, Timestamp};

    fn ev(seq: i64, sid: Option<&str>, data: EventData) -> Event {
        Event {
            seq,
            project_id: ProjectId::new("p"),
            session_id: sid.map(SessionId::new),
            at: Timestamp::from("2026-11-18T00:00:00Z"),
            data,
        }
    }

    #[test]
    fn extras_from_log() {
        let events = vec![
            ev(
                1,
                Some("a"),
                EventData::CheckRun {
                    changeset_id: None,
                    revision: None,
                    check: "lint.ps1".into(),
                    name: "lint".into(),
                    rule: Some("no tabs".into()),
                    status: CheckStatus::Failed,
                    exit_code: Some(1),
                    duration_ms: 3,
                    message: "tabs".into(),
                },
            ),
            ev(
                2,
                Some("a"),
                EventData::ReviewEdited {
                    changeset_id: driver_proto::ChangesetId::new("cs"),
                    path: "src/a.rs".into(),
                    start_line: Some(1),
                    end_line: Some(2),
                    revision: 2,
                },
            ),
        ];
        let x = build_extras(&events);
        assert_eq!(x.check_runs.len(), 1);
        assert_eq!(x.check_runs[0].status, CheckStatus::Failed);
        assert_eq!(x.check_runs[0].seq, Some(1));
        assert_eq!(x.user_edits.len(), 1);
        assert_eq!(x.user_edits[0].path, "src/a.rs");
        assert_eq!(x.user_edits[0].session_id, Some(SessionId::new("a")));
    }

    #[test]
    fn rule_merge_matches_action_tool_pattern() {
        let r = |tool: &str| PermissionRule {
            action: driver_proto::RuleAction::Allow,
            tool: tool.into(),
            pattern: None,
            reason: None,
            source: driver_proto::RuleSource::User,
        };
        assert!(same_rule(&r("Bash"), &r("Bash")));
        assert!(!same_rule(&r("Bash"), &r("Write")));
    }
}
