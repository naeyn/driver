//! The shell's mirror of core state: a snapshot on project open, then `CoreEvent`s applied on
//! top. Nothing here is decided by the shell; every mutation goes through `CoreClient` and comes
//! back as an event.

use std::sync::Arc;

use gpui_kit::*;

use crate::core::*;

/// Store events views subscribe to. Transcript events are forwarded rather than stored: the
/// session view owns its transcript model and fetches history on open.
#[derive(Clone, Debug)]
pub enum StoreEvent {
    ProjectOpened,
    /// Live transcript events of one session (see `CoreEvent::Transcript`).
    Transcript { session_id: SessionId, seq: i64, meta: EventMeta, events: Vec<TranscriptEvent> },
    /// Notifications may have been missed; views refetch their own data (transcript after the
    /// last seen seq, the diff of an open review).
    Resynced,
    /// The agreement changed (another client, or this one).
    AgreementUpdated,
    /// The folder the user opened is not a git repository (see `Store::not_git`); the welcome
    /// view offers `git init`.
    NotAGitRepo,
    /// A git operation was refused before anything changed; shown as a dialog. `changeset`: the
    /// changeset it was about (a merge refused for conflicts offers "Resolve in session").
    GitRefusal { what: String, message: String, refusal: GitRefusal, changeset: Option<ChangesetId> },
    Notice { level: NoticeLevel, text: String },
    /// A plugin's server restarted with new code: its open panels fetch their content again.
    PanelReload { plugin: String },
    /// The agent called a plugin tool: that plugin's panels get `tool-input` and `tool-result`.
    PanelToolResult(PanelToolResult),
    /// A panel offered text for a session's message field (never sent by itself).
    SessionDraft { session_id: Option<SessionId>, plugin: String, panel: Option<String>, text: String },
    /// Skills, guidelines, checks or the manual guide changed: views showing them refetch.
    InstructionsChanged,
    /// An import session's results are ready for confirmation.
    InitOutcome,
    /// A changeset's review guide was written or failed: its review refetches the guide.
    ReviewGuideDone { changeset_id: ChangesetId, error: Option<String> },
}

pub struct Store {
    core: Arc<dyn CoreClient>,
    pub recent: Vec<RecentProject>,
    pub project: Option<ProjectInfo>,
    pub cards: Vec<Card>,
    /// Sessions of the project, without the quick chats (those are in `quick`).
    pub sessions: Vec<Session>,
    pub changesets: Vec<Changeset>,
    pub inbox: Vec<InboxItem>,
    /// The project's quick chats (active and archived).
    pub quick: QuickChats,
    pub opening: bool,
    /// The last folder opened is not a git repository (welcome view: offer `git init`).
    pub not_git: Option<std::path::PathBuf>,
    /// Claude Code cannot run on this machine (not found), with what to do. Checked on start and
    /// whenever a core becomes reachable.
    pub backend_problem: Option<String>,
    pub connection: Connection,
    /// Plugins of the open project (`plugin.list`, then `plugin.updated` / `plugin.removed`).
    pub plugins: Vec<PluginInfo>,
    /// The personal plugin library, refetched with the plugins.
    pub library: Vec<LibraryPlugin>,
    /// External MCP servers the open project sees (`mcp.list`, then `mcp.updated` /
    /// `mcp.removed`). No secret values, only names and whether each is set.
    pub mcp: Vec<McpServerInfo>,
    /// Import results waiting for the user's confirmation, by import session.
    pub init_outcomes: std::collections::HashMap<SessionId, audit::InitOutcome>,
    /// Bumped on every `InstructionsChanged`; views that cache skills, checks or guidelines
    /// compare it to refetch.
    pub instructions_rev: u64,
    /// Where the project's init (import from Claude Code history) stands (`init.status`, then
    /// `init.updated`).
    pub init_status: InitStatusInfo,
    /// Changesets whose "Resolve in session" call is out (see [`Store::is_resolving`]).
    pub resolving: std::collections::HashSet<ChangesetId>,
    /// The last merge the review view sent: a `dirty_overlap` refusal offers to send it
    /// again with the user's edits stashed.
    pub last_merge: Option<PendingMerge>,
    /// The `/btw` side question of each session (one at a time; see [`Store::ask_btw`]).
    pub btw: std::collections::HashMap<SessionId, BtwCard>,
    /// `btw.done` answers that arrived before their `session.btw` call returned the id.
    btw_early: Vec<BtwAnswer>,
    btw_seq: u64,
    /// The project manager's reports, newest first (`events.query`, then `manager_report`
    /// events as they come).
    pub manager_reports: Vec<ManagerReport>,
    _events: Task<()>,
}

/// A `/btw` side question shown above a session's message field until dismissed; a new
/// question replaces it.
#[derive(Clone, Debug)]
pub struct BtwCard {
    pub question: String,
    /// The core's id, once `session.btw` returned.
    pub btw_id: Option<String>,
    /// `None` while the answer is being written.
    pub answer: Option<BtwAnswer>,
    /// Which ask this is (a reply to an older one is dropped).
    seq: u64,
}

/// How long the card waits for `btw.done` (the core gives up after five minutes and answers
/// with an error; this covers a lost notification).
const BTW_WAIT: std::time::Duration = std::time::Duration::from_secs(330);

impl EventEmitter<StoreEvent> for Store {}

impl Store {
    pub fn new(core: Arc<dyn CoreClient>, cx: &mut Context<Self>) -> Self {
        let rx = core.subscribe();
        let events = cx.spawn(async move |this, cx| {
            while let Ok(first) = rx.recv().await {
                // Drain whatever else is queued so a burst of deltas costs one notify.
                let mut batch = vec![first];
                while let Ok(ev) = rx.try_recv() {
                    batch.push(ev);
                }
                if this.update(cx, |store, cx| store.apply_all(batch, cx)).is_err() {
                    break;
                }
            }
        });
        let connection = core.connection();
        let this = Self {
            core,
            recent: Vec::new(),
            project: None,
            cards: Vec::new(),
            sessions: Vec::new(),
            changesets: Vec::new(),
            inbox: Vec::new(),
            quick: QuickChats::default(),
            opening: false,
            not_git: None,
            backend_problem: None,
            connection,
            plugins: Vec::new(),
            library: Vec::new(),
            mcp: Vec::new(),
            init_outcomes: Default::default(),
            instructions_rev: 0,
            init_status: Default::default(),
            resolving: Default::default(),
            last_merge: None,
            btw: Default::default(),
            btw_early: Vec::new(),
            btw_seq: 0,
            manager_reports: Vec::new(),
            _events: events,
        };
        this.refresh_recent(cx);
        this
    }

    /// Reloads the recent-projects list and the backend check (on start, and when a core becomes
    /// reachable).
    pub fn refresh_recent(&self, cx: &mut Context<Self>) {
        let backends = self.core.backends();
        cx.spawn(async move |this, cx| {
            if let Ok(list) = backends.await {
                let problem = list.iter().find(|b| b.backend == Backend::ClaudeCode).and_then(|b| b.problem());
                this.update(cx, |s, cx| {
                    s.backend_problem = problem;
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
        let fut = self.core.recent_projects();
        cx.spawn(async move |this, cx| {
            if let Ok(recent) = fut.await {
                this.update(cx, |s, cx| {
                    s.recent = recent;
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    pub fn core(&self) -> Arc<dyn CoreClient> {
        self.core.clone()
    }

    pub fn open_project(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        let fut = self.core.open_project(path.clone());
        self.finish_open(path, fut, "Could not open project", cx);
    }

    /// `git init` a folder the core refused as "not a git repository", then open it.
    pub fn init_git(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        let fut = self.core.init_git(path.clone());
        self.finish_open(path, fut, "Could not initialize git", cx);
    }

    fn finish_open(&mut self, path: std::path::PathBuf, fut: CoreResult<ProjectSnapshot>, failed: &'static str, cx: &mut Context<Self>) {
        self.opening = true;
        self.not_git = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = fut.await;
            this.update(cx, |s, cx| {
                s.opening = false;
                match res {
                    // The snapshot also arrives as `CoreEvent::ProjectOpened`; applying it twice
                    // is harmless and keeps the open path independent of event delivery.
                    Ok(snap) => s.apply_snapshot(snap, cx),
                    Err(e) if e.downcast_ref::<CoreError>().is_some_and(|c| c.code == NOT_A_GIT_REPO) => {
                        s.not_git = Some(path);
                        cx.emit(StoreEvent::NotAGitRepo);
                    }
                    Err(e) => s.error(format!("{failed}: {e:#}"), cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Forget a declined `git init` offer.
    pub fn dismiss_not_git(&mut self, cx: &mut Context<Self>) {
        if self.not_git.take().is_some() {
            cx.notify();
        }
    }

    fn apply_snapshot(&mut self, snap: ProjectSnapshot, cx: &mut Context<Self>) {
        let changed = self.project.as_ref().map(|p| &p.id) != snap.project.as_ref().map(|p| &p.id);
        self.project = snap.project;
        self.cards = snap.cards;
        self.sessions = snap.sessions.into_iter().filter(|s| !s.is_quick()).collect();
        self.changesets = snap.changesets;
        self.inbox = snap.inbox;
        self.quick = snap.quick;
        if changed {
            self.plugins.clear();
            self.mcp.clear();
            self.init_outcomes.clear();
            self.btw.clear();
            self.btw_early.clear();
            self.init_status = InitStatusInfo::default();
            self.manager_reports.clear();
            cx.emit(StoreEvent::ProjectOpened);
        }
        self.refresh_plugins(cx);
        self.refresh_mcp(cx);
        self.refresh_init(cx);
        self.refresh_manager_reports(cx);
    }

    /// Refetches the project manager's reports. Merged into what is there, so live reports that
    /// arrived meanwhile stay.
    pub fn refresh_manager_reports(&self, cx: &mut Context<Self>) {
        if self.project.is_none() {
            return;
        }
        let fut = self.core.manager_reports();
        cx.spawn(async move |this, cx| {
            let reports = fut.await;
            this.update(cx, |s, cx| {
                match reports {
                    Ok(list) => crate::model::manager::merge_reports(&mut s.manager_reports, list),
                    Err(e) if is_unsupported(&e) => {}
                    Err(e) => s.report("Loading the manager's reports", &e, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Refetches the project's external MCP servers.
    pub fn refresh_mcp(&self, cx: &mut Context<Self>) {
        if self.project.is_none() {
            return;
        }
        let servers = self.core.mcp_servers();
        cx.spawn(async move |this, cx| {
            let servers = servers.await;
            this.update(cx, |s, cx| {
                match servers {
                    Ok(list) => s.mcp = list,
                    // A core without connections: none, no error.
                    Err(e) if is_unsupported(&e) => {}
                    Err(e) => s.report("Loading MCP servers", &e, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Refetches the init state, and the waiting outcome when there is one (an import that
    /// finished while the shell was closed).
    pub fn refresh_init(&self, cx: &mut Context<Self>) {
        if self.project.is_none() {
            return;
        }
        let status = self.core.init_status();
        let core = self.core.clone();
        cx.spawn(async move |this, cx| {
            let Ok(status) = status.await else { return };
            let outcome = if status.state == InitState::OutcomeReady { core.init_outcome().await.ok() } else { None };
            this.update(cx, |s, cx| {
                s.init_status = status;
                if let Some(InitOutcomeState { session_id: Some(sid), outcome: Some(o), applied: false }) = outcome {
                    s.init_outcomes.insert(sid, o);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Refetches the project's plugins and the library (not part of the project snapshot).
    pub fn refresh_plugins(&self, cx: &mut Context<Self>) {
        if self.project.is_none() {
            return;
        }
        let plugins = self.core.plugins();
        let library = self.core.plugin_library();
        cx.spawn(async move |this, cx| {
            let (plugins, library) = (plugins.await, library.await);
            this.update(cx, |s, cx| {
                match plugins {
                    Ok(p) => s.plugins = p,
                    // A core without plugin support: no plugins, no error.
                    Err(e) if is_unsupported(&e) => {}
                    Err(e) => s.report("Loading plugins", &e, cx),
                }
                if let Ok(l) = library {
                    s.library = l;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Refetches only the library (after promote / add / update).
    pub fn refresh_library(&self, cx: &mut Context<Self>) {
        let library = self.core.plugin_library();
        cx.spawn(async move |this, cx| {
            if let Ok(l) = library.await {
                this.update(cx, |s, cx| {
                    s.library = l;
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn apply_all(&mut self, batch: Vec<CoreEvent>, cx: &mut Context<Self>) {
        let mut dirty = false;
        for ev in batch {
            dirty |= self.apply(ev, cx);
        }
        if dirty {
            cx.notify();
        }
    }

    /// Applies one event; returns whether mirrored state changed.
    fn apply(&mut self, ev: CoreEvent, cx: &mut Context<Self>) -> bool {
        fn upsert<T>(list: &mut Vec<T>, item: T, same: impl Fn(&T, &T) -> bool) {
            match list.iter().position(|x| same(x, &item)) {
                Some(i) => list[i] = item,
                None => list.push(item),
            }
        }
        match ev {
            CoreEvent::ProjectOpened(snap) => self.apply_snapshot(snap, cx),
            CoreEvent::ProjectUpdated(p) => self.project = Some(p),
            CoreEvent::CardUpserted(c) => upsert(&mut self.cards, c, |a, b| a.id == b.id),
            CoreEvent::CardRemoved(id) => self.cards.retain(|c| c.id != id),
            // Quick chats are kept apart: not in the Sessions list, the board or the counts.
            CoreEvent::SessionUpserted(s) if s.is_quick() => self.quick.upsert(s),
            CoreEvent::SessionUpserted(s) => upsert(&mut self.sessions, s, |a, b| a.id == b.id),
            CoreEvent::ChangesetUpserted(c) => upsert(&mut self.changesets, c, |a, b| a.id == b.id),
            CoreEvent::ChangesetRemoved(id) => self.changesets.retain(|c| c.id != id),
            CoreEvent::InboxUpserted(i) => upsert(&mut self.inbox, i, |a, b| a.id == b.id),
            CoreEvent::InboxRemoved(id) => self.inbox.retain(|i| i.id != id),
            CoreEvent::Transcript { session_id, seq, meta, events } => {
                cx.emit(StoreEvent::Transcript { session_id, seq, meta, events });
                return false;
            }
            CoreEvent::Connection(c) => {
                let reached = matches!(c, Connection::Connected { .. }) && !matches!(self.connection, Connection::Connected { .. });
                self.connection = c;
                if reached && self.project.is_none() {
                    self.refresh_recent(cx);
                }
            }
            CoreEvent::Resynced => {
                self.refresh_plugins(cx);
                self.refresh_mcp(cx);
                self.refresh_init(cx);
                self.refresh_manager_reports(cx);
                cx.emit(StoreEvent::Resynced);
                return false;
            }
            CoreEvent::PluginUpserted(p) => {
                let p = *p;
                let in_library = p.library.as_ref().is_some_and(|l| l.in_library);
                upsert(&mut self.plugins, p, |a, b| a.name == b.name);
                if in_library {
                    self.refresh_library(cx);
                }
            }
            CoreEvent::PluginRemoved(name) => {
                self.plugins.retain(|p| p.name != name);
                self.refresh_library(cx);
            }
            CoreEvent::McpUpserted(s) => upsert(&mut self.mcp, *s, |a, b| a.name == b.name),
            CoreEvent::McpRemoved(name) => self.mcp.retain(|s| s.name != name),
            CoreEvent::PanelReload { plugin } => {
                cx.emit(StoreEvent::PanelReload { plugin });
                return false;
            }
            CoreEvent::PanelToolResult(r) => {
                cx.emit(StoreEvent::PanelToolResult(r));
                return false;
            }
            CoreEvent::SessionDraft { session_id, plugin, panel, text } => {
                cx.emit(StoreEvent::SessionDraft { session_id, plugin, panel, text });
                return false;
            }
            CoreEvent::InstructionsChanged => {
                self.instructions_rev += 1;
                cx.emit(StoreEvent::InstructionsChanged);
            }
            CoreEvent::InitOutcome { session_id, outcome } => {
                self.init_outcomes.insert(session_id.clone(), *outcome);
                cx.emit(StoreEvent::InitOutcome);
            }
            CoreEvent::InitStatus(status) => self.init_status = status,
            CoreEvent::ReviewGuideDone { changeset_id, error } => {
                cx.emit(StoreEvent::ReviewGuideDone { changeset_id, error });
                return false;
            }
            CoreEvent::BtwDone(a) => {
                match self.btw.values_mut().find(|c| c.btw_id.as_deref() == Some(a.btw_id.as_str())) {
                    Some(card) => card.answer = Some(a),
                    None => {
                        self.btw_early.push(a);
                        if self.btw_early.len() > 16 {
                            self.btw_early.remove(0);
                        }
                        return false;
                    }
                }
            }
            CoreEvent::ChecksUpdated { changeset_id, revision, running, results } => match changeset_id {
                Some(id) => {
                    if !apply_checks(&mut self.changesets, &id, revision, running, results) {
                        return false;
                    }
                }
                // The user's checkout: the Checks view shows the last results.
                None => {
                    self.instructions_rev += 1;
                    cx.emit(StoreEvent::InstructionsChanged);
                }
            },
            CoreEvent::ProposalUpdated(p) => {
                apply_proposal(&mut self.inbox, &p);
                self.instructions_rev += 1;
                cx.emit(StoreEvent::InstructionsChanged);
            }
            CoreEvent::AgreementUpdated(a) => {
                let _ = a;
                cx.emit(StoreEvent::AgreementUpdated);
                return false;
            }
            CoreEvent::Notice { level, text } => {
                cx.emit(StoreEvent::Notice { level, text });
                return false;
            }
            CoreEvent::ManagerReport(r) => crate::model::manager::merge_reports(&mut self.manager_reports, [r]),
        }
        true
    }

    pub fn notice(&mut self, level: NoticeLevel, text: impl Into<String>, cx: &mut Context<Self>) {
        cx.emit(StoreEvent::Notice { level, text: text.into() });
    }

    pub fn error(&mut self, text: String, cx: &mut Context<Self>) {
        cx.emit(StoreEvent::Notice { level: NoticeLevel::Error, text });
    }

    /// Reports a failed core call: git refusals as a dialog, everything else as a notice.
    pub fn report(&mut self, what: &str, e: &anyhow::Error, cx: &mut Context<Self>) {
        self.report_for(what, e, None, cx)
    }

    /// [`Store::report`] for a call about one changeset: its refusal dialog can act on it.
    pub fn report_for(&mut self, what: &str, e: &anyhow::Error, changeset: Option<ChangesetId>, cx: &mut Context<Self>) {
        match e.downcast_ref::<CoreError>() {
            Some(CoreError { refusal: Some(r), message, .. }) => {
                cx.emit(StoreEvent::GitRefusal { what: what.to_string(), message: message.clone(), refusal: r.clone(), changeset })
            }
            _ => self.error(format!("{what} failed: {e:#}"), cx),
        }
    }

    /// Shows a refusal the shell found itself (the same dialog as a core refusal).
    pub fn refusal(&mut self, what: &str, refusal: GitRefusal, changeset: Option<ChangesetId>, cx: &mut Context<Self>) {
        cx.emit(StoreEvent::GitRefusal { what: what.to_string(), message: refusal.message.clone(), refusal, changeset })
    }

    /// The changeset is being brought up to date in its session: "Resolve in session" is on its
    /// way to the core, or the changeset still conflicts while its session works on it.
    /// `/btw`: asks the core a side question about `session` (`session.btw`); the card shows
    /// a spinner until the answer arrives. Replaces the session's previous card.
    pub fn ask_btw(&mut self, session: SessionId, question: String, cx: &mut Context<Self>) {
        let fut = self.core.session_btw(session.clone(), question.clone());
        self.btw_seq += 1;
        let seq = self.btw_seq;
        self.btw.insert(session.clone(), BtwCard { question, btw_id: None, answer: None, seq });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = fut.await;
            this.update(cx, |s, cx| {
                let Some(card) = s.btw.get_mut(&session).filter(|c| c.seq == seq) else { return };
                match res {
                    Ok(id) => {
                        if let Some(i) = s.btw_early.iter().position(|a| a.btw_id == id) {
                            card.answer = Some(s.btw_early.remove(i));
                        }
                        card.btw_id = Some(id.clone());
                        if card.answer.is_none() {
                            s.expire_btw(session, id, cx);
                        }
                    }
                    Err(e) => {
                        card.answer = Some(BtwAnswer {
                            btw_id: String::new(),
                            session_id: session,
                            text: String::new(),
                            cost_usd: 0.0,
                            error: Some(format!("{e:#}")),
                        })
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Gives up on `btw_id` after [`BTW_WAIT`] if no answer came.
    fn expire_btw(&self, session: SessionId, btw_id: String, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(BTW_WAIT).await;
            this.update(cx, |s, cx| {
                let Some(card) = s.btw.get_mut(&session) else { return };
                if card.btw_id.as_deref() == Some(btw_id.as_str()) && card.answer.is_none() {
                    card.answer = Some(BtwAnswer {
                        btw_id,
                        session_id: session,
                        text: String::new(),
                        cost_usd: 0.0,
                        error: Some("No answer arrived.".into()),
                    });
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn dismiss_btw(&mut self, session: &str, cx: &mut Context<Self>) {
        if self.btw.remove(session).is_some() {
            cx.notify();
        }
    }

    pub fn is_resolving(&self, cs: &Changeset) -> bool {
        resolving_in(&self.resolving, &self.sessions, cs)
    }

    /// "Resolve in session" applies: the changeset conflicts with the base branch, it has a
    /// session, and nothing is resolving it yet.
    pub fn can_resolve(&self, cs: &Changeset) -> bool {
        needs_update(cs) && cs.session_id.is_some() && !self.is_resolving(cs)
    }

    // ---- lookups -----------------------------------------------------------------------------

    pub fn card(&self, id: &str) -> Option<&Card> {
        self.cards.iter().find(|c| c.id == id)
    }

    /// A session or quick chat by id.
    pub fn session(&self, id: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id).or_else(|| self.quick.find(id))
    }

    /// Whether `id` is one of the project's quick chats.
    pub fn is_quick_chat(&self, id: &str) -> bool {
        self.quick.find(id).is_some()
    }

    pub fn changeset(&self, id: &str) -> Option<&Changeset> {
        self.changesets.iter().find(|c| c.id == id)
    }

    pub fn changeset_for_session(&self, session: &str) -> Option<&Changeset> {
        self.changesets.iter().find(|c| c.session_id.as_deref() == Some(session))
    }

    pub fn permission_for_session(&self, session: &str) -> Option<(&InboxItem, &PermissionRequest)> {
        self.inbox.iter().find_map(|i| match &i.kind {
            InboxKind::Permission(p) if p.session_id == session => Some((i, p)),
            _ => None,
        })
    }

    /// The open question the session's agent waits on (the oldest, if it asked more than one).
    pub fn question_for_session(&self, session: &str) -> Option<(&InboxItem, &QuestionRequest)> {
        self.inbox.iter().find_map(|i| match &i.kind {
            InboxKind::Question(q) if q.session_id.0 == session => Some((i, q.as_ref())),
            _ => None,
        })
    }

    pub fn question_count(&self) -> usize {
        self.inbox.iter().filter(|i| matches!(i.kind, InboxKind::Question(_))).count()
    }

    pub fn review_count(&self) -> usize {
        self.changesets.len()
    }

    pub fn inbox_count(&self) -> usize {
        self.inbox.len()
    }

    /// The window title: what the project's sessions (and quick chat) need from you.
    pub fn window_title(&self) -> String {
        window_title(self.sessions.iter().chain(self.quick.active.as_ref()))
    }

    pub fn permission_count(&self) -> usize {
        self.inbox.iter().filter(|i| matches!(i.kind, InboxKind::Permission(_))).count()
    }

    pub fn plugin(&self, name: &str) -> Option<&PluginInfo> {
        self.plugins.iter().find(|p| p.name == name)
    }

    /// Panels of active plugins, in plugin order.
    pub fn panels(&self) -> Vec<(String, driver_proto::gateway::PanelDecl)> {
        self.plugins
            .iter()
            .filter(|p| p.state == PluginState::Active)
            .flat_map(|p| p.manifest.iter().flat_map(|m| m.panels.iter().map(|d| (p.name.clone(), d.clone()))))
            .collect()
    }

    /// Cards a session wrote (reverse mode, import), oldest first.
    pub fn cards_created_by(&self, session: &str) -> Vec<&Card> {
        self.cards.iter().filter(|c| c.created_by_session.as_deref() == Some(session)).collect()
    }
}

/// Applies `checks.updated` to its changeset. A notification about an older revision than the
/// changeset's current one is stale and ignored. Returns whether anything changed.
pub fn apply_checks(changesets: &mut [Changeset], id: &str, revision: Option<u32>, running: bool, results: Option<Vec<audit::CheckResult>>) -> bool {
    let Some(c) = changesets.iter_mut().find(|c| c.id == id) else { return false };
    if revision.is_some_and(|r| r < c.revision) {
        return false;
    }
    c.checks_running = running;
    if let Some(results) = results {
        c.audit_checks = Some(results);
        c.checks_revision = revision.or(Some(c.revision));
    }
    true
}

/// Applies `proposal.updated` to the inbox: a pending proposal's item shows the new version;
/// a decided one leaves the inbox.
pub fn apply_proposal(inbox: &mut Vec<InboxItem>, p: &audit::Proposal) {
    let is_it = |i: &InboxItem| matches!(&i.kind, InboxKind::Proposal(x) if x.id == p.id);
    if p.state != audit::ProposalState::Pending {
        inbox.retain(|i| !is_it(i));
        return;
    }
    for i in inbox.iter_mut().filter(|i| is_it(i)) {
        i.kind = InboxKind::Proposal(Box::new(p.clone()));
    }
}

/// Whether a changeset's project checks ran on its current revision (otherwise the results
/// shown are from an older revision, or there are none).
pub fn checks_current(c: &Changeset) -> bool {
    c.audit_checks.is_some() && c.checks_revision.is_none_or(|r| r == c.revision)
}

/// The core does not implement the method (an older core); callers treat it as "no data".
pub fn is_unsupported(e: &anyhow::Error) -> bool {
    e.downcast_ref::<CoreError>().is_some_and(|c| c.code == -32601)
}

/// Runs a core call from a view and hands the result back to it on the main thread. Errors go to
/// the store as an error notice (shown as a notification) and `then` is not called.
pub fn call<V: 'static, T: 'static>(
    store: &Entity<Store>,
    cx: &mut Context<V>,
    what: &'static str,
    fut: CoreResult<T>,
    then: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
) {
    let store = store.downgrade();
    cx.spawn(async move |this, cx| {
        match fut.await {
            Ok(v) => {
                this.update(cx, |view, cx| then(view, v, cx)).ok();
            }
            Err(e) => {
                store.update(cx, |s, cx| s.report(what, &e, cx)).ok();
            }
        }
    })
    .detach();
}

/// Like [`call`], with `failed` run on the view after the error was reported.
pub fn call_or<V: 'static, T: 'static>(
    store: &Entity<Store>,
    cx: &mut Context<V>,
    what: &'static str,
    fut: CoreResult<T>,
    then: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
    failed: impl FnOnce(&mut V, &anyhow::Error, &mut Context<V>) + 'static,
) {
    let store = store.downgrade();
    cx.spawn(async move |this, cx| match fut.await {
        Ok(v) => {
            this.update(cx, |view, cx| then(view, v, cx)).ok();
        }
        Err(e) => {
            store.update(cx, |s, cx| s.report(what, &e, cx)).ok();
            this.update(cx, |view, cx| failed(view, &e, cx)).ok();
        }
    })
    .detach();
}

/// "Resolve in session" (`review.resolve_conflicts`): sends a changeset that no longer merges
/// cleanly back to its session with a prepared message (base branch, conflicting files, what
/// to do). The changeset counts as resolving while the call is out; a refusal is reported as
/// usual; `then` gets the session. Nothing happens while a call for it is already out.
pub fn resolve_in_session<V: 'static>(
    store: &Entity<Store>,
    changeset: ChangesetId,
    window: &mut Window,
    cx: &mut Context<V>,
    then: impl FnOnce(&mut V, SessionId, &mut Window, &mut Context<V>) + 'static,
) {
    let fut = store.update(cx, |s, cx| {
        if !s.resolving.insert(changeset.clone()) {
            return None;
        }
        cx.notify();
        Some(s.core.resolve_conflicts(changeset.clone(), None))
    });
    let Some(fut) = fut else { return };
    let store = store.downgrade();
    cx.spawn_in(window, async move |this, cx| {
        let r = fut.await;
        store
            .update(cx, |s, cx| {
                s.resolving.remove(&changeset);
                if let Err(e) = &r {
                    s.report("Resolve in session", e, cx);
                }
                cx.notify();
            })
            .ok();
        if let Ok(session) = r {
            this.update_in(cx, |view, window, cx| then(view, session, window, cx)).ok();
        }
    })
    .detach();
}

/// A merge as the review view sends it: style, commit message, and the cards the session
/// created that the user marked "done with this merge".
#[derive(Clone, Debug)]
pub struct PendingMerge {
    pub changeset: ChangesetId,
    pub style: MergeStyle,
    pub message: Option<String>,
    pub done_cards: Vec<CardId>,
}

/// After a merge went through: the cards marked "done with this merge" move to done.
pub fn finish_merge<V: 'static>(store: &Entity<Store>, m: &PendingMerge, cx: &mut Context<V>) {
    if let Some(text) = crate::model::board::unblocked_notice(&store.read(cx).cards, &m.done_cards) {
        store.update(cx, |s, cx| s.notice(NoticeLevel::Info, text, cx));
    }
    for id in &m.done_cards {
        let fut = store.read(cx).core().move_card(id.clone(), Column::Done, 0);
        call(store, cx, "Moving a card to done", fut, |_, _, _| {});
    }
}

/// The cards a session created that nobody started yet (ready or backlog): the review of its
/// changeset offers to mark them done with the merge.
pub fn created_not_started<'a>(cards: &'a [Card], session: &SessionId) -> impl Iterator<Item = &'a Card> + 'a {
    let session = session.clone();
    cards.iter().filter(move |c| c.created_by_session.as_ref() == Some(&session) && matches!(c.column, Column::Ready | Column::Backlog))
}

/// The changeset no longer merges cleanly into its base branch.
pub fn needs_update(cs: &Changeset) -> bool {
    matches!(cs.mergeable, Mergeable::NeedsUpdate | Mergeable::Conflicts)
}

/// The window's title while nothing needs you or works.
pub const APP_TITLE: &str = "Agentic Driver";

/// "Needs approval" (a permission waits), "Needs input" (a question or plan waits),
/// "Working (N)" (N sessions run), each followed by the app's name; otherwise the app's name.
fn window_title<'a>(sessions: impl Iterator<Item = &'a Session>) -> String {
    let (mut approval, mut input, mut working) = (false, false, 0);
    for s in sessions {
        match s.state {
            SessionState::WaitingPermission => approval = true,
            SessionState::WaitingAnswer => input = true,
            SessionState::Starting | SessionState::Running => working += 1,
            _ => {}
        }
    }
    if approval {
        format!("Needs approval · {APP_TITLE}")
    } else if input {
        format!("Needs input · {APP_TITLE}")
    } else if working > 0 {
        format!("Working ({working}) · {APP_TITLE}")
    } else {
        APP_TITLE.to_string()
    }
}

/// [`Store::is_resolving`] over the store's parts.
fn resolving_in(resolving: &std::collections::HashSet<ChangesetId>, sessions: &[Session], cs: &Changeset) -> bool {
    resolving.contains(&cs.id)
        || (needs_update(cs) && cs.session_id.as_deref().and_then(|id| sessions.iter().find(|s| s.id == id)).is_some_and(|s| s.state.is_active()))
}

/// Same as [`call`] for calls whose result the view does not need.
pub fn fire<V: 'static, T: 'static>(store: &Entity<Store>, cx: &mut Context<V>, what: &'static str, fut: CoreResult<T>) {
    call(store, cx, what, fut, |_, _, _| {});
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui_kit exports its own `test` attribute.
    use super::{apply_checks, apply_proposal, checks_current, needs_update, resolving_in, window_title};
    use crate::core::*;

    #[test]
    fn window_title_names_what_needs_you_first() {
        let mut sessions = fixtures::sessions();
        let set = |sessions: &mut Vec<Session>, states: &[SessionState]| {
            for (s, st) in sessions.iter_mut().zip(states.iter().copied().chain(std::iter::repeat(SessionState::Idle))) {
                s.state = st;
            }
        };
        set(&mut sessions, &[]);
        assert_eq!(window_title(sessions.iter()), "Agentic Driver");
        set(&mut sessions, &[SessionState::Running, SessionState::Starting, SessionState::InReview]);
        assert_eq!(window_title(sessions.iter()), "Working (2) · Agentic Driver");
        set(&mut sessions, &[SessionState::Running, SessionState::WaitingAnswer]);
        assert_eq!(window_title(sessions.iter()), "Needs input · Agentic Driver");
        set(&mut sessions, &[SessionState::WaitingAnswer, SessionState::WaitingPermission]);
        assert_eq!(window_title(sessions.iter()), "Needs approval · Agentic Driver");
    }

    #[test]
    fn checks_updates_follow_the_revision() {
        let mut list = fixtures::changesets();
        let id = list[0].id.clone();
        list[0].revision = 3;
        let results = fixtures_audit::check_results(&id);
        assert!(apply_checks(&mut list, &id, Some(3), true, None));
        assert!(list[0].checks_running);
        assert!(!checks_current(&list[0]) || list[0].audit_checks.is_some());
        assert!(apply_checks(&mut list, &id, Some(3), false, Some(results.clone())));
        assert!(!list[0].checks_running);
        assert_eq!(list[0].checks_revision, Some(3));
        assert!(checks_current(&list[0]));
        // A late notification about revision 2 is ignored.
        assert!(!apply_checks(&mut list, &id, Some(2), true, None));
        assert!(!list[0].checks_running);
        // A new revision makes the shown results stale until checks run on it.
        list[0].revision = 4;
        assert!(!checks_current(&list[0]));
        assert!(!apply_checks(&mut list, "nope", None, true, None));
    }

    #[test]
    fn resolving_follows_the_request_and_the_session() {
        let changesets = fixtures::changesets();
        let mut sessions = fixtures::sessions();
        let mut set = std::collections::HashSet::new();
        let cs = changesets.iter().find(|c| c.id == "cs-5").unwrap().clone();
        assert!(needs_update(&cs));
        let session = cs.session_id.clone().unwrap();
        let set_state = |sessions: &mut Vec<Session>, state| sessions.iter_mut().find(|s| s.id == session).unwrap().state = state;
        set_state(&mut sessions, SessionState::InReview);
        assert!(!resolving_in(&set, &sessions, &cs));
        // The call is on its way.
        set.insert(cs.id.clone());
        assert!(resolving_in(&set, &sessions, &cs));
        set.clear();
        // The session works on it while it still conflicts.
        set_state(&mut sessions, SessionState::Running);
        assert!(resolving_in(&set, &sessions, &cs));
        // A new clean revision landed: done, even if the session still runs.
        let mut clean = cs.clone();
        clean.mergeable = Mergeable::Clean;
        assert!(!needs_update(&clean));
        assert!(!resolving_in(&set, &sessions, &clean));
    }

    #[test]
    fn decided_proposals_leave_the_inbox() {
        let mut p = fixtures_audit::proposals().remove(0);
        let item = InboxItem { id: format!("in-{}", p.id), created: "now".into(), kind: InboxKind::Proposal(Box::new(p.clone())), actions: Vec::new() };
        let mut inbox = vec![item];
        p.title = "Edited title".into();
        apply_proposal(&mut inbox, &p);
        assert!(matches!(&inbox[0].kind, InboxKind::Proposal(x) if x.title == "Edited title"));
        p.state = audit::ProposalState::Rejected;
        apply_proposal(&mut inbox, &p);
        assert!(inbox.is_empty());
    }
}
