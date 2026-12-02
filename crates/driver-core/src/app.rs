//! Shared state of a running core: open projects, sessions, the permission broker,
//! the notification bus and the backend adapters. Method handlers live in
//! [`crate::handlers`]; this module holds what several of them need.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use driver_proto::notifications::{
    AgreementUpdated, CardParams, CardUpdated, CoreShutdown, EventAppended, EventParams,
    ProjectUpdated, ShutdownParams,
};
use driver_proto::{
    BackendId, BackendInfo, Card, CardId, CardState, ErrorCode, Event, EventData, InboxKind,
    Project, ProjectId, ProjectSettings, SessionId, WorkingAgreement,
};
use tokio::sync::watch;

use crate::adapter::claude::ClaudeAdapter;
use crate::adapter::fake::FakeAdapter;
use crate::adapter::BackendAdapter;
use crate::agreement;
use crate::auth::Auth;
use crate::board::Board;
use crate::error::{CoreError, CoreResult};
use crate::notify::Bus;
use crate::paths::AppPaths;
use crate::permissions::Broker;
use crate::project::{self, Registry};
use crate::review::{blocking, Git};
use crate::sessions::SessionEntry;
use crate::store::Store;
use crate::util;

/// How the core was started.
#[derive(Clone, Debug)]
pub struct AppConfig {
    /// Socket name the core listens on (passed to `mcp-bridge`).
    pub socket: String,
    /// App-data root.
    pub data_dir: PathBuf,
    /// `driver-core` executable, started as `driver-core mcp-bridge`.
    pub core_exe: PathBuf,
    /// Offer the scripted `fake` backend (tests).
    pub enable_fake: bool,
    /// Claude Code executable; default `DRIVER_CLAUDE_BIN`, then `PATH`.
    pub claude_bin: Option<PathBuf>,
}

/// Retention of discarded work and checkout snapshots.
pub const RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
/// Grace period for a backend to exit after its input closes.
pub const EXIT_GRACE: Duration = Duration::from_secs(5);

/// One open project.
pub struct ProjectCtx {
    pub id: ProjectId,
    pub root: PathBuf,
    pub git: Arc<Git>,
    pub store: Arc<Store>,
    pub board: Board,
    /// Serializes read-modify-write of card files.
    pub board_lock: Mutex<()>,
    pub settings: Mutex<ProjectSettings>,
    pub agreement: Mutex<WorkingAgreement>,
    /// Serializes git-changing review operations (queue, merge, discard, re-test).
    pub op_lock: tokio::sync::Mutex<()>,
    /// Tools behind the gateway (builtins and active plugins).
    pub tools: crate::gateway::ToolRegistry,
    /// The project's plugins and their servers.
    pub plugins: crate::plugins::Host,
    /// The project's external MCP servers (connections).
    pub mcp: crate::connections::Host,
}

impl ProjectCtx {
    pub fn settings(&self) -> ProjectSettings {
        self.settings.lock().unwrap().clone()
    }
    pub fn agreement(&self) -> WorkingAgreement {
        self.agreement.lock().unwrap().clone()
    }
}

pub struct App {
    pub cfg: AppConfig,
    pub paths: AppPaths,
    pub bus: Bus,
    pub registry: Registry,
    pub broker: Broker,
    /// Questions the agents asked that a backend call waits on.
    pub questions: crate::questions::Broker,
    /// Caller token and bridge secrets.
    pub auth: Auth,
    adapters: Vec<Arc<dyn BackendAdapter>>,
    projects: Mutex<HashMap<ProjectId, Arc<ProjectCtx>>>,
    open_lock: tokio::sync::Mutex<()>,
    sessions: Mutex<HashMap<SessionId, Arc<SessionEntry>>>,
    shutdown_tx: watch::Sender<bool>,
    /// Set when [`App::shutdown`] has stopped every backend.
    stopped_tx: watch::Sender<bool>,
    /// `usage.limits` answers by backend (see [`crate::usage::limits`]).
    pub plan_limits: crate::usage::PlanCache,
    /// News for orchestrator sessions (see [`crate::plan`]).
    pub plan: crate::plan::Notices,
}

const KV_AGREEMENT_JSON: &str = "agreement.json";
const KV_AGREEMENT_HASH: &str = "agreement.hash";

impl App {
    pub fn new(cfg: AppConfig) -> Arc<App> {
        App::with_auth(cfg, Auth::generate())
    }

    /// A core whose caller token is already chosen (the server writes the token file
    /// before it listens).
    pub fn with_auth(cfg: AppConfig, auth: Auth) -> Arc<App> {
        let mut adapters: Vec<Arc<dyn BackendAdapter>> =
            vec![Arc::new(ClaudeAdapter::new(cfg.claude_bin.clone()))];
        if cfg.enable_fake {
            adapters.push(Arc::new(FakeAdapter));
        }
        let paths = AppPaths::new(cfg.data_dir.clone());
        let (shutdown_tx, _) = watch::channel(false);
        let (stopped_tx, _) = watch::channel(false);
        Arc::new(App {
            registry: Registry::new(paths.registry_file()),
            paths,
            cfg,
            bus: Bus::new(),
            broker: Broker::default(),
            questions: crate::questions::Broker::default(),
            auth,
            adapters,
            projects: Mutex::new(HashMap::new()),
            open_lock: tokio::sync::Mutex::new(()),
            sessions: Mutex::new(HashMap::new()),
            shutdown_tx,
            stopped_tx,
            plan_limits: Default::default(),
            plan: crate::plan::Notices::new(),
        })
    }

    /// Probe backends and reopen the projects that were open at the last exit.
    pub async fn start(self: &Arc<Self>) {
        for a in &self.adapters {
            a.probe().await;
        }
        for e in self.registry.load().into_iter().filter(|e| e.open) {
            if let Err(err) = self.open_project(&e.root).await {
                tracing::warn!("cannot reopen project {} at {}: {err}", e.id, e.root);
                let _ = self.registry.set_open(&e.id, false);
            }
        }
        crate::awake::start(self);
        crate::plan::start(self);
        crate::manage::start(self);
        // Hourly retention pruning.
        let app = Arc::downgrade(self);
        let mut stop = self.shutdown_rx();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3600));
            tick.tick().await;
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    _ = stop.changed() => break,
                }
                let Some(app) = app.upgrade() else { break };
                for p in app.open_projects() {
                    crate::cleanup::prune(&app, &p).await;
                }
            }
        });
    }

    pub fn shutdown_rx(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    /// Stop every backend (state is kept, sessions stay resumable) and signal the
    /// server to exit.
    pub async fn shutdown(self: &Arc<Self>, reason: &str) {
        if self.shutdown_tx.send_replace(true) {
            return;
        }
        tracing::info!("shutting down: {reason}");
        self.bus.publish::<CoreShutdown>(
            None,
            None,
            &ShutdownParams {
                reason: reason.to_string(),
            },
        );
        let all: Vec<Arc<SessionEntry>> = self.sessions.lock().unwrap().values().cloned().collect();
        futures::future::join_all(all.iter().map(|s| crate::sessions::detach(self, s))).await;
        for p in self.open_projects() {
            p.plugins.stop_all(&p);
            p.mcp.stop_all(&p);
        }
        self.stopped_tx.send_replace(true);
    }

    pub fn stopped_rx(&self) -> watch::Receiver<bool> {
        self.stopped_tx.subscribe()
    }

    /// Resolves once [`App::shutdown`] has finished.
    pub async fn wait_stopped(&self) {
        let mut rx = self.stopped_rx();
        let _ = rx.wait_for(|s| *s).await;
    }

    // ------------------------------------------------------------------ adapters

    pub fn adapter(&self, id: &BackendId) -> CoreResult<Arc<dyn BackendAdapter>> {
        self.adapters
            .iter()
            .find(|a| &a.id() == id)
            .cloned()
            .ok_or_else(|| CoreError::invalid_params(format!("unknown backend {id}")))
    }

    pub fn adapters(&self) -> &[Arc<dyn BackendAdapter>] {
        &self.adapters
    }

    pub fn backends(&self) -> Vec<BackendInfo> {
        self.adapters.iter().map(|a| a.info()).collect()
    }

    /// `backend.list`: look again for a missing backend (installed since?) and ask an
    /// installed one whether it can run a session (logged in?), then report.
    pub async fn refresh_backends(&self) -> Vec<BackendInfo> {
        for a in &self.adapters {
            if !a.info().available {
                a.probe().await;
            }
            if a.info().available {
                a.check_ready().await;
            }
        }
        self.backends()
    }

    // ------------------------------------------------------------------ projects

    pub fn project(&self, id: &ProjectId) -> CoreResult<Arc<ProjectCtx>> {
        self.projects
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| {
                CoreError::new(
                    ErrorCode::ProjectNotOpen,
                    format!("project {id} is not open"),
                )
            })
    }

    pub fn open_projects(&self) -> Vec<Arc<ProjectCtx>> {
        let mut v: Vec<_> = self.projects.lock().unwrap().values().cloned().collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }

    /// Open projects, or just one.
    pub fn projects_filtered(&self, id: Option<&ProjectId>) -> CoreResult<Vec<Arc<ProjectCtx>>> {
        match id {
            Some(id) => Ok(vec![self.project(id)?]),
            None => Ok(self.open_projects()),
        }
    }

    /// Open a checkout (idempotent).
    pub async fn open_project(self: &Arc<Self>, path: &str) -> CoreResult<Arc<ProjectCtx>> {
        let root = project::resolve_root(path)?;
        let id = project::project_id_for(&root);
        if let Ok(p) = self.project(&id) {
            return Ok(p);
        }
        let _g = self.open_lock.lock().await;
        if let Ok(p) = self.project(&id) {
            return Ok(p);
        }
        let r = root.clone();
        let (git, settings) = blocking(move || {
            project::ensure_driver_dir(&r)?;
            let settings = project::load_settings(&r);
            let git = Git::open(&r)?;
            project::apply_commit_rule(&git, settings.commit_rule)?;
            Ok((git, settings))
        })
        .await?;
        std::fs::create_dir_all(self.paths.project_dir(&id))?;
        let store = Store::open(&self.paths.events_db(&id), id.clone())?;
        let (agreement, notice) = self.load_agreement(&id, &store)?;
        let ctx = Arc::new(ProjectCtx {
            id: id.clone(),
            board: Board::new(&root),
            root: root.clone(),
            git: Arc::new(git),
            store: Arc::new(store),
            board_lock: Mutex::new(()),
            settings: Mutex::new(settings),
            agreement: Mutex::new(agreement),
            op_lock: tokio::sync::Mutex::new(()),
            tools: crate::gateway::ToolRegistry::new(),
            plugins: crate::plugins::Host::new(),
            mcp: crate::connections::Host::new(),
        });
        crate::gateway::builtins::register(&ctx.tools);
        self.registry.upsert(&id, &root, true)?;
        self.projects
            .lock()
            .unwrap()
            .insert(id.clone(), ctx.clone());
        if let Some(n) = notice {
            crate::inbox::notice(self, &ctx, "Working agreement restored", &n);
        }
        crate::permissions::recover(self, &ctx);
        crate::sessions::recover(self, &ctx);
        crate::manage::opened(self, &ctx);
        if let Err(e) = crate::cleanup::reconcile(self, &ctx).await {
            tracing::warn!("startup reconciliation of {id} failed: {e}");
            crate::inbox::notice(self, &ctx, "Startup cleanup failed", &e.to_string());
        }
        crate::cleanup::prune(self, &ctx).await;
        crate::plugins::open(self, &ctx).await;
        crate::connections::open(self, &ctx);
        {
            // Hints and model-free proposals the log already supports (spec "Audit").
            let (app, p) = (self.clone(), ctx.clone());
            tokio::spawn(async move {
                if let Err(e) = crate::audit::check_hints(&app, &p, false).await {
                    tracing::warn!(project = %p.id, "audit check at open failed: {e}");
                }
            });
        }
        let view = self.project_view(&ctx).await;
        self.bus.publish::<ProjectUpdated>(Some(&id), None, &view);
        Ok(ctx)
    }

    /// Stop the project's backends and forget it until it is opened again.
    pub async fn close_project(self: &Arc<Self>, id: &ProjectId) -> CoreResult<()> {
        let p = self.project(id)?;
        p.plugins.stop_all(&p);
        p.mcp.stop_all(&p);
        let sessions = self.sessions_of(Some(id));
        futures::future::join_all(sessions.iter().map(|s| crate::sessions::detach(self, s))).await;
        self.sessions
            .lock()
            .unwrap()
            .retain(|_, s| &s.project.id != id);
        self.projects.lock().unwrap().remove(id);
        self.registry.set_open(id, false)?;
        let mut view = self.project_view(&p).await;
        view.open = false;
        self.bus.publish::<ProjectUpdated>(Some(id), None, &view);
        Ok(())
    }

    pub async fn project_view(&self, p: &Arc<ProjectCtx>) -> Project {
        // Two git processes; run them side by side (each costs ~25 ms on Windows).
        let (g1, g2) = (p.git.clone(), p.git.clone());
        let (current_branch, has_commits) = tokio::join!(
            blocking(move || Ok(g1.current_branch().ok().flatten())),
            blocking(move || Ok(g2.has_commits().unwrap_or(false))),
        );
        let (current_branch, has_commits) =
            (current_branch.unwrap_or(None), has_commits.unwrap_or(false));
        Project {
            id: p.id.clone(),
            name: project::display_name(&p.root),
            root: util::slash(&p.root),
            data_dir: util::slash(&self.paths.project_dir(&p.id)),
            settings: p.settings(),
            current_branch,
            has_commits,
            open: true,
        }
    }

    // ------------------------------------------------------------------ agreement

    /// Load `agreement.toml`, reverting changes made behind the app's back: the core
    /// keeps its own copy and the file's hash in the event store.
    fn load_agreement(
        &self,
        id: &ProjectId,
        store: &Store,
    ) -> CoreResult<(WorkingAgreement, Option<String>)> {
        let path = self.paths.agreement_file(id);
        let file = std::fs::read_to_string(&path).ok();
        let stored: Option<WorkingAgreement> = store
            .kv_get(KV_AGREEMENT_JSON)?
            .and_then(|j| serde_json::from_str(&j).ok());
        let stored_hash = store.kv_get(KV_AGREEMENT_HASH)?;
        let (agreement, notice) = match (file, stored) {
            (Some(text), Some(a)) => {
                if stored_hash.as_deref() == Some(hash(&text).as_str()) {
                    (a, None)
                } else {
                    (a, Some(format!("{} was changed outside the app; the last version saved in the app was restored.", util::slash(&path))))
                }
            }
            (None, Some(a)) => (
                a,
                Some(format!(
                    "{} was missing and has been restored.",
                    util::slash(&path)
                )),
            ),
            (Some(text), None) => match agreement::parse_file(&text) {
                Ok(a) => (a, None),
                Err(e) => (
                    WorkingAgreement::default(),
                    Some(format!(
                        "{} could not be read ({e}); defaults are used.",
                        util::slash(&path)
                    )),
                ),
            },
            (None, None) => (WorkingAgreement::default(), None),
        };
        self.write_agreement(id, store, &agreement)?;
        Ok((agreement, notice))
    }

    fn write_agreement(
        &self,
        id: &ProjectId,
        store: &Store,
        a: &WorkingAgreement,
    ) -> CoreResult<()> {
        let text = agreement::render_file(a)?;
        let path = self.paths.agreement_file(id);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            project::write_atomic(&path, &text)?;
        }
        store.kv_set(KV_AGREEMENT_JSON, &serde_json::to_string(a)?)?;
        store.kv_set(KV_AGREEMENT_HASH, &hash(&text))?;
        Ok(())
    }

    /// Replace the agreement (user action).
    pub fn set_agreement(
        &self,
        p: &ProjectCtx,
        mut a: WorkingAgreement,
    ) -> CoreResult<WorkingAgreement> {
        // Only user rules can be stored; protected rules are always added by `compile`.
        a.rules
            .retain(|r| r.source != driver_proto::RuleSource::Protected);
        for r in a.rules.iter_mut() {
            r.source = driver_proto::RuleSource::User;
        }
        for o in a.cards.values_mut() {
            o.rules
                .retain(|r| r.source != driver_proto::RuleSource::Protected);
            for r in o.rules.iter_mut() {
                r.source = driver_proto::RuleSource::Card;
            }
        }
        self.write_agreement(&p.id, &p.store, &a)?;
        *p.agreement.lock().unwrap() = a.clone();
        crate::sessions::recompile(self, p);
        self.record(p, None, EventData::AgreementChanged { preset: a.preset });
        self.bus.publish::<AgreementUpdated>(
            Some(&p.id),
            None,
            &driver_proto::notifications::AgreementParams {
                project_id: p.id.clone(),
                agreement: a.clone(),
            },
        );
        Ok(a)
    }

    /// Tamper check before the agreement is used: revert out-of-band edits.
    pub fn check_agreement(&self, p: &ProjectCtx) {
        let path = self.paths.agreement_file(&p.id);
        let text = std::fs::read_to_string(&path).ok();
        let expected = p.store.kv_get(KV_AGREEMENT_HASH).ok().flatten();
        if text.as_deref().map(hash) != expected {
            let a = p.agreement();
            if let Err(e) = self.write_agreement(&p.id, &p.store, &a) {
                tracing::error!("cannot restore {}: {e}", path.display());
            }
            crate::inbox::notice(
                self,
                p,
                "Working agreement restored",
                &format!("{} was changed outside the app; the last version saved in the app was restored.", util::slash(&path)),
            );
        }
    }

    // ------------------------------------------------------------------ sessions

    pub fn session(&self, id: &SessionId) -> CoreResult<Arc<SessionEntry>> {
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| CoreError::not_found(format!("session {id}")))
    }

    pub fn add_session(&self, s: Arc<SessionEntry>) {
        self.sessions.lock().unwrap().insert(s.id.clone(), s);
    }

    pub fn sessions_of(&self, project: Option<&ProjectId>) -> Vec<Arc<SessionEntry>> {
        let mut v: Vec<_> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| project.is_none_or(|p| &s.project.id == p))
            .cloned()
            .collect();
        v.sort_by_key(|s| s.snapshot().created);
        v
    }

    /// The project's sessions that `keep` picks by their unlocked fields, in no order.
    /// Unlike [`App::sessions_of`] it locks no session record, so a state hook (which
    /// runs with its session's record locked) may call it.
    pub fn sessions_where(
        &self,
        project: &ProjectId,
        keep: impl Fn(&SessionEntry) -> bool,
    ) -> Vec<Arc<SessionEntry>> {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| &s.project.id == project && keep(s))
            .cloned()
            .collect()
    }

    // ------------------------------------------------------------------ events

    /// The image blob store (`<root>/blobs`).
    pub fn blobs(&self) -> crate::blobs::Blobs {
        crate::blobs::Blobs::new(self.paths.blobs_dir())
    }

    /// Append to the project's event log and notify subscribers.
    pub fn record(
        &self,
        p: &ProjectCtx,
        session: Option<&SessionId>,
        data: EventData,
    ) -> Option<Event> {
        match p.store.append(session, data) {
            Ok(ev) => {
                self.bus.publish::<EventAppended>(
                    Some(&p.id),
                    session,
                    &EventParams { event: ev.clone() },
                );
                Some(ev)
            }
            Err(e) => {
                tracing::error!("cannot record event in {}: {e}", p.id);
                None
            }
        }
    }

    pub fn publish_card(&self, p: &ProjectCtx, card: &Card) {
        self.bus.publish::<CardUpdated>(
            Some(&p.id),
            None,
            &CardParams {
                project_id: p.id.clone(),
                card: card.clone(),
            },
        );
    }

    /// Move a card to the end of another column (no-op when it is already there).
    pub fn move_card(
        &self,
        p: &ProjectCtx,
        id: &CardId,
        to: CardState,
        reason: &str,
    ) -> CoreResult<Card> {
        self.move_card_to(p, id, to, None, reason)
    }

    /// Move a card to `to` at `index` within the column (see [`Board::move_to`]).
    /// Records `card_moved` when the column changes; publishes every rewritten card.
    ///
    /// [`Board::move_to`]: crate::board::Board::move_to
    pub fn move_card_to(
        &self,
        p: &ProjectCtx,
        id: &CardId,
        to: CardState,
        index: Option<usize>,
        reason: &str,
    ) -> CoreResult<Card> {
        let (from, card, others) = {
            let _g = p.board_lock.lock().unwrap();
            let card = p.board.get(id)?;
            if card.state == to && index.is_none() {
                return Ok(card);
            }
            let from = card.state;
            let (card, others) = p.board.move_and_renumber(id, to, index)?;
            (from, card, others)
        };
        if from != to {
            self.record(
                p,
                None,
                EventData::CardMoved {
                    card_id: id.clone(),
                    from,
                    to,
                    reason: Some(reason.to_string()),
                },
            );
        }
        for c in &others {
            self.publish_card(p, c);
        }
        self.publish_card(p, &card);
        if from != to {
            crate::manage::card_moved(self, p, &card, from, to);
        }
        Ok(card)
    }

    /// Like [`App::move_card`] but only logs failures (the card may have been deleted).
    pub fn move_card_quiet(
        &self,
        p: &ProjectCtx,
        id: Option<&CardId>,
        to: CardState,
        reason: &str,
    ) {
        if let Some(id) = id {
            if let Err(e) = self.move_card(p, id, to, reason) {
                tracing::warn!("cannot move card {id} to {}: {e}", to.as_str());
            }
        }
    }

    pub fn add_inbox_failure(
        &self,
        p: &ProjectCtx,
        session: &SessionId,
        card: Option<&CardId>,
        error: &str,
    ) {
        let mut item = crate::inbox::new_item(p, InboxKind::SessionFailed, "Session failed");
        item.detail = error.to_string();
        item.session_id = Some(session.clone());
        item.card_id = card.cloned();
        item.actions = vec![
            driver_proto::InboxAction::Resume,
            driver_proto::InboxAction::Dismiss,
        ];
        crate::inbox::add(self, p, item);
    }
}

/// Hex FNV-1a of a text (change detection, not security).
pub fn hash(text: &str) -> String {
    format!("{:016x}", project::fnv1a(text.as_bytes()))
}

/// The worktree directory of a session.
pub fn worktree_dir(app: &App, p: &ProjectCtx, sid: &SessionId) -> PathBuf {
    app.paths.worktree(&p.id, sid.as_str())
}

pub fn path_str(p: &Path) -> String {
    util::slash(p)
}
