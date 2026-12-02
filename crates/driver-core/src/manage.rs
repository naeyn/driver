//! The project manager (`tool_scope: manage`): one advisor session per project, without
//! a card, that starts sessions on ready cards (`manage.start`), watches them, reports
//! to the user (`manage.report`) and proposes instruction changes
//! (`instructions.propose`). The user sets it up in `[manager]` of the project settings
//! and writes standing instructions for it in `.driver/manager.md`; `manager.start`,
//! `manager.get` and `manager.save` are its RPC methods.
//!
//! It hears about the sessions it started through the orchestrator notices of
//! [`crate::plan`]: their `parent_session` is a manager session, and the project's open
//! manager hears about them even when an earlier manager started them. It hears about the
//! board through [`card_moved`] and [`card_created`]: a card became ready, or a card is
//! done and others can start now. Board news wakes it only when it could start
//! something (dispatch not off, fewer than `parallel` of its sessions running, the plan
//! limits below the budget as last fetched); otherwise it goes with the next news. What
//! it did itself does not wake it ([`own_change`]). With `check_every_minutes` it also
//! gets a look at the board every few minutes while it is idle ([`start`]).
//!
//! Dispatch `confirm` asks the user before each start: a permission request in the
//! inbox, whatever the working agreement says ([`crate::permissions::confirm`]).
//! Stopping the manager does not stop the sessions it started.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use driver_proto::methods::{
    ManagerInfo, ManagerSaveParams, ManagerStartParams, SessionStartParams, UsageLimitsParams,
};
use driver_proto::{
    Author, Behavior, Card, CardId, CardState, EventData, ManagerCards, ManagerDispatch,
    ManagerNewCards, ManagerSettings, MessageOrigin, Preset, ProjectId, RuleAction, Session,
    SessionId, SessionStartExtra, SessionState, ToolScope, MANAGER_INSTRUCTIONS_FILE,
};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::gateway::{handler, CallCtx, Scopes, ToolDef, ToolOutput, ToolRegistry, AGREEMENT_PREFIX};
use crate::plan::BoardNews;
use crate::review::flow;
use crate::sessions::{self, SessionEntry, StartOpts};
use crate::untrusted::neutralize;

/// The manager session's title.
pub const TITLE: &str = "Project manager";

pub const START: &str = "manage.start";
pub const STATUS: &str = "manage.status";
pub const SEND: &str = "manage.send";
pub const STOP: &str = "manage.stop";
pub const REPORT: &str = "manage.report";

/// `.driver/manager.md` goes into the system prompt (a command-line argument) up to
/// this many characters.
const INSTRUCTIONS_CHARS: usize = 8000;
/// A session's last message in `manage.status` is cut to this many characters.
const SUMMARY_CHARS: usize = 300;
/// `manage.status` lists at most this many ready cards.
const READY_LISTED: usize = 30;
/// A report's summary and details are cut to these lengths.
const REPORT_SUMMARY_CHARS: usize = 200;
const REPORT_DETAILS_CHARS: usize = 20_000;

// ------------------------------------------------------------------ who is who

/// The project's open (not final) manager. Locks only managers' records: the state
/// hook of a session a manager started calls it (through [`crate::plan`]) with that
/// session's record locked.
pub fn open_manager(app: &App, project: &ProjectId) -> Option<Arc<SessionEntry>> {
    app.sessions_where(project, |s| s.scope.is_manage())
        .into_iter()
        .find(|s| !s.snapshot().state.is_final())
}

/// Open sessions that a manager of the project started (the open one or an earlier one).
fn managed(app: &App, p: &ProjectCtx) -> Vec<Arc<SessionEntry>> {
    let all = app.sessions_of(Some(&p.id));
    let managers: HashSet<SessionId> = all
        .iter()
        .filter(|s| s.scope.is_manage())
        .map(|s| s.id.clone())
        .collect();
    if managers.is_empty() {
        return Vec::new();
    }
    all.into_iter()
        .filter(|s| !s.scope.is_manage())
        .filter(|s| {
            let r = s.snapshot();
            !r.state.is_final() && r.parent_session.as_ref().is_some_and(|ps| managers.contains(ps))
        })
        .collect()
}

/// The sessions the project manager may cite as evidence in `instructions.propose`:
/// the project's managers and the sessions they started, finished ones too.
pub fn cited_sessions(app: &App, p: &ProjectCtx) -> HashSet<SessionId> {
    let all = app.sessions_of(Some(&p.id));
    let managers: HashSet<SessionId> = all
        .iter()
        .filter(|s| s.scope.is_manage())
        .map(|s| s.id.clone())
        .collect();
    let mut ids = managers.clone();
    for s in &all {
        if s.snapshot().parent_session.as_ref().is_some_and(|ps| managers.contains(ps)) {
            ids.insert(s.id.clone());
        }
    }
    ids
}

/// Managed sessions that count against `parallel`: card in progress (work in review
/// does not count).
fn running(app: &App, p: &ProjectCtx, cards: &[Card]) -> usize {
    managed(app, p)
        .iter()
        .filter(|s| {
            s.snapshot()
                .card_id
                .as_ref()
                .and_then(|id| cards.iter().find(|c| &c.id == id))
                .is_some_and(|c| c.state == CardState::InProgress)
        })
        .count()
}

fn parallel(m: &ManagerSettings) -> usize {
    m.parallel.max(1) as usize
}

// ------------------------------------------------------------------ which cards

/// Whether the settings let the manager take `card` (`cards`, `card_filter`); else why not.
fn eligible(m: &ManagerSettings, card: &Card) -> Result<(), String> {
    match (m.cards, card.author) {
        (ManagerCards::Agent, Author::User) => {
            return Err("the user wrote it, and the manager settings let you start only cards an agent wrote".into())
        }
        (ManagerCards::User, Author::Agent) => {
            return Err("an agent wrote it, and the manager settings let you start only cards the user wrote".into())
        }
        _ => {}
    }
    if let Some(f) = m.card_filter.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
        if !card.title.to_lowercase().contains(&f.to_lowercase()) {
            return Err(format!(
                "its title lacks \"{}\" (the manager settings' card filter)",
                neutralize(f)
            ));
        }
    }
    Ok(())
}

/// Why `card` cannot start now (its own state only: not the parallel limit or budget);
/// `None` when it can. `me`: the asking manager.
fn why_not(app: &App, p: &ProjectCtx, m: &ManagerSettings, cards: &[Card], card: &Card, me: &SessionId) -> Option<String> {
    if card.state != CardState::Ready {
        return Some(match card.state {
            CardState::Backlog => "it is in the backlog; the user moves cards to ready".to_string(),
            s => format!("it is {}; manage.start starts ready cards", s.as_str()),
        });
    }
    if let Err(e) = eligible(m, card) {
        return Some(e);
    }
    if !crate::board::children(cards, &card.id).is_empty() {
        return Some("it has steps: start its ready steps instead".into());
    }
    if let Some(parent) = &card.parent {
        if let Some(o) = crate::plan::orchestrators_of(app, p, parent).first() {
            return Some(format!("it is a step of {parent}, whose orchestrator (session {o}) runs it"));
        }
    }
    let open: Vec<String> = crate::board::blocked_by(cards, card)
        .into_iter()
        .map(|b| format!("{} ({})", b.id, b.state.as_str()))
        .collect();
    if !open.is_empty() {
        return Some(format!("it waits on {}", open.join(", ")));
    }
    if let Some(o) = sessions::other_session_on(app, p, me, &card.id) {
        return Some(format!("session {o} works on it"));
    }
    None
}

/// The plan limit at or above `pct`, as last fetched (never fetches; `None` when nothing
/// was fetched yet).
fn over_budget_cached(app: &App, pct: u8) -> Option<String> {
    if pct == 0 {
        return None;
    }
    let cache = app.plan_limits.try_lock().ok()?;
    cache.values().find_map(|(_, u)| over(u, pct))
}

/// The plan limit at or above `pct` (from the cache when fresh, else asked).
async fn over_budget(app: &Arc<App>, pct: u8) -> Option<String> {
    if pct == 0 {
        return None;
    }
    let u = crate::usage::limits(app, UsageLimitsParams { backend: None, refresh: false })
        .await
        .ok()?;
    over(&u, pct)
}

fn over(u: &driver_proto::methods::UsageLimits, pct: u8) -> Option<String> {
    if !u.available {
        return None;
    }
    u.limits
        .iter()
        .find(|l| l.percent >= pct as f64)
        .map(|l| format!("{} is at {:.0}%", l.label, l.percent))
}

/// Whether the manager could start something now (decides whether board news wakes it).
fn can_dispatch(app: &App, p: &ProjectCtx, m: &ManagerSettings) -> bool {
    if m.dispatch == ManagerDispatch::Off {
        return false;
    }
    let cards = p.board.list().unwrap_or_default();
    running(app, p, &cards) < parallel(m) && over_budget_cached(app, m.budget_percent).is_none()
}

// ------------------------------------------------------------------ board news

/// A card moved (by anyone): news for the manager when it became ready (from the backlog,
/// or reopened from done) or when its being done lets ready cards start.
pub fn card_moved(app: &App, p: &ProjectCtx, card: &Card, from: CardState, to: CardState) {
    let Some(mgr) = open_manager(app, &p.id) else { return };
    let m = p.settings().manager;
    match to {
        CardState::Ready if matches!(from, CardState::Backlog | CardState::Done) => {
            if eligible(&m, card).is_ok() {
                let wake = can_dispatch(app, p, &m);
                crate::plan::tell_board(app, &mgr.id, card, BoardNews::Ready, wake);
            }
        }
        CardState::Done => {
            let cards = p.board.list().unwrap_or_default();
            let unblocked: Vec<(CardId, String)> = crate::board::unblocked_by(&cards, &card.id)
                .into_iter()
                .filter(|c| c.state == CardState::Ready && eligible(&m, c).is_ok())
                .map(|c| (c.id.clone(), c.title.clone()))
                .collect();
            if !unblocked.is_empty() {
                let wake = can_dispatch(app, p, &m);
                crate::plan::tell_board(app, &mgr.id, card, BoardNews::Done { unblocked }, wake);
            }
        }
        _ => {}
    }
}

/// A card was created (by the user, or by an agent other than the manager): news when it
/// is ready.
pub fn card_created(app: &App, p: &ProjectCtx, card: &Card) {
    if card.state == CardState::Ready {
        card_moved(app, p, card, CardState::Backlog, CardState::Ready);
    }
}

/// Session `s` changed or moved `card` through a board tool: when `s` is the manager,
/// the board news that caused is its own doing and is dropped.
pub fn own_change(app: &App, s: &SessionEntry, card: &CardId) {
    if s.scope.is_manage() {
        crate::plan::forget_board(app, &s.id, card);
    }
}

/// The cards the manager could start now (for waking it after a restart).
fn startable(app: &App, p: &ProjectCtx, m: &ManagerSettings, me: &SessionId) -> usize {
    let cards = p.board.list().unwrap_or_default();
    cards
        .iter()
        .filter(|c| c.state == CardState::Ready && why_not(app, p, m, &cards, c, me).is_none())
        .count()
}

/// The project was opened (core start): the manager's news from before is gone. It gets
/// a look at the board, which wakes it when it could start something.
pub fn opened(app: &App, p: &ProjectCtx) {
    let Some(mgr) = open_manager(app, &p.id) else { return };
    let m = p.settings().manager;
    let wake = can_dispatch(app, p, &m) && startable(app, p, &m, &mgr.id) > 0;
    crate::plan::tell_check(
        app,
        &mgr.id,
        "Agentic Driver restarted: news from before the restart is lost. Look at the board with manage.status.".into(),
        wake,
    );
}

/// The manager's clock (once, at core start): every minute, a manager whose settings
/// have `check_every_minutes` gets a look at the board when that much time has passed
/// since the last one and it is idle.
pub fn start(app: &Arc<App>) {
    let weak = Arc::downgrade(app);
    let mut stop = app.shutdown_rx();
    tokio::spawn(async move {
        let mut last: HashMap<SessionId, Instant> = HashMap::new();
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = stop.changed() => break,
            }
            let Some(app) = weak.upgrade() else { break };
            let mut seen = HashSet::new();
            for p in app.open_projects() {
                let Some(mgr) = open_manager(&app, &p.id) else { continue };
                let every = p.settings().manager.check_every_minutes;
                if every == 0 {
                    continue;
                }
                seen.insert(mgr.id.clone());
                let at = *last.entry(mgr.id.clone()).or_insert_with(Instant::now);
                if at.elapsed() < Duration::from_secs(every as u64 * 60) {
                    continue;
                }
                if mgr.snapshot().state != SessionState::Idle {
                    continue;
                }
                last.insert(mgr.id.clone(), Instant::now());
                crate::plan::tell_check(
                    &app,
                    &mgr.id,
                    format!("Your look at the board every {every} minutes: see where things stand with manage.status, start what can start, and report to the user when something changed since your last report."),
                    true,
                );
            }
            last.retain(|id, _| seen.contains(id));
        }
    });
}

// ------------------------------------------------------------------ system prompt

fn instructions_path(p: &ProjectCtx) -> PathBuf {
    // Joined part by part, so the path shown to the user has one kind of separator.
    MANAGER_INSTRUCTIONS_FILE.split('/').fold(p.root.clone(), |a, c| a.join(c))
}

/// The user's instructions for the manager (`.driver/manager.md`), "" when none.
pub fn instructions(p: &ProjectCtx) -> String {
    std::fs::read_to_string(instructions_path(p)).unwrap_or_default()
}

/// The manager's paragraph of the system prompt, with the user's instructions (read at
/// each process start).
pub fn system_prompt(p: &ProjectCtx) -> String {
    let m = p.settings().manager;
    let dispatch = match m.dispatch {
        ManagerDispatch::Auto => "You start sessions yourself with manage.start.",
        ManagerDispatch::Confirm => "Each manage.start asks the user first and waits for the answer; a start the user declines comes back as an error: do not ask again for that card unless the user says so.",
        ManagerDispatch::Off => "Dispatch is off: manage.start is refused. Watch, report, and tell the user which cards you would start next.",
    };
    let cards = match m.cards {
        ManagerCards::All => "any ready card",
        ManagerCards::Agent => "ready cards an agent wrote",
        ManagerCards::User => "ready cards the user wrote",
    };
    let filter = m
        .card_filter
        .as_deref()
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .map(|f| format!(" whose title contains \"{}\"", neutralize(f)))
        .unwrap_or_default();
    let new_cards = match m.new_cards {
        ManagerNewCards::Backlog => "cards you create go to the backlog, and the user moves them to ready",
        ManagerNewCards::Ready => "cards you create go to ready",
    };
    let budget = if m.budget_percent == 0 {
        String::new()
    } else {
        format!(" You start nothing while a plan limit of the account is at {}% or more.", m.budget_percent)
    };
    let mut s = format!(
        "You are this project's manager: the user's autopilot. You change no files yourself; sessions you start on ready cards do the work, and you report to the user. Your tools: manage.status (the ready cards, which can start and why others cannot, and the sessions you run), manage.start (start a session on a ready card, as if the user pressed Start: the card's preset, model and effort), manage.send and manage.stop (message an idle session you started, or stop one: its work goes to the user's review), manage.report (tell the user about progress, a problem or a decision they must make; needs_user also puts it in their inbox), instructions.propose (propose a new or changed skill, guideline or check when you see sessions repeat a mistake or miss knowledge; the user accepts or rejects it), board.create, board.update and board.move (write down missing work as cards; {new_cards}), and log.sessions and log.events (read what sessions did). {dispatch} You may start {cards}{filter}; at most {} of your sessions run at once (work in review does not count).{budget} Agentic Driver tells you in a message when a session you started queues work for review, ends a turn, fails, waits for the user, or is merged or discarded, and when a card becomes ready or a done card lets others start; until then end your turn instead of polling. The user reviews and merges all work: you never review, merge or discard it, and no tool sets a card done. Permission requests and questions from sessions go to the user, not to you. Do not restart a card the user stopped or discarded unless they ask. Report when something worth the user's attention happened (a session finished, failed or is stuck, a decision is needed, a batch of work is done), not after every small step; keep reports short.\n",
        parallel(&m)
    );
    let text = instructions(p);
    let text = text.trim();
    if !text.is_empty() {
        let cut: String = text.chars().take(INSTRUCTIONS_CHARS).collect();
        s.push_str(&format!(
            "The user's instructions for you ({MANAGER_INSTRUCTIONS_FILE}); they come first:\n{cut}\n"
        ));
        if cut.len() < text.len() {
            s.push_str("(cut off here)\n");
        }
    }
    s
}

/// The manager's first message when `manager.start` names none.
fn first_prompt(m: &ManagerSettings) -> String {
    match m.dispatch {
        ManagerDispatch::Off => "Look at the board with manage.status and report to the user (manage.report) what is ready, what waits and which cards you would start first. Then end your turn until news arrives.".into(),
        _ => "Look at the board with manage.status and start what can start, within your limits. Then report to the user (manage.report) what you started and what waits, and end your turn until news arrives.".into(),
    }
}

// ------------------------------------------------------------------ RPC

/// `manager.start` calls in flight, by project: a second one is refused before the first
/// session exists.
static STARTING: Mutex<Option<HashSet<ProjectId>>> = Mutex::new(None);

struct Starting(ProjectId);

impl Starting {
    fn take(id: &ProjectId) -> CoreResult<Starting> {
        let mut g = STARTING.lock().unwrap();
        let set = g.get_or_insert_with(HashSet::new);
        if !set.insert(id.clone()) {
            return Err(CoreError::invalid_state("the project manager is starting already"));
        }
        Ok(Starting(id.clone()))
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        if let Some(set) = STARTING.lock().unwrap().as_mut() {
            set.remove(&self.0);
        }
    }
}

/// `manager.start`: the project's manager, an advisor in the checkout without a card.
pub async fn rpc_start(app: &Arc<App>, params: ManagerStartParams) -> CoreResult<Session> {
    let p = app.project(&params.project_id)?;
    let _g = Starting::take(&p.id)?;
    if let Some(o) = open_manager(app, &p.id) {
        return Err(CoreError::invalid_state(format!(
            "session {} is already the project manager; stop it first",
            o.id
        )));
    }
    let m = p.settings().manager;
    let (prompt, origin) = match params.prompt.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => (t.to_string(), MessageOrigin::User),
        None => (first_prompt(&m), MessageOrigin::Core),
    };
    sessions::start_with(
        app,
        SessionStartParams {
            project_id: p.id.clone(),
            card_id: None,
            backend: None,
            preset: Some(Preset::Advisor),
            model: m.model.clone().filter(|x| !x.trim().is_empty()),
            effort: m.effort,
            advisor_model: None,
            prompt: Some(prompt),
            review_changeset: None,
            goal: None,
        },
        SessionStartExtra {
            tool_scope: Some(ToolScope::Manage),
            ..SessionStartExtra::default()
        },
        StartOpts {
            title: Some(TITLE.into()),
            origin: Some(origin),
            ..StartOpts::default()
        },
    )
    .await
}

fn info(app: &App, p: &ProjectCtx) -> ManagerInfo {
    ManagerInfo {
        instructions: instructions(p),
        path: crate::util::slash(&instructions_path(p)),
        session: open_manager(app, &p.id).map(|s| s.snapshot()),
    }
}

/// `manager.get`.
pub fn rpc_get(app: &App, project: &ProjectId) -> CoreResult<ManagerInfo> {
    let p = app.project(project)?;
    Ok(info(app, &p))
}

/// `manager.save`: write `.driver/manager.md` (empty text removes it). The manager reads
/// it when its process starts next.
pub fn rpc_save(app: &App, params: ManagerSaveParams) -> CoreResult<ManagerInfo> {
    let p = app.project(&params.project_id)?;
    let path = instructions_path(&p);
    if params.instructions.trim().is_empty() {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    } else {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, &params.instructions)?;
    }
    Ok(info(app, &p))
}

// ------------------------------------------------------------------ tools

fn parse<T: DeserializeOwned>(args: Value) -> CoreResult<T> {
    serde_json::from_value(args)
        .map_err(|e| CoreError::invalid_params(format!("invalid arguments: {e}")))
}

fn schema(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required})
}

/// Register the manager's tools (with the builtins, per opened project).
pub fn register_tools(reg: &ToolRegistry) {
    for def in defs() {
        if let Err(e) = reg.register(def) {
            tracing::error!("gateway: manage tool not registered: {e}");
        }
    }
}

fn defs() -> Vec<ToolDef> {
    let manage = || Scopes::Only(vec![ToolScope::Manage]);
    vec![
        ToolDef::new(
            START,
            "Start a session on a ready card, as if the user pressed Start on it (the card's preset, model and effort). Refused for a card that is not ready, that the manager settings leave out, that has steps or belongs to a plan an orchestrator runs, that waits on cards not done, or that has a session; also when your parallel limit, the session cap or the usage budget is reached. With dispatch confirm it asks the user first.\nArguments: card_id; prompt (optional: extra instructions for the session, after the card text).",
            schema(
                json!({
                    "card_id": {"type": "string"},
                    "prompt": {"type": "string"}
                }),
                &["card_id"],
            ),
            handler(|cx, a| async move { manage_start(cx, parse(a)?).await }),
        )
        .scopes(manage()),
        ToolDef::new(
            STATUS,
            "Where the project stands: your settings and limits, the ready cards (which can start, and why the others cannot), the sessions you run (state, changeset, the start of their last message) and how many cards are in the backlog, in review and done.",
            schema(json!({}), &[]),
            handler(|cx, _a| async move { manage_status(&cx).await }),
        )
        .scopes(manage())
        .read_only(),
        ToolDef::new(
            SEND,
            "Send a message to the idle session on a card, one that a project manager started.\nArguments: card_id; text.",
            schema(
                json!({
                    "card_id": {"type": "string"},
                    "text": {"type": "string"}
                }),
                &["card_id", "text"],
            ),
            handler(|cx, a| async move { manage_send(cx, parse(a)?).await }),
        )
        .scopes(manage()),
        ToolDef::new(
            STOP,
            "Stop the session on a card, one that a project manager started. Its work goes to review as with any stop.\nArguments: card_id.",
            schema(json!({"card_id": {"type": "string"}}), &["card_id"]),
            handler(|cx, a| async move { manage_stop(cx, parse(a)?).await }),
        )
        .scopes(manage()),
        ToolDef::new(
            REPORT,
            "Report to the user: it shows in the manager's reports. summary: one line. details (optional): markdown. needs_user (optional): true when the user must decide or act; it also goes to their inbox.\nArguments: summary; details; needs_user.",
            schema(
                json!({
                    "summary": {"type": "string"},
                    "details": {"type": "string"},
                    "needs_user": {"type": "boolean"}
                }),
                &["summary"],
            ),
            handler(|cx, a| async move { manage_report(&cx, parse(a)?) }),
        )
        .scopes(manage()),
    ]
}

fn title_of(t: &str) -> String {
    neutralize(&crate::util::one_line(t, 80))
}

/// The start of `text` on one line, cut to `max` characters.
fn summary(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

#[derive(Deserialize)]
struct StartArgs {
    #[serde(alias = "id", alias = "card")]
    card_id: CardId,
    #[serde(default)]
    prompt: Option<String>,
}

/// The checks of `manage.start` (settings read now): the card if it can start.
async fn check_start(cx: &CallCtx, id: &CardId) -> CoreResult<(Card, ManagerSettings)> {
    let p = &cx.project;
    let m = p.settings().manager;
    if m.dispatch == ManagerDispatch::Off {
        return Err(CoreError::forbidden(
            "the manager settings have dispatch off: you watch and report only. Tell the user which cards you would start (manage.report).",
        ));
    }
    let cards = p.board.list()?;
    let card = cards
        .iter()
        .find(|c| &c.id == id)
        .ok_or_else(|| CoreError::not_found(format!("card {id}")))?;
    if let Some(why) = why_not(&cx.app, p, &m, &cards, card, &cx.session.id) {
        return Err(CoreError::invalid_state(format!("card {id} cannot start: {why}")));
    }
    let limit = parallel(&m);
    let now = running(&cx.app, p, &cards);
    if now >= limit {
        return Err(CoreError::invalid_state(format!(
            "{now} of your sessions already run (parallel {limit}); start this one when one of them is in review"
        )));
    }
    if let Some(over) = over_budget(&cx.app, m.budget_percent).await {
        return Err(CoreError::invalid_state(format!(
            "the usage budget is reached: {over} (the manager settings allow starts below {}%). Report it to the user and start nothing until it resets.",
            m.budget_percent
        )));
    }
    Ok((card.clone(), m))
}

/// The user allowed `manage.start` for the rest of this manager session ("always allow"
/// on an earlier request).
fn allowed_for_session(s: &SessionEntry) -> bool {
    let tool = format!("{AGREEMENT_PREFIX}{START}");
    s.session_rules()
        .iter()
        .any(|r| r.action == RuleAction::Allow && r.tool == tool && r.pattern.is_none())
}

async fn manage_start(cx: CallCtx, a: StartArgs) -> CoreResult<ToolOutput> {
    let (mut card, mut m) = check_start(&cx, &a.card_id).await?;
    let extra = a.prompt.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(neutralize);
    if m.dispatch == ManagerDispatch::Confirm && !allowed_for_session(&cx.session) {
        let mut input = json!({"card_id": card.id, "title": card.title});
        if let Some(t) = &extra {
            input["prompt"] = json!(t);
        }
        let d = crate::permissions::confirm(
            &cx.app,
            &cx.session,
            &format!("{AGREEMENT_PREFIX}{START}"),
            input,
            cx.tool_use_id.clone(),
            format!("start a session on {} \"{}\"", card.id, title_of(&card.title)),
            "the project manager asks before each start (manager settings: dispatch confirm)",
        )
        .await;
        if d.behavior != Behavior::Allow {
            let why = d
                .message
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| "The user declined this start.".into());
            return Err(CoreError::forbidden(format!(
                "{why} Do not ask again for card {} unless the user says so.",
                card.id
            )));
        }
        // Things may have changed while the user decided.
        (card, m) = check_start(&cx, &a.card_id).await?;
    }
    let mut prompt = "A project manager session started this one and reads your last message when your turn ends: end your work with a short summary of what you did and what is left.".to_string();
    if let Some(t) = &extra {
        prompt.push_str("\n\nFrom the project manager:\n");
        prompt.push_str(t);
    }
    let rec = sessions::start_with(
        &cx.app,
        SessionStartParams {
            project_id: cx.project.id.clone(),
            card_id: Some(card.id.clone()),
            backend: None,
            preset: None,
            // The card's own model and effort win; else the manager's choice for its
            // sessions; else the project's defaults.
            model: card
                .model
                .is_none()
                .then(|| m.session_model.clone())
                .flatten()
                .filter(|x| !x.trim().is_empty()),
            effort: card.effort.is_none().then_some(m.session_effort).flatten(),
            advisor_model: None,
            prompt: Some(prompt),
            review_changeset: None,
            goal: None,
        },
        SessionStartExtra::default(),
        StartOpts {
            parent_session: Some(cx.session.id.clone()),
            ..StartOpts::default()
        },
    )
    .await?;
    Ok(ToolOutput::text(format!(
        "Started session {} ({}) on {} \"{}\". You hear when it queues work for review, ends a turn, fails or finishes; end your turn meanwhile.",
        rec.id,
        rec.preset.as_str(),
        card.id,
        title_of(&card.title)
    )))
}

async fn manage_status(cx: &CallCtx) -> CoreResult<ToolOutput> {
    let p = &cx.project;
    let m = p.settings().manager;
    let cards = p.board.list()?;
    let count = |st: CardState| cards.iter().filter(|c| c.state == st).count();
    let dispatch = match m.dispatch {
        ManagerDispatch::Auto => "auto (you start sessions)",
        ManagerDispatch::Confirm => "confirm (each start asks the user)",
        ManagerDispatch::Off => "off (you watch and report only)",
    };
    let mut s = format!(
        "Dispatch {dispatch}; {} of {} of your sessions running.",
        running(&cx.app, p, &cards),
        parallel(&m)
    );
    if m.budget_percent > 0 {
        match over_budget(&cx.app, m.budget_percent).await {
            Some(over) => s.push_str(&format!(" Budget reached: {over} (limit {}%): start nothing.", m.budget_percent)),
            None => s.push_str(&format!(" Usage below the budget of {}%.", m.budget_percent)),
        }
    }
    s.push('\n');

    let mut ready: Vec<&Card> = cards.iter().filter(|c| c.state == CardState::Ready).collect();
    ready.sort_by(|a, b| crate::board::board_order(a, b));
    s.push_str(&format!("Ready cards ({}):\n", ready.len()));
    if ready.is_empty() {
        s.push_str("- none\n");
    }
    for c in ready.iter().take(READY_LISTED) {
        let by = if c.author == Author::Agent { ", by an agent" } else { "" };
        let verdict = match why_not(&cx.app, p, &m, &cards, c, &cx.session.id) {
            None => "can start".to_string(),
            Some(why) => format!("not now: {why}"),
        };
        s.push_str(&format!("- {} \"{}\"{by}: {verdict}\n", c.id, title_of(&c.title)));
    }
    if ready.len() > READY_LISTED {
        s.push_str(&format!("- and {} more\n", ready.len() - READY_LISTED));
    }

    let mine = managed(&cx.app, p);
    s.push_str(&format!("Sessions started by a project manager ({}):\n", mine.len()));
    if mine.is_empty() {
        s.push_str("- none\n");
    }
    for sess in &mine {
        let r = sess.snapshot();
        let card = r.card_id.as_ref().and_then(|id| cards.iter().find(|c| &c.id == id));
        match card {
            Some(c) => s.push_str(&format!("- {} \"{}\" [{}]", c.id, title_of(&c.title), c.state.as_str())),
            None => s.push_str("- (no card)"),
        }
        s.push_str(&format!(" session {} ({}, {})", sess.id, r.state.as_str(), r.preset.as_str()));
        if let Some(cs) = r.changeset_id.as_ref().and_then(|id| flow::get(p, id).ok()) {
            s.push_str(&format!(
                " changeset {} ({}, revision {})",
                cs.id,
                cs.state.as_str(),
                cs.revision
            ));
        }
        if let Ok(Some(EventData::AssistantText { text, .. })) =
            p.store.last_of_kind(&sess.id, "assistant_text")
        {
            s.push_str(&format!("\n  last message: {}", neutralize(&summary(&text, SUMMARY_CHARS))));
        }
        s.push('\n');
    }
    s.push_str(&format!(
        "Backlog: {} (the user moves cards to ready). In progress: {}. In review: {}. Done: {}.",
        count(CardState::Backlog),
        count(CardState::InProgress),
        count(CardState::Review),
        count(CardState::Done)
    ));
    Ok(ToolOutput::text(s))
}

/// The open session a project manager started on `card`.
fn managed_on(cx: &CallCtx, card: &CardId) -> CoreResult<Arc<SessionEntry>> {
    if let Some(s) = managed(&cx.app, &cx.project)
        .into_iter()
        .find(|s| s.snapshot().card_id.as_ref() == Some(card))
    {
        return Ok(s);
    }
    match sessions::other_session_on(&cx.app, &cx.project, &cx.session.id, card) {
        Some(o) => Err(CoreError::forbidden(format!(
            "session {o} on {card} was not started by a project manager; the user runs it"
        ))),
        None => Err(CoreError::invalid_state(format!(
            "card {card} has no open session; start one with manage.start"
        ))),
    }
}

#[derive(Deserialize)]
struct SendArgs {
    #[serde(alias = "id", alias = "card")]
    card_id: CardId,
    text: String,
}

async fn manage_send(cx: CallCtx, a: SendArgs) -> CoreResult<ToolOutput> {
    if a.text.trim().is_empty() {
        return Err(CoreError::invalid_params("text is empty"));
    }
    let sess = managed_on(&cx, &a.card_id)?;
    let rec = sess.snapshot();
    if rec.state != SessionState::Idle || rec.stopping {
        return Err(CoreError::invalid_state(format!(
            "session {} is {}; message it when it is idle (you hear when its turn ends)",
            sess.id,
            if rec.stopping { "stopping" } else { rec.state.as_str() }
        )));
    }
    let text = format!("From the project manager:\n{}", neutralize(a.text.trim()));
    sessions::send_with(&cx.app, &sess, &text, &[], MessageOrigin::Orchestrator).await?;
    Ok(ToolOutput::text(format!(
        "Sent to session {} on {}. You hear when its turn ends.",
        sess.id, a.card_id
    )))
}

#[derive(Deserialize)]
struct StopArgs {
    #[serde(alias = "id", alias = "card")]
    card_id: CardId,
}

async fn manage_stop(cx: CallCtx, a: StopArgs) -> CoreResult<ToolOutput> {
    let sess = managed_on(&cx, &a.card_id)?;
    if sess.snapshot().stopping {
        return Ok(ToolOutput::text(format!("Session {} is already stopping.", sess.id)));
    }
    sessions::stop_for_orchestrator(&cx.app, &sess).await?;
    Ok(ToolOutput::text(format!(
        "Stopping session {} on {}; its work goes to review.",
        sess.id, a.card_id
    )))
}

#[derive(Deserialize)]
struct ReportArgs {
    summary: String,
    #[serde(default)]
    details: Option<String>,
    #[serde(default)]
    needs_user: bool,
}

fn manage_report(cx: &CallCtx, a: ReportArgs) -> CoreResult<ToolOutput> {
    let summary = crate::util::one_line(a.summary.trim(), REPORT_SUMMARY_CHARS);
    if summary.is_empty() {
        return Err(CoreError::invalid_params("summary is empty"));
    }
    let details: String = a
        .details
        .as_deref()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(REPORT_DETAILS_CHARS)
        .collect();
    let p = &cx.project;
    cx.app.record(
        p,
        Some(&cx.session.id),
        EventData::ManagerReport {
            summary: summary.clone(),
            details: details.clone(),
            needs_user: a.needs_user,
        },
    );
    if a.needs_user {
        let mut item = crate::inbox::new_item(
            p,
            driver_proto::InboxKind::Notice,
            &format!("{TITLE}: {summary}"),
        );
        item.detail = crate::util::one_line(&details, 400);
        item.session_id = Some(cx.session.id.clone());
        crate::inbox::add(&cx.app, p, item);
        return Ok(ToolOutput::text("Reported; it is in the user's inbox too."));
    }
    Ok(ToolOutput::text("Reported."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(title: &str, author: Author) -> Card {
        let mut c: Card = serde_json::from_value(json!({
            "id": "c-1", "title": title, "state": "ready", "author": "user",
            "created": "2026-12-01T00:00:00Z", "updated": "2026-12-01T00:00:00Z"
        }))
        .unwrap();
        c.author = author;
        c
    }

    #[test]
    fn settings_pick_the_cards() {
        let mut m = ManagerSettings::default();
        assert!(eligible(&m, &card("Fix it", Author::User)).is_ok());
        m.cards = ManagerCards::Agent;
        assert!(eligible(&m, &card("Fix it", Author::User)).is_err());
        assert!(eligible(&m, &card("Fix it", Author::Agent)).is_ok());
        m.cards = ManagerCards::User;
        assert!(eligible(&m, &card("Fix it", Author::Agent)).is_err());
        m.cards = ManagerCards::All;
        m.card_filter = Some("[Auto]".into());
        assert!(eligible(&m, &card("[auto] Fix it", Author::User)).is_ok());
        assert!(eligible(&m, &card("Fix it", Author::User)).is_err());
        m.card_filter = Some("  ".into());
        assert!(eligible(&m, &card("Fix it", Author::User)).is_ok());
    }

    #[test]
    fn budget_is_the_first_limit_at_or_over() {
        let u: driver_proto::methods::UsageLimits = serde_json::from_value(json!({
            "backend": "claude-code", "available": true, "fetched_at": "2026-12-01T00:00:00Z",
            "limits": [
                {"kind": "session", "label": "Current session", "percent": 40.0},
                {"kind": "weekly_all", "label": "This week", "percent": 81.5}
            ]
        }))
        .unwrap();
        assert_eq!(over(&u, 80).as_deref(), Some("This week is at 82%"));
        assert_eq!(over(&u, 90), None);
        let off = driver_proto::methods::UsageLimits { available: false, ..u };
        assert_eq!(over(&off, 10), None);
    }

    #[test]
    fn first_prompt_follows_dispatch() {
        let mut m = ManagerSettings::default();
        assert!(first_prompt(&m).contains("start what can start"));
        m.dispatch = ManagerDispatch::Off;
        assert!(!first_prompt(&m).contains("start what can start"));
    }
}
