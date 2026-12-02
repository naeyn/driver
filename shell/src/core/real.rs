//! [`CoreClient`] over the core's local socket: JSON-RPC 2.0, one message per line
//! (docs/RPC.md, types from `driver-proto`).
//!
//! One background thread owns the connection and runs a single-threaded tokio runtime. UI calls
//! become [`Outgoing`] requests on a channel; the thread writes them, matches responses by id
//! and turns notifications into [`CoreEvent`]s for the store.
//!
//! Connection lifecycle (docs/RPC.md §1–2):
//! - connect to `--socket`, else `DRIVER_SOCKET`, else the per-user default socket;
//! - if nothing answers, start `driver-core serve` (detached, no console window, outside the
//!   shell's job object so it survives the shell) and retry for ten seconds. `--socket` and
//!   `--data-dir` are passed on, so an isolated shell starts an isolated core;
//! - handshake `initialize` + `subscribe {events: true}`;
//! - on a dropped connection or `core.shutdown`: reconnect (starting a core if needed), then
//!   `project.snapshot` for the open project and [`CoreEvent::Resynced`] so views refetch
//!   transcripts and diffs after their last seen `seq` / `revision`; the same on `lagged`.
//!
//! Closing the window leaves the core running, so sessions keep going without a UI and the
//! next window reconnects to them. Only "Quit Driver" ([`CoreClient::stop_core`]) calls
//! `shutdown`, and after it the loop no longer starts a core.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, Context as _};
use driver_proto as p;
use driver_proto::methods::{self as m, Method};
use driver_proto::rpc::{ErrorCode, Message, Request, RequestId};
use futures::channel::oneshot;
use futures::future::Either;
use futures::FutureExt as _;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};
use tokio::sync::mpsc;

use super::convert as cv;
use super::*;

/// Sessions and changesets the shell lists: include finished/failed sessions so they can be
/// resumed or inspected; changesets are filtered to the review queue.
const INCLUDE_FINAL: bool = true;
/// Transcript page size (the core allows up to 10000).
const PAGE: u32 = 1000;
/// How long to wait for a core the shell started to answer.
const SPAWN_WAIT: Duration = Duration::from_secs(10);
/// Minimum time between two attempts to start a core.
const SPAWN_INTERVAL: Duration = Duration::from_secs(15);

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

type Stream = Box<dyn Io>;
type Reply = oneshot::Sender<Result<Value, CoreError>>;

/// Not a core method: tells the connection thread to drop the stream (debug hook, see
/// `CoreClient::debug_drop_connection`).
const DEBUG_DROP_CONNECTION: &str = "$debug.drop_connection";

struct Outgoing {
    method: &'static str,
    params: Value,
    reply: Reply,
}

pub struct RealCore {
    inner: Arc<Inner>,
}

struct Inner {
    socket: String,
    /// `--data-dir`: passed to a core this shell starts, and where its caller token is read.
    data_dir: Option<PathBuf>,
    req_tx: mpsc::UnboundedSender<Outgoing>,
    subscribers: Mutex<Vec<smol::channel::Sender<CoreEvent>>>,
    connection: Mutex<Connection>,
    mirror: Mutex<Mirror>,
    /// The data dir the core reported in `initialize` (where its caller token lives).
    token_dir_hint: Mutex<Option<PathBuf>>,
    /// Set by [`CoreClient::stop_core`]: the connection loop no longer starts a core.
    stopping: std::sync::atomic::AtomicBool,
}

/// The few proto objects the client keeps to translate notifications (session titles for
/// permission items, pending requests per session) and to round-trip settings.
#[derive(Default)]
struct Mirror {
    project: Option<p::project::Project>,
    sessions: HashMap<String, p::session::Session>,
    /// Pending permission requests by id.
    permissions: HashMap<String, p::permission::PermissionRequest>,
}

impl Mirror {
    fn pending_for(&self, session: &str) -> Option<InboxId> {
        self.permissions
            .values()
            .filter(|r| r.session_id.0 == session)
            .min_by(|a, b| a.created.cmp(&b.created))
            .map(|r| r.id.0.clone())
    }

    /// How inbox items name the session; quick chats say so.
    fn session_title(&self, session: &str) -> String {
        self.title_of(session).unwrap_or_else(|| session.to_string())
    }

    fn title_of(&self, session: &str) -> Option<String> {
        self.sessions.get(session).map(|s| if s.tool_scope.is_quick() { format!("Quick chat: {}", s.title) } else { s.title.clone() })
    }

    fn ours(&self, project: &p::ids::ProjectId) -> bool {
        self.project.as_ref().is_some_and(|p| &p.id == project)
    }

    fn session_event(&self, id: &str) -> Option<CoreEvent> {
        self.sessions.get(id).map(|s| CoreEvent::SessionUpserted(cv::session(s, self.pending_for(id))))
    }
}

fn core_err(message: impl Into<String>) -> CoreError {
    CoreError { code: ErrorCode::InternalError as i64, message: message.into(), refusal: None }
}

fn no_project() -> anyhow::Error {
    anyhow!("No project is open.")
}

/// Socket name: `DRIVER_SOCKET`, else the per-user default (same rule as the core).
pub fn socket_name() -> String {
    std::env::var(p::transport::SOCKET_ENV).ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
        let user = std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "user".into());
        p::transport::default_socket_name(&user)
    })
}

/// Where to find (or start) the core. Both default to the core's own rules.
#[derive(Clone, Debug, Default)]
pub struct RealOptions {
    /// `--socket`: overrides `DRIVER_SOCKET` and the per-user default.
    pub socket: Option<String>,
    /// `--data-dir`: overrides `DRIVER_DATA_DIR` for a core this shell starts.
    pub data_dir: Option<PathBuf>,
}

impl RealCore {
    pub fn new(opts: RealOptions) -> Self {
        let (req_tx, req_rx) = mpsc::unbounded_channel();
        let data_dir = opts.data_dir.or_else(|| std::env::var_os(p::transport::DATA_DIR_ENV).filter(|d| !d.is_empty()).map(PathBuf::from));
        let inner = Arc::new(Inner {
            socket: opts.socket.filter(|s| !s.trim().is_empty()).unwrap_or_else(socket_name),
            data_dir,
            req_tx,
            subscribers: Mutex::new(Vec::new()),
            connection: Mutex::new(Connection::Connecting { detail: "Connecting to the core".into() }),
            mirror: Mutex::new(Mirror::default()),
            token_dir_hint: Mutex::new(None),
            stopping: Default::default(),
        });
        let thread_inner = inner.clone();
        std::thread::Builder::new()
            .name("driver-core-client".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
                rt.block_on(connection_loop(thread_inner, req_rx));
            })
            .expect("failed to start the core client thread");
        Self { inner }
    }
}

impl Inner {
    fn emit(&self, ev: CoreEvent) {
        self.subscribers.lock().retain(|tx| tx.try_send(ev.clone()).is_ok());
    }

    fn set_connection(&self, c: Connection) {
        {
            let mut cur = self.connection.lock();
            if *cur == c {
                return;
            }
            *cur = c.clone();
        }
        self.emit(CoreEvent::Connection(c));
    }

    #[allow(clippy::result_large_err)]
    fn call_raw(&self, method: &'static str, params: Value) -> impl Future<Output = Result<Value, CoreError>> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        let sent = self.req_tx.send(Outgoing { method, params, reply: tx }).is_ok();
        async move {
            if !sent {
                return Err(core_err("The core client thread has stopped."));
            }
            rx.await.unwrap_or_else(|_| Err(core_err("The connection to the core closed before it answered.")))
        }
    }

    fn call<M: Method>(&self, params: M::Params) -> impl Future<Output = anyhow::Result<M::Result>> + Send + 'static {
        let fut = serde_json::to_value(&params).map(|v| self.call_raw(M::NAME, v));
        async move {
            let v = fut.map_err(anyhow::Error::from)?.await.map_err(anyhow::Error::from)?;
            // `{}` results may come back as `null`.
            let v = if v.is_null() { Value::Object(Default::default()) } else { v };
            serde_json::from_value::<M::Result>(v).with_context(|| format!("unexpected result for {}", M::NAME))
        }
    }

    fn project_id(&self) -> anyhow::Result<p::ids::ProjectId> {
        self.mirror.lock().project.as_ref().map(|p| p.id.clone()).ok_or_else(no_project)
    }

    /// The project's quick chats (`quick.list`); empty from a core without quick chat.
    async fn quick_chats(&self, project_id: p::ids::ProjectId) -> m::QuickListResult {
        self.call::<m::QuickList>(m::ProjectRef { project_id }).await.unwrap_or_default()
    }

    /// Replaces the mirror with a snapshot (and the quick chats) and returns it in view-model form.
    fn apply_snapshot(&self, snap: m::ProjectSnapshotResult, quick: m::QuickListResult) -> ProjectSnapshot {
        let mut mx = self.mirror.lock();
        mx.project = Some(snap.project.clone());
        mx.sessions = snap.sessions.iter().chain(quick.active.iter()).chain(quick.archived.iter()).map(|s| (s.id.0.clone(), s.clone())).collect();
        mx.permissions = snap
            .permissions
            .iter()
            .filter(|r| r.state == p::permission::PermissionState::Pending)
            .map(|r| (r.id.0.clone(), r.clone()))
            .collect();
        let sessions = snap.sessions.iter().map(|s| cv::session(s, mx.pending_for(&s.id.0))).collect();
        let mut perms: Vec<&p::permission::PermissionRequest> = mx.permissions.values().collect();
        perms.sort_by(|a, b| a.created.cmp(&b.created));
        let mut inbox: Vec<InboxItem> = perms.into_iter().map(|r| cv::permission_item(r, &mx.session_title(&r.session_id.0))).collect();
        inbox.extend(snap.inbox.iter().filter_map(|i| cv::inbox_item(i, |sid| mx.title_of(sid))));
        let quick = QuickChats {
            active: quick.active.as_ref().map(|s| cv::session(s, mx.pending_for(&s.id.0))),
            archived: quick.archived.iter().map(|s| cv::session(s, mx.pending_for(&s.id.0))).collect(),
        };
        ProjectSnapshot {
            project: Some(cv::project(&snap.project)),
            cards: snap.cards.iter().enumerate().map(|(i, c)| cv::card(c, i)).collect(),
            sessions,
            changesets: snap.queue.iter().filter(|e| cv::in_queue(&e.changeset)).map(|e| cv::changeset(&e.changeset)).collect(),
            inbox,
            quick,
        }
    }

    fn upsert_session(&self, s: p::session::Session) {
        let ev = {
            let mut mx = self.mirror.lock();
            if !mx.ours(&s.project_id) {
                return;
            }
            let id = s.id.0.clone();
            mx.sessions.insert(id.clone(), s);
            mx.session_event(&id)
        };
        if let Some(ev) = ev {
            self.emit(ev);
        }
    }

    fn upsert_changeset(&self, c: &p::review::Changeset) {
        if !self.mirror.lock().ours(&c.project_id) {
            return;
        }
        self.emit(if cv::in_queue(c) {
            CoreEvent::ChangesetUpserted(cv::changeset(c))
        } else {
            CoreEvent::ChangesetRemoved(c.id.0.clone())
        });
    }

    fn set_project(&self, pr: p::project::Project) {
        {
            let mut mx = self.mirror.lock();
            if !mx.ours(&pr.id) {
                return;
            }
            mx.project = Some(pr.clone());
        }
        self.emit(CoreEvent::ProjectUpdated(cv::project(&pr)));
    }

    /// Applies one notification. Unknown methods are ignored (docs/RPC.md: additive changes).
    fn on_notification(self: &Arc<Self>, method: &str, params: Value) {
        fn parse<T: serde::de::DeserializeOwned>(method: &str, v: Value) -> Option<T> {
            serde_json::from_value(v).map_err(|e| eprintln!("driver-shell: bad {method} notification: {e}")).ok()
        }
        match method {
            "event" => {
                let Some(n) = parse::<p::notifications::EventParams>(method, params) else { return };
                let ev = n.event;
                if !self.mirror.lock().ours(&ev.project_id) {
                    return;
                }
                if let Some(sid) = &ev.session_id {
                    let events = cv::transcript(&ev);
                    if !events.is_empty() {
                        self.emit(CoreEvent::Transcript { session_id: sid.0.clone(), seq: ev.seq, meta: cv::event_meta(&ev), events });
                    }
                }
                if let Some(report) = cv::manager_report(&ev) {
                    self.emit(CoreEvent::ManagerReport(report));
                }
            }
            "session.updated" => {
                if let Some(s) = parse::<p::session::Session>(method, params) {
                    self.upsert_session(s);
                }
            }
            "card.updated" => {
                let Some(n) = parse::<p::notifications::CardParams>(method, params) else { return };
                if self.mirror.lock().ours(&n.project_id) {
                    self.emit(CoreEvent::CardUpserted(cv::card(&n.card, 0)));
                }
            }
            "card.deleted" => {
                let Some(n) = parse::<p::notifications::CardDeletedParams>(method, params) else { return };
                if self.mirror.lock().ours(&n.project_id) {
                    self.emit(CoreEvent::CardRemoved(n.card_id.0));
                }
            }
            "changeset.updated" => {
                if let Some(c) = parse::<p::review::Changeset>(method, params) {
                    self.upsert_changeset(&c);
                }
            }
            "permission.requested" | "permission.resolved" => {
                let Some(r) = parse::<p::permission::PermissionRequest>(method, params) else { return };
                let evs = {
                    let mut mx = self.mirror.lock();
                    if !mx.ours(&r.project_id) {
                        return;
                    }
                    let id = r.id.0.clone();
                    let sid = r.session_id.0.clone();
                    let mut evs = Vec::new();
                    if r.state == p::permission::PermissionState::Pending {
                        evs.push(CoreEvent::InboxUpserted(cv::permission_item(&r, &mx.session_title(&sid))));
                        mx.permissions.insert(id, r);
                    } else {
                        mx.permissions.remove(&id);
                        evs.push(CoreEvent::InboxRemoved(id));
                    }
                    evs.extend(mx.session_event(&sid));
                    evs
                };
                for ev in evs {
                    self.emit(ev);
                }
            }
            "inbox.updated" => {
                let Some(i) = parse::<p::inbox::InboxItem>(method, params) else { return };
                let ev = {
                    let mx = self.mirror.lock();
                    if !mx.ours(&i.project_id) || i.kind == p::inbox::InboxKind::PermissionRequest {
                        return;
                    }
                    match cv::inbox_item(&i, |sid| mx.title_of(sid)) {
                        Some(item) => CoreEvent::InboxUpserted(item),
                        None => CoreEvent::InboxRemoved(i.id.0.clone()),
                    }
                };
                self.emit(ev);
            }
            "project.updated" => {
                if let Some(pr) = parse::<p::project::Project>(method, params) {
                    self.set_project(pr);
                }
            }
            "agreement.updated" => {
                let Some(n) = parse::<p::notifications::AgreementParams>(method, params) else { return };
                if self.mirror.lock().ours(&n.project_id) {
                    self.emit(CoreEvent::AgreementUpdated(n.agreement));
                }
            }
            "plugin.updated" => {
                let Some(info) = parse::<p::gateway::PluginInfo>(method, params) else { return };
                if self.mirror.lock().ours(&info.project_id) {
                    self.emit(CoreEvent::PluginUpserted(Box::new(info)));
                }
            }
            "plugin.removed" => {
                let Some(r) = parse::<m::PluginRef>(method, params) else { return };
                if self.mirror.lock().ours(&r.project_id) {
                    self.emit(CoreEvent::PluginRemoved(r.name));
                }
            }
            "mcp.updated" => {
                let Some(info) = parse::<p::McpServerInfo>(method, params) else { return };
                if self.mirror.lock().ours(&info.project_id) {
                    self.emit(CoreEvent::McpUpserted(Box::new(info)));
                }
            }
            "mcp.removed" => {
                let Some(r) = parse::<p::McpRef>(method, params) else { return };
                if self.mirror.lock().ours(&r.project_id) {
                    self.emit(CoreEvent::McpRemoved(r.name));
                }
            }
            "panel.reload" => {
                let Some(r) = parse::<m::PluginRef>(method, params) else { return };
                if self.mirror.lock().ours(&r.project_id) {
                    self.emit(CoreEvent::PanelReload { plugin: r.name });
                }
            }
            "panel.tool_result" => {
                let Some(n) = parse::<p::notifications::PanelToolResultParams>(method, params) else { return };
                if self.mirror.lock().ours(&n.project_id) {
                    self.emit(CoreEvent::PanelToolResult(PanelToolResult {
                        plugin: n.plugin,
                        tool: n.tool,
                        resource_uri: n.resource_uri,
                        session_id: n.session_id.map(|s| s.0),
                        arguments: n.arguments,
                        result: n.result,
                    }));
                }
            }
            "btw.done" => {
                let Some(n) = parse::<p::notifications::BtwDoneParams>(method, params) else { return };
                if self.mirror.lock().ours(&n.project_id) {
                    self.emit(CoreEvent::BtwDone(BtwAnswer {
                        btw_id: n.btw_id,
                        session_id: n.session_id.0,
                        text: n.text,
                        cost_usd: n.usage.cost_usd,
                        error: n.error,
                    }));
                }
            }
            "review.guide_done" => {
                let Some(n) = parse::<p::notifications::ReviewGuideDoneParams>(method, params) else { return };
                if self.mirror.lock().ours(&n.project_id) {
                    self.emit(CoreEvent::ReviewGuideDone { changeset_id: n.changeset_id.0, error: n.error });
                }
            }
            "session.draft" => {
                let Some(n) = parse::<p::notifications::SessionDraftParams>(method, params) else { return };
                if self.mirror.lock().ours(&n.project_id) {
                    self.emit(CoreEvent::SessionDraft { session_id: n.session_id.map(|s| s.0), plugin: n.plugin, panel: n.panel, text: n.text });
                }
            }
            "proposal.updated" => {
                let Some(n) = parse::<p::notifications::ProposalUpdatedParams>(method, params) else { return };
                if self.mirror.lock().ours(&n.project_id) {
                    self.emit(CoreEvent::ProposalUpdated(Box::new(n.proposal)));
                    // An applied proposal changed instructions; `instructions.updated` follows too,
                    // but skills show pending proposals, so refetch on either.
                    self.emit(CoreEvent::InstructionsChanged);
                }
            }
            "checks.updated" => {
                let Some(n) = parse::<p::notifications::ChecksUpdatedParams>(method, params) else { return };
                if self.mirror.lock().ours(&n.project_id) {
                    self.emit(CoreEvent::ChecksUpdated { changeset_id: n.changeset_id.map(|c| c.0), revision: n.revision, running: n.running, results: n.results });
                }
            }
            "skill.updated" | "instructions.updated" => {
                let Some(project_id) = params.get("project_id").cloned().and_then(|v| serde_json::from_value::<p::ids::ProjectId>(v).ok()) else { return };
                if self.mirror.lock().ours(&project_id) {
                    self.emit(CoreEvent::InstructionsChanged);
                }
            }
            "init.updated" => {
                let Some(n) = parse::<p::notifications::InitUpdatedParams>(method, params) else { return };
                if !self.mirror.lock().ours(&n.project_id) {
                    return;
                }
                if let (Some(outcome), Some(sid)) = (n.outcome, n.status.session_id.clone()) {
                    self.emit(CoreEvent::InitOutcome { session_id: sid.0, outcome: Box::new(outcome) });
                }
                self.emit(CoreEvent::InitStatus(n.status));
            }
            "core.shutdown" => {
                let reason = params.get("reason").and_then(Value::as_str).unwrap_or("shutting down").to_string();
                self.set_connection(Connection::Connecting { detail: format!("The core is shutting down ({reason}); reconnecting") });
            }
            "lagged" => {
                let missed = params.get("missed").and_then(Value::as_u64).unwrap_or(0);
                eprintln!("driver-shell: missed {missed} notifications; resyncing");
                tokio::spawn(resync(self.clone()));
            }
            _ => {}
        }
    }
}

/// Reloads the open project and tells views to refetch (after `lagged` or a reconnect).
async fn resync(inner: Arc<Inner>) {
    let Some((project_id, root)) = inner.mirror.lock().project.as_ref().map(|p| (p.id.clone(), p.root.clone())) else {
        return;
    };
    let by_id = m::ProjectSnapshotParams { project_id: Some(project_id), path: None, include_final: INCLUDE_FINAL };
    let mut res = inner.call::<m::ProjectSnapshot>(by_id).await;
    let not_open = res.as_ref().err().and_then(|e| e.downcast_ref::<CoreError>()).is_some_and(|e| {
        matches!(ErrorCode::from_i64(e.code), Some(ErrorCode::ProjectNotOpen | ErrorCode::NotFound))
    });
    if not_open {
        // A core that did not reopen the project (another data dir, or it was closed): open it.
        res = inner
            .call::<m::ProjectSnapshot>(m::ProjectSnapshotParams { project_id: None, path: Some(root), include_final: INCLUDE_FINAL })
            .await;
    }
    match res {
        Ok(snap) => {
            let quick = inner.quick_chats(snap.project.id.clone()).await;
            let s = inner.apply_snapshot(snap, quick);
            inner.emit(CoreEvent::ProjectOpened(s));
            inner.emit(CoreEvent::Resynced);
        }
        Err(e) => inner.emit(CoreEvent::Notice {
            level: NoticeLevel::Error,
            text: format!("Could not reload the project from the core: {e:#}"),
        }),
    }
}

// ---------------------------------------------------------------------------------------------
// Connection thread

enum End {
    /// The core announced `core.shutdown`.
    Shutdown(String),
    Lost(String),
    /// The core answered but refused this client (version, caller token): back off like an
    /// unreachable core instead of reconnecting at once.
    Refused(String),
    /// `RealCore` is gone (the request channel closed).
    ClientGone,
}

async fn connection_loop(inner: Arc<Inner>, mut req_rx: mpsc::UnboundedReceiver<Outgoing>) {
    let mut last_spawn: Option<Instant> = None;
    let mut spawned_pid: Option<u32> = None;
    let mut backoff = Duration::from_millis(500);
    let mut reconnect = false;
    loop {
        inner.set_connection(Connection::Connecting {
            detail: if reconnect { "Reconnecting to the core".into() } else { "Connecting to the core".into() },
        });
        let stream = match connect(&inner.socket).await {
            Ok(s) => Ok(s),
            Err(first) if !inner.stopping.load(std::sync::atomic::Ordering::SeqCst) && last_spawn.is_none_or(|t| t.elapsed() >= SPAWN_INTERVAL) => {
                last_spawn = Some(Instant::now());
                match spawn_core(&inner.socket, inner.data_dir.as_deref()) {
                    Ok((child, bin, log)) => {
                        inner.set_connection(Connection::Connecting { detail: format!("Starting {}", bin.display()) });
                        let r = wait_for_spawned(&inner.socket, child, &log).await;
                        if let Ok((_, pid)) = &r {
                            spawned_pid = Some(*pid);
                        }
                        r.map(|(s, _)| s)
                    }
                    Err(e) => Err(format!("{e} (connecting to {} failed: {first})", inner.socket)),
                }
            }
            Err(e) => Err(format!("connecting to {} failed: {e}", inner.socket)),
        };
        let stream = match stream {
            Ok(s) => s,
            Err(reason) => {
                eprintln!("driver-shell: core not reachable: {reason}");
                inner.set_connection(Connection::Disconnected { reason: reason.clone() });
                if fail_requests_for(&mut req_rx, backoff, &reason).await {
                    return;
                }
                backoff = (backoff * 2).min(Duration::from_secs(10));
                reconnect = true;
                continue;
            }
        };
        let end = run_connection(&inner, stream, &mut req_rx, spawned_pid, reconnect).await;
        reconnect = true;
        if !matches!(end, End::Refused(_)) {
            backoff = Duration::from_millis(500);
        }
        match end {
            End::ClientGone => return,
            End::Refused(reason) => {
                eprintln!("driver-shell: the core refused the connection: {reason}");
                inner.set_connection(Connection::Disconnected { reason: reason.clone() });
                if fail_requests_for(&mut req_rx, backoff, &reason).await {
                    return;
                }
                backoff = (backoff * 2).min(Duration::from_secs(10));
            }
            End::Shutdown(reason) => {
                eprintln!("driver-shell: the core shut down: {reason}");
                // Give the old core time to release the socket before looking for a new one.
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
            End::Lost(reason) => {
                eprintln!("driver-shell: lost the core connection: {reason}");
                inner.set_connection(Connection::Disconnected { reason });
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
    }
}

/// While no core is reachable, answers queued requests with an error instead of letting them
/// hang. Returns `true` when the client is gone.
async fn fail_requests_for(req_rx: &mut mpsc::UnboundedReceiver<Outgoing>, dur: Duration, reason: &str) -> bool {
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        match tokio::time::timeout_at(deadline, req_rx.recv()).await {
            Ok(Some(o)) => {
                let _ = o.reply.send(Err(core_err(format!("The core is not reachable: {reason}"))));
            }
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

async fn run_connection(
    inner: &Arc<Inner>,
    stream: Stream,
    req_rx: &mut mpsc::UnboundedReceiver<Outgoing>,
    spawned_pid: Option<u32>,
    reconnect: bool,
) -> End {
    let (rd, mut wr) = tokio::io::split(stream);
    let mut lines = BufReader::new(rd).lines();
    let mut early = Vec::new();
    let init = m::InitializeParams {
        protocol_version: p::PROTOCOL_VERSION,
        client_name: "driver-shell".into(),
        client_version: Some(env!("CARGO_PKG_VERSION").into()),
    };
    let mut init = serde_json::to_value(&init).unwrap_or_default();
    // Caller token (the core's `<data dir>/core.token`). A core that does not know the field
    // ignores it (docs/RPC.md: unknown fields are ignored).
    let token = read_token(&inner.token_dir_hint.lock().clone(), inner.data_dir.as_deref());
    if let (Some((tok, _)), Some(obj)) = (&token, init.as_object_mut()) {
        obj.insert("token".into(), Value::String(tok.clone()));
    }
    let init = match handshake::<m::Initialize>(&mut wr, &mut lines, 1, init, &mut early).await {
        Ok(r) => r,
        Err((code, e)) => {
            return if code == Some(ErrorCode::VersionMismatch as i64) {
                End::Refused(format!("the core speaks another protocol version: {e}"))
            } else {
                End::Lost(format!("initialize failed: {e}"))
            }
        }
    };
    let core_dir = PathBuf::from(&init.data_dir);
    super::set_blob_dir(core_dir.join("blobs"));
    let hint_changed = {
        let mut hint = inner.token_dir_hint.lock();
        let changed = hint.as_deref() != Some(core_dir.as_path());
        *hint = Some(core_dir.clone());
        changed
    };
    // Subscribe before any snapshot so nothing falls in between (docs/RPC.md, resync rules).
    let project_ids = inner.mirror.lock().project.as_ref().map(|p| vec![p.id.clone()]);
    let sub = m::SubscribeParams { project_ids, events: true, session_ids: None };
    let sub = serde_json::to_value(&sub).unwrap_or_default();
    if let Err((code, e)) = handshake::<m::Subscribe>(&mut wr, &mut lines, 2, sub, &mut early).await {
        if code == Some(ErrorCode::Forbidden as i64) {
            let used = token.as_ref().map(|(_, p)| p.display().to_string());
            let expected = core_dir.join(TOKEN_FILE);
            // The core told us its data dir: retry at once with the token from there.
            if hint_changed && token.as_ref().map(|(_, p)| p.as_path()) != Some(expected.as_path()) {
                return End::Lost(format!("the core refused the caller token; retrying with {}", expected.display()));
            }
            return End::Refused(match used {
                Some(u) => format!("the core refused the caller token from {u}: {e}"),
                None => format!("the core requires a caller token and none was found at {}: {e}", expected.display()),
            });
        }
        return End::Lost(format!("subscribe failed: {e}"));
    }
    inner.set_connection(Connection::Connected {
        core_version: init.core_version.clone(),
        pid: init.pid,
        spawned: spawned_pid == Some(init.pid),
    });
    eprintln!("driver-shell: connected to driver-core {} (pid {}) on {}", init.core_version, init.pid, inner.socket);
    for (method, params) in early {
        inner.on_notification(&method, params);
    }
    if reconnect || inner.mirror.lock().project.is_some() {
        tokio::spawn(resync(inner.clone()));
    }

    let pending: Arc<Mutex<HashMap<i64, Reply>>> = Default::default();
    let mut reader = tokio::spawn(read_loop(inner.clone(), lines, pending.clone()));
    let mut next_id: i64 = 3;
    let end = loop {
        let sel = futures::future::select(Box::pin(req_rx.recv()), &mut reader).await;
        let sel = match sel {
            Either::Left((out, _)) => Either::Left(out),
            Either::Right((res, _)) => Either::Right(res),
        };
        match sel {
            Either::Left(Some(out)) if out.method == DEBUG_DROP_CONNECTION => {
                let _ = out.reply.send(Ok(Value::Null));
                reader.abort();
                break End::Lost("connection dropped by the debug action".into());
            }
            Either::Left(Some(out)) => {
                let id = next_id;
                next_id += 1;
                pending.lock().insert(id, out.reply);
                let line = Message::Request(Request::new(id, out.method, out.params)).to_line();
                if let Err(e) = write_line(&mut wr, &line).await {
                    reader.abort();
                    break End::Lost(format!("write failed: {e}"));
                }
            }
            Either::Left(None) => {
                reader.abort();
                break End::ClientGone;
            }
            Either::Right(res) => break res.unwrap_or_else(|e| End::Lost(format!("reader stopped: {e}"))),
        }
    };
    for (_, reply) in pending.lock().drain() {
        let _ = reply.send(Err(core_err("The connection to the core was lost before it answered.")));
    }
    end
}

async fn write_line(wr: &mut WriteHalf<Stream>, line: &str) -> io::Result<()> {
    wr.write_all(line.as_bytes()).await?;
    wr.write_all(b"\n").await?;
    wr.flush().await
}

/// One request/response before the reader task runs. Notifications that arrive meanwhile are
/// kept in `early` and applied afterwards.
async fn handshake<M: Method>(
    wr: &mut WriteHalf<Stream>,
    lines: &mut Lines<BufReader<ReadHalf<Stream>>>,
    id: i64,
    params: Value,
    early: &mut Vec<(String, Value)>,
) -> Result<M::Result, (Option<i64>, String)> {
    let plain = |e: String| (None, e);
    write_line(wr, &Message::Request(Request::new(id, M::NAME, params)).to_line()).await.map_err(|e| plain(e.to_string()))?;
    let read = async {
        loop {
            let Some(line) = lines.next_line().await.map_err(|e| plain(e.to_string()))? else {
                return Err(plain("the core closed the connection".to_string()));
            };
            match Message::parse(&line) {
                Ok(Message::Response(r)) if r.id == Some(RequestId::Num(id)) => {
                    if let Some(e) = r.error {
                        return Err((Some(e.code), format!("{} ({})", e.message, e.code)));
                    }
                    let v = r.result.unwrap_or(Value::Null);
                    let v = if v.is_null() { Value::Object(Default::default()) } else { v };
                    return serde_json::from_value::<M::Result>(v).map_err(|e| plain(e.to_string()));
                }
                Ok(Message::Notification(n)) => early.push((n.method, n.params)),
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read).await.map_err(|_| plain("no answer within 10 s".to_string()))?
}

const TOKEN_FILE: &str = "core.token";

/// The caller token the core writes to `<data dir>/core.token`. Looks in the data dir the
/// core reported last, then `--data-dir` / `DRIVER_DATA_DIR`, the local app-data dir and the
/// roaming one.
/// Attached images as the core takes them (base64 on the wire; the core stores them once).
fn image_inputs(images: &[Attachment]) -> Vec<m::ImageInput> {
    use base64::Engine as _;
    images
        .iter()
        .map(|a| m::ImageInput { media_type: a.media_type.clone(), data: base64::engine::general_purpose::STANDARD.encode(&a.bytes) })
        .collect()
}

fn read_token(hint: &Option<PathBuf>, data_dir: Option<&Path>) -> Option<(String, PathBuf)> {
    let mut dirs_: Vec<PathBuf> = Vec::new();
    dirs_.extend(hint.clone());
    dirs_.extend(data_dir.map(Path::to_path_buf));
    dirs_.extend(dirs::data_local_dir().map(|d| d.join("agentic-driver")));
    dirs_.extend(dirs::data_dir().map(|d| d.join("agentic-driver")));
    dirs_.into_iter().map(|d| d.join(TOKEN_FILE)).find_map(|f| {
        let t = std::fs::read_to_string(&f).ok()?;
        let t = t.trim();
        (!t.is_empty()).then(|| (t.to_string(), f))
    })
}

async fn read_loop(inner: Arc<Inner>, mut lines: Lines<BufReader<ReadHalf<Stream>>>, pending: Arc<Mutex<HashMap<i64, Reply>>>) -> End {
    let mut shutdown: Option<String> = None;
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if line.trim().is_empty() {
                    continue;
                }
                match Message::parse(&line) {
                    Ok(Message::Response(r)) => {
                        let Some(RequestId::Num(id)) = r.id else { continue };
                        let Some(reply) = pending.lock().remove(&id) else { continue };
                        let res = match r.error {
                            Some(e) => Err(cv::error(e)),
                            None => Ok(r.result.unwrap_or(Value::Null)),
                        };
                        let _ = reply.send(res);
                    }
                    Ok(Message::Notification(n)) => {
                        if n.method == "core.shutdown" {
                            shutdown = Some(n.params.get("reason").and_then(Value::as_str).unwrap_or("shutdown").to_string());
                        }
                        inner.on_notification(&n.method, n.params);
                    }
                    // The core does not send requests to clients.
                    Ok(Message::Request(_)) => {}
                    Err(e) => eprintln!("driver-shell: unparsable line from the core: {e}"),
                }
            }
            Ok(None) => {
                return match shutdown {
                    Some(r) => End::Shutdown(r),
                    None => End::Lost("the core closed the connection".into()),
                }
            }
            Err(e) => return End::Lost(format!("read failed: {e}")),
        }
    }
}

#[cfg(windows)]
async fn connect(name: &str) -> io::Result<Stream> {
    use tokio::net::windows::named_pipe::ClientOptions;
    const ERROR_PIPE_BUSY: i32 = 231;
    let path = if name.starts_with(r"\\.\pipe\") { name.to_string() } else { format!(r"\\.\pipe\{name}") };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match ClientOptions::new().open(&path) {
            Ok(c) => return Ok(Box::new(c)),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(unix)]
async fn connect(name: &str) -> io::Result<Stream> {
    if name.contains('/') || name.ends_with(".sock") {
        return Ok(Box::new(tokio::net::UnixStream::connect(name).await?));
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::linux::net::SocketAddrExt;
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
        let s = std::os::unix::net::UnixStream::connect_addr(&addr)?;
        s.set_nonblocking(true)?;
        Ok(Box::new(tokio::net::UnixStream::from_std(s)?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(Box::new(tokio::net::UnixStream::connect(format!("/tmp/{name}")).await?))
    }
}

/// After starting a core: retry connecting until it answers, it exits, or [`SPAWN_WAIT`] passes.
async fn wait_for_spawned(socket: &str, mut child: std::process::Child, log: &Path) -> Result<(Stream, u32), String> {
    let pid = child.id();
    let deadline = Instant::now() + SPAWN_WAIT;
    loop {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if let Ok(s) = connect(socket).await {
            return Ok((s, pid));
        }
        match child.try_wait() {
            // Exit code 3: another core owns the socket; keep trying to reach that one.
            Ok(Some(st)) if st.code() != Some(p::transport::EXIT_ALREADY_RUNNING) => {
                return Err(format!("driver-core exited at start ({st}); see {}", log.display()));
            }
            _ => {}
        }
        if Instant::now() > deadline {
            return Err(format!("started driver-core (pid {pid}) but it did not answer within {} s; see {}", SPAWN_WAIT.as_secs(), log.display()));
        }
    }
}

/// Where the core binary is: next to the shell executable, then `DRIVER_CORE`, then the
/// development build (`<repo>/target-core/{debug,release}`, the newer one).
fn find_core() -> Result<PathBuf, String> {
    let exe_name = if cfg!(windows) { "driver-core.exe" } else { "driver-core" };
    let mut tried = Vec::new();
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        let c = dir.join(exe_name);
        if c.is_file() {
            return Ok(c);
        }
        tried.push(c);
    }
    if let Some(v) = std::env::var_os("DRIVER_CORE").filter(|v| !v.is_empty()) {
        let c = PathBuf::from(v);
        if c.is_file() {
            return Ok(c);
        }
        tried.push(c);
    }
    let dev = Path::new(env!("CARGO_MANIFEST_DIR")).parent().map(|r| r.join("target-core"));
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for profile in ["debug", "release"] {
        let Some(dev) = &dev else { break };
        let c = dev.join(profile).join(exe_name);
        match c.metadata().and_then(|m| m.modified()) {
            Ok(t) if best.as_ref().is_none_or(|(bt, _)| t > *bt) => best = Some((t, c)),
            Ok(_) => {}
            Err(_) => tried.push(c),
        }
    }
    if let Some((_, c)) = best {
        return Ok(c);
    }
    Err(format!(
        "driver-core not found (looked for {}; set DRIVER_CORE to its path)",
        tried.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
    ))
}

/// Starts `driver-core serve` so that it outlives the shell: no console, its own process group,
/// and (when the job allows it) outside the shell's job object. Stdout/stdin are null; stderr
/// goes to a log file in the temp directory.
fn spawn_core(socket: &str, data_dir: Option<&Path>) -> Result<(std::process::Child, PathBuf, PathBuf), String> {
    use std::process::{Command, Stdio};
    let bin = find_core()?;
    let log_dir = std::env::temp_dir().join("agentic-driver");
    let _ = std::fs::create_dir_all(&log_dir);
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let log_path = log_dir.join(format!("core-{stamp}.log"));
    let log = std::fs::File::create(&log_path).map_err(|e| format!("cannot create {}: {e}", log_path.display()))?;
    let mut cmd = Command::new(&bin);
    cmd.arg("serve").arg("--socket").arg(socket).stdin(Stdio::null()).stdout(Stdio::null());
    if let Some(d) = data_dir {
        cmd.arg("--data-dir").arg(d);
    }
    if let Ok(dir) = std::env::temp_dir().canonicalize() {
        // Do not keep the shell's working directory (a project folder) busy.
        cmd.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        cmd.stderr(log.try_clone().map_err(|e| e.to_string())?);
        cmd.creation_flags(base | CREATE_BREAKAWAY_FROM_JOB);
        match cmd.spawn() {
            Ok(c) => return Ok((c, bin, log_path)),
            Err(_) => {
                // The shell's job does not allow breakaway: start it inside the job.
                cmd.stderr(log);
                cmd.creation_flags(base);
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.stderr(log);
        cmd.process_group(0);
    }
    let child = cmd.spawn().map_err(|e| format!("cannot start {}: {e}", bin.display()))?;
    eprintln!("driver-shell: started {} serve (pid {}), log {}", bin.display(), child.id(), log_path.display());
    Ok((child, bin, log_path))
}

// ---------------------------------------------------------------------------------------------
// CoreClient

impl CoreClient for RealCore {
    fn subscribe(&self) -> smol::channel::Receiver<CoreEvent> {
        let (tx, rx) = smol::channel::unbounded();
        self.inner.subscribers.lock().push(tx);
        rx
    }

    fn connection(&self) -> Connection {
        self.inner.connection.lock().clone()
    }

    fn debug_drop_connection(&self) {
        // The connection thread answers this sentinel itself and drops the stream; the reply
        // is not awaited.
        drop(self.inner.call_raw(DEBUG_DROP_CONNECTION, Value::Null));
    }

    fn stop_core(&self) -> CoreResult<()> {
        self.inner.stopping.store(true, std::sync::atomic::Ordering::SeqCst);
        let fut = self.inner.call::<m::Shutdown>(m::Empty {});
        async move {
            fut.await?;
            Ok(())
        }
        .boxed()
    }

    fn recent_projects(&self) -> CoreResult<Vec<RecentProject>> {
        let fut = self.inner.call::<m::ProjectList>(m::Empty {});
        async move {
            let mut projects = fut.await?.projects;
            // Projects the core has open first (it reopens them at start).
            projects.sort_by_key(|p| !p.open);
            Ok(projects.iter().map(cv::recent).collect())
        }
        .boxed()
    }

    fn open_project(&self, path: PathBuf) -> CoreResult<ProjectSnapshot> {
        let inner = self.inner.clone();
        async move {
            let params = m::ProjectSnapshotParams {
                project_id: None,
                path: Some(path.to_string_lossy().into_owned()),
                include_final: INCLUDE_FINAL,
            };
            let snap = inner.call::<m::ProjectSnapshot>(params).await?;
            let id = snap.project.id.clone();
            let quick = inner.quick_chats(id.clone()).await;
            let out = inner.apply_snapshot(snap, quick);
            // Narrow the subscription to this project. The snapshot was taken while subscribed
            // to everything, so nothing in between is lost.
            let sub = m::SubscribeParams { project_ids: Some(vec![id]), events: true, session_ids: None };
            if let Err(e) = inner.call::<m::Subscribe>(sub).await {
                eprintln!("driver-shell: could not narrow the subscription: {e:#}");
            }
            Ok(out)
        }
        .boxed()
    }

    fn init_git(&self, path: PathBuf) -> CoreResult<ProjectSnapshot> {
        let init = self.inner.call::<m::ProjectInitGit>(m::ProjectOpenParams { path: path.to_string_lossy().into_owned() });
        let open = self.open_project(path);
        async move {
            init.await?;
            open.await
        }
        .boxed()
    }

    fn backends(&self) -> CoreResult<Vec<BackendStatus>> {
        let fut = self.inner.call::<m::BackendList>(m::Empty {});
        async move {
            Ok(fut
                .await?
                .backends
                .into_iter()
                .filter(|b| b.id == driver_proto::BackendId::claude_code())
                .map(|b| BackendStatus { backend: Backend::ClaudeCode, available: b.available, version: b.version, not_ready: b.problem, efforts: b.efforts })
                .collect())
        }
        .boxed()
    }

    fn update_project_settings(&self, settings: ProjectSettings) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let (project_id, base) = {
                let mx = inner.mirror.lock();
                let p = mx.project.as_ref().ok_or_else(no_project)?;
                (p.id.clone(), p.settings.clone())
            };
            let params = m::ProjectUpdateSettingsParams { project_id, settings: cv::settings_to_proto(&settings, &base) };
            let pr = inner.call::<m::ProjectUpdateSettings>(params).await?;
            inner.set_project(pr);
            Ok(())
        }
        .boxed()
    }

    fn create_card(&self, draft: CardDraft) -> CoreResult<CardId> {
        let inner = self.inner.clone();
        async move {
            let params = m::CardCreateParams {
                project_id: inner.project_id()?,
                title: draft.title,
                description: draft.description_md,
                acceptance: draft.acceptance_md,
                state: draft.column.map(cv::column_to_proto),
                depends_on: draft.depends_on.unwrap_or_default().into_iter().map(Into::into).collect(),
                parent: draft.parent.flatten().map(Into::into),
                model: draft.model.flatten(),
                effort: draft.effort.flatten(),
            };
            let card = inner.call::<m::CardCreate>(params).await?;
            inner.emit(CoreEvent::CardUpserted(cv::card(&card, 0)));
            Ok(card.id.0)
        }
        .boxed()
    }

    fn update_card(&self, id: CardId, draft: CardDraft) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let project_id = inner.project_id()?;
            let params = m::CardUpdateParams {
                project_id: project_id.clone(),
                card_id: id.clone().into(),
                title: Some(draft.title),
                description: Some(draft.description_md),
                acceptance: Some(draft.acceptance_md),
                depends_on: draft.depends_on.map(|d| d.into_iter().map(Into::into).collect()),
                parent: draft.parent.map(|p| p.map(Into::into)),
                model: draft.model,
                effort: draft.effort,
            };
            let mut card = inner.call::<m::CardUpdate>(params).await?;
            if let Some(col) = draft.column.map(cv::column_to_proto) {
                if col != card.state {
                    let mv = m::CardMoveParams { project_id, card_id: id.into(), state: col, index: None };
                    card = inner.call::<m::CardMove>(mv).await?;
                }
            }
            inner.emit(CoreEvent::CardUpserted(cv::card(&card, 0)));
            Ok(())
        }
        .boxed()
    }

    fn move_card(&self, id: CardId, column: Column, index: usize) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let params = m::CardMoveParams {
                project_id: inner.project_id()?,
                card_id: id.into(),
                state: cv::column_to_proto(column),
                index: Some(index.min(u32::MAX as usize) as u32),
            };
            let card = inner.call::<m::CardMove>(params).await?;
            inner.emit(CoreEvent::CardUpserted(cv::card(&card, 0)));
            Ok(())
        }
        .boxed()
    }

    fn delete_card(&self, id: CardId) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let params = m::CardRef { project_id: inner.project_id()?, card_id: id.clone().into() };
            inner.call::<m::CardDelete>(params).await?;
            inner.emit(CoreEvent::CardRemoved(id));
            Ok(())
        }
        .boxed()
    }

    fn agreement(&self) -> CoreResult<p::methods::AgreementView> {
        let inner = self.inner.clone();
        async move { inner.call::<m::AgreementGet>(m::ProjectRef { project_id: inner.project_id()? }).await }.boxed()
    }

    fn set_agreement(&self, agreement: p::agreement::WorkingAgreement) -> CoreResult<p::methods::AgreementView> {
        let inner = self.inner.clone();
        async move { inner.call::<m::AgreementSet>(m::AgreementSetParams { project_id: inner.project_id()?, agreement }).await }.boxed()
    }

    fn start_session(&self, request: StartSession) -> CoreResult<SessionId> {
        let inner = self.inner.clone();
        async move {
            // An orchestrator is always an advisor; the core refuses any other preset.
            let orchestrate = request.orchestrate && request.card_id.is_some();
            let preset = if orchestrate { Preset::Advisor } else { request.preset };
            let params = m::SessionStartParams {
                project_id: inner.project_id()?,
                card_id: request.card_id.map(Into::into),
                backend: Some(p::ids::BackendId::claude_code()),
                preset: Some(cv::preset_to_proto(preset)),
                model: model_param(&request.model),
                effort: request.effort,
                // Always explicit: "" is no advisor, even when the project has a default.
                advisor_model: Some(request.advisor_model.unwrap_or_default()),
                prompt: request.extra_prompt.filter(|p| !p.trim().is_empty()),
                review_changeset: None,
                goal: request.goal.filter(|g| !g.trim().is_empty()),
            };
            let reverse = request.create_cards && params.card_id.is_none();
            let s = if reverse || orchestrate || request.permission_classifier.is_some() {
                // Reverse mode, the orchestrator scope and the classifier choice ride along in
                // the params object (gateway::SessionStartExtra).
                let mut v = serde_json::to_value(&params)?;
                let extra = p::gateway::SessionStartExtra {
                    cards: (reverse && !orchestrate).then_some(p::gateway::CardsMode::Create),
                    tool_scope: orchestrate.then_some(ToolScope::Plan),
                    permission_classifier: request.permission_classifier.filter(|_| !orchestrate),
                };
                if let (Some(obj), Value::Object(more)) = (v.as_object_mut(), serde_json::to_value(&extra)?) {
                    obj.extend(more);
                }
                let raw = inner.call_raw(m::SessionStart::NAME, v).await?;
                serde_json::from_value::<p::session::Session>(raw).context("unexpected result for session.start")?
            } else {
                inner.call::<m::SessionStart>(params).await?
            };
            let id = s.id.0.clone();
            inner.upsert_session(s);
            Ok(id)
        }
        .boxed()
    }

    fn transcript(&self, session: SessionId, after_seq: Option<i64>) -> CoreResult<TranscriptPage> {
        let fut = self.inner.call::<m::SessionTranscript>(m::SessionTranscriptParams {
            session_id: session.into(),
            after_seq,
            limit: Some(PAGE),
        });
        async move {
            let page = fut.await?;
            let last_event = page.events.last().map(|e| e.seq);
            // The cursor for the next page is the last event returned; at the end it is the
            // project's last seq (nothing of this session lies between them).
            let last_seq = if page.more {
                last_event.unwrap_or(page.last_seq)
            } else {
                page.last_seq.max(last_event.unwrap_or(i64::MIN)).max(after_seq.unwrap_or(0))
            };
            let events = page.events.iter().flat_map(|e| cv::transcript(e).into_iter().map(move |t| (e.seq, t))).collect();
            let meta = page.events.iter().map(|e| (e.seq, cv::event_meta(e))).collect();
            Ok(TranscriptPage { events, meta, last_seq, more: page.more })
        }
        .boxed()
    }

    fn send_message(&self, session: SessionId, text: String) -> CoreResult<()> {
        self.send_message_with(session, text, Vec::new())
    }

    fn send_message_with(&self, session: SessionId, text: String, images: Vec<Attachment>) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let images = image_inputs(&images);
            let s = inner.call::<m::SessionSend>(m::SessionSendParams { session_id: session.into(), text, images }).await?;
            inner.upsert_session(s);
            Ok(())
        }
        .boxed()
    }

    fn set_session_options(
        &self,
        session: SessionId,
        model: Option<Option<String>>,
        effort: Option<Option<Effort>>,
        advisor: Option<Option<String>>,
    ) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let model = model.map(|m| m.as_deref().and_then(model_param));
            let advisor_model = advisor.map(|a| a.as_deref().and_then(model_param));
            let s = inner
                .call::<m::SessionSetOptions>(m::SessionSetOptionsParams { session_id: session.into(), model, effort, advisor_model })
                .await?;
            inner.upsert_session(s);
            Ok(())
        }
        .boxed()
    }

    fn session_btw(&self, session: SessionId, question: String) -> CoreResult<String> {
        let inner = self.inner.clone();
        async move {
            let r = inner.call::<m::SessionBtw>(m::SessionBtwParams { session_id: session.into(), question }).await?;
            Ok(r.btw_id)
        }
        .boxed()
    }

    fn set_limit_action(&self, session: SessionId, action: LimitAction) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let s = inner
                .call::<m::SessionLimitAction>(m::SessionLimitActionParams { session_id: session.into(), action })
                .await?;
            inner.upsert_session(s);
            Ok(())
        }
        .boxed()
    }

    fn edit_from(&self, session: SessionId, seq: i64) -> CoreResult<EditFrom> {
        let inner = self.inner.clone();
        async move {
            let r = inner.call::<m::SessionEditFrom>(m::SessionEditFromParams { session_id: session.into(), seq }).await?;
            inner.upsert_session(r.session);
            Ok(EditFrom { draft: r.draft, conversation_rewound: r.conversation_rewound, note: r.note })
        }
        .boxed()
    }

    fn quick_list(&self) -> CoreResult<QuickChats> {
        let inner = self.inner.clone();
        async move {
            let project_id = inner.project_id()?;
            let r = inner.call::<m::QuickList>(m::ProjectRef { project_id }).await?;
            let mut mx = inner.mirror.lock();
            for s in r.active.iter().chain(r.archived.iter()) {
                mx.sessions.insert(s.id.0.clone(), s.clone());
            }
            Ok(QuickChats {
                active: r.active.as_ref().map(|s| cv::session(s, mx.pending_for(&s.id.0))),
                archived: r.archived.iter().map(|s| cv::session(s, mx.pending_for(&s.id.0))).collect(),
            })
        }
        .boxed()
    }

    fn quick_send(&self, text: String, model: Option<String>, effort: Option<Effort>, advisor_model: Option<String>) -> CoreResult<SessionId> {
        self.quick_send_with(text, Vec::new(), model, effort, advisor_model)
    }

    fn quick_send_with(
        &self,
        text: String,
        images: Vec<Attachment>,
        model: Option<String>,
        effort: Option<Effort>,
        advisor_model: Option<String>,
    ) -> CoreResult<SessionId> {
        let inner = self.inner.clone();
        async move {
            let project_id = inner.project_id()?;
            let model = model.as_deref().and_then(model_param);
            let images = image_inputs(&images);
            let s = inner.call::<m::QuickSend>(m::QuickSendParams { project_id, text, model, effort, advisor_model, images }).await?;
            let id = s.id.0.clone();
            inner.upsert_session(s);
            Ok(id)
        }
        .boxed()
    }

    fn quick_new(&self) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let project_id = inner.project_id()?;
            // The archived chat arrives as `session.updated`.
            inner.call::<m::QuickNew>(m::ProjectRef { project_id }).await?;
            Ok(())
        }
        .boxed()
    }

    fn quick_open(&self, session: SessionId) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let project_id = inner.project_id()?;
            let s = inner.call::<m::QuickOpen>(m::QuickOpenParams { project_id, session_id: session.into() }).await?;
            inner.upsert_session(s);
            Ok(())
        }
        .boxed()
    }

    fn interrupt(&self, session: SessionId) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let s = inner.call::<m::SessionInterrupt>(m::SessionRef { session_id: session.into() }).await?;
            inner.upsert_session(s);
            Ok(())
        }
        .boxed()
    }

    fn stop_session(&self, session: SessionId, card_to: Option<Column>) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let params = m::SessionStopParams { session_id: session.into(), card_to: card_to.map(convert::column_to_proto) };
            let s = inner.call::<m::SessionStop>(params).await?;
            inner.upsert_session(s);
            Ok(())
        }
        .boxed()
    }

    fn resume_session(&self, session: SessionId, text: Option<String>) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let text = text.filter(|t| !t.trim().is_empty());
            let s = inner.call::<m::SessionResume>(m::SessionResumeParams { session_id: session.into(), text }).await?;
            inner.upsert_session(s);
            Ok(())
        }
        .boxed()
    }

    fn take_over(&self, session: SessionId) -> CoreResult<HandoffBrief> {
        let fut = self.inner.call::<m::SessionTakeOver>(m::SessionRef { session_id: session.into() });
        async move { Ok(cv::brief(&fut.await?)) }.boxed()
    }

    fn hand_back(&self, session: SessionId, note: String) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let note = Some(note).filter(|n| !n.trim().is_empty());
            let s = inner.call::<m::SessionHandBack>(m::SessionHandBackParams { session_id: session.into(), note }).await?;
            inner.upsert_session(s);
            Ok(())
        }
        .boxed()
    }

    fn changeset_diff(&self, changeset: ChangesetId) -> CoreResult<ChangesetDiff> {
        let fut = self.inner.call::<m::ReviewDiff>(m::ChangesetRef { changeset_id: changeset.into() });
        async move { Ok(ChangesetDiff { files: crate::model::diff::from_proto(&fut.await?) }) }.boxed()
    }

    fn review_guide(&self, changeset: ChangesetId) -> CoreResult<ReviewGuideState> {
        self.inner.call::<m::ReviewGuideGet>(m::ChangesetRef { changeset_id: changeset.into() }).boxed()
    }

    fn write_review_guide(&self, changeset: ChangesetId) -> CoreResult<ReviewGuideState> {
        self.inner.call::<m::ReviewWriteGuide>(m::ChangesetRef { changeset_id: changeset.into() }).boxed()
    }

    fn request_changes(&self, changeset: ChangesetId, comments: Vec<ReviewComment>, summary: Option<String>) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let params = m::ReviewCommentParams {
                changeset_id: changeset.into(),
                comments: comments.iter().map(cv::review_comment).collect(),
                summary: summary.filter(|s| !s.trim().is_empty()),
            };
            let c = inner.call::<m::ReviewComments>(params).await?;
            inner.upsert_changeset(&c);
            Ok(())
        }
        .boxed()
    }

    fn save_user_edit(&self, changeset: ChangesetId, edit: LineEdit) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let params = m::ReviewEditLinesParams {
                changeset_id: changeset.into(),
                path: edit.file,
                start_line: edit.new_line,
                end_line: edit.new_line,
                expected_old_lines: vec![edit.old_text],
                new_lines: edit.new_text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l).to_string()).collect(),
                message: None,
            };
            let c = inner.call::<m::ReviewEditLines>(params).await?;
            inner.upsert_changeset(&c);
            Ok(())
        }
        .boxed()
    }

    fn approve_and_merge(&self, changeset: ChangesetId, style: MergeStyle, message: Option<String>, stash_overlap: bool) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let params = m::ReviewApproveParams {
                changeset_id: changeset.into(),
                merge_style: Some(cv::merge_style_to_proto(style)),
                message: message.map(|m| m.trim().to_string()).filter(|m| !m.is_empty()),
                stash_overlap,
            };
            let c = inner.call::<m::ReviewApprove>(params).await?;
            inner.upsert_changeset(&c);
            Ok(())
        }
        .boxed()
    }

    fn discard(&self, changeset: ChangesetId, card_to: Option<Column>, reason: Option<String>) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let params = m::ReviewDiscardParams { changeset_id: changeset.into(), reason, card_to: card_to.map(convert::column_to_proto) };
            let c = inner.call::<m::ReviewDiscard>(params).await?;
            inner.upsert_changeset(&c);
            Ok(())
        }
        .boxed()
    }

    fn resolve_conflicts(&self, changeset: ChangesetId, note: Option<String>) -> CoreResult<SessionId> {
        let inner = self.inner.clone();
        async move {
            let s = inner
                .call::<m::ReviewResolveConflicts>(m::ReviewResolveConflictsParams {
                    changeset_id: changeset.into(),
                    note: note.filter(|n| !n.trim().is_empty()),
                })
                .await?;
            let id = s.id.0.clone();
            inner.upsert_session(s);
            Ok(id)
        }
        .boxed()
    }

    fn answer_permission(&self, item: InboxId, decision: PermissionDecision, message: Option<String>) -> CoreResult<()> {
        let fut = self.inner.call::<m::PermissionAnswer>(m::PermissionAnswerParams {
            request_id: item.into(),
            behavior: match decision {
                PermissionDecision::Allow | PermissionDecision::AllowForSession => p::permission::Behavior::Allow,
                PermissionDecision::Deny => p::permission::Behavior::Deny,
            },
            message: message.filter(|m| !m.trim().is_empty()),
            always_allow: decision == PermissionDecision::AllowForSession,
            rule: None,
            updated_input: None,
        });
        // The resolution arrives as `permission.resolved`.
        async move { fut.await.map(|_| ()) }.boxed()
    }

    fn answer_question(&self, request: String, answers: Vec<QuestionAnswer>, skip: bool, message: Option<String>) -> CoreResult<()> {
        let fut = self.inner.call::<m::QuestionAnswer>(m::QuestionAnswerParams {
            request_id: request.into(),
            answers,
            skip,
            message: message.filter(|m| !m.trim().is_empty()),
        });
        // The inbox item leaves with `inbox.updated` (resolved) and the session's state follows.
        async move { fut.await.map(|_| ()) }.boxed()
    }

    fn resolve_inbox(&self, item: InboxId, action: InboxAction) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let params = m::InboxResolveParams { item_id: item.clone().into(), action: cv::inbox_action_to_proto(action) };
            let i = inner.call::<m::InboxResolve>(params).await?;
            if i.state != p::inbox::InboxState::Open {
                inner.emit(CoreEvent::InboxRemoved(item));
            }
            Ok(())
        }
        .boxed()
    }

    // Plugins and panels (docs/RPC.md "plugin.*", "panel.*").

    fn plugins(&self) -> CoreResult<Vec<PluginInfo>> {
        let inner = self.inner.clone();
        async move { Ok(inner.call::<m::PluginList>(m::ProjectRef { project_id: inner.project_id()? }).await?.plugins) }.boxed()
    }

    fn plugin_activate(&self, name: String, fingerprint: Option<String>) -> CoreResult<PluginInfo> {
        let inner = self.inner.clone();
        async move {
            let info = inner.call::<m::PluginActivate>(m::PluginActivateParams { project_id: inner.project_id()?, name, fingerprint }).await?;
            inner.emit(CoreEvent::PluginUpserted(Box::new(info.clone())));
            Ok(info)
        }
        .boxed()
    }

    fn plugin_file(&self, from: PluginFiles, file: p::gateway::PluginFile) -> CoreResult<String> {
        let inner = self.inner.clone();
        async move {
            let name = match from {
                PluginFiles::Library(dir) => return read_plugin_file(&dir, &file),
                PluginFiles::Project(name) => name,
            };
            let project_id = inner.project_id()?;
            let params = m::PluginFileParams { project_id: project_id.clone(), name: name.clone(), path: file.path.clone(), hash: Some(file.hash.clone()) };
            match inner.call::<m::PluginFileGet>(params).await {
                Ok(r) if r.binary => Ok(format!("(binary file, {} bytes; not shown)", r.size)),
                Ok(r) => Ok(r.text),
                Err(e) => {
                    let changed = e.downcast_ref::<CoreError>().is_some_and(|c| c.code == PLUGIN_CHANGED);
                    if changed {
                        // The file is not what the request listed: fetch the request again, so the
                        // viewer shows the plugin's current files (and fingerprint) instead.
                        let list = inner.call::<m::InboxList>(m::InboxListParams { project_id: Some(project_id), include_resolved: false }).await;
                        for item in list.map(|l| l.items).unwrap_or_default() {
                            if item.plugin.as_ref().is_some_and(|r| r.name == name) {
                                if let Some(i) = cv::inbox_item(&item, |_| None) {
                                    inner.emit(CoreEvent::InboxUpserted(i));
                                }
                            }
                        }
                    }
                    Err(e)
                }
            }
        }
        .boxed()
    }

    fn plugin_disable(&self, name: String) -> CoreResult<PluginInfo> {
        let inner = self.inner.clone();
        async move {
            let info = inner.call::<m::PluginDisable>(m::PluginRef { project_id: inner.project_id()?, name }).await?;
            inner.emit(CoreEvent::PluginUpserted(Box::new(info.clone())));
            Ok(info)
        }
        .boxed()
    }

    fn plugin_restart(&self, name: String) -> CoreResult<PluginInfo> {
        let inner = self.inner.clone();
        async move {
            let info = inner.call::<m::PluginRestart>(m::PluginRef { project_id: inner.project_id()?, name }).await?;
            inner.emit(CoreEvent::PluginUpserted(Box::new(info.clone())));
            Ok(info)
        }
        .boxed()
    }

    fn plugin_remove(&self, name: String) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            inner.call::<m::PluginRemove>(m::PluginRef { project_id: inner.project_id()?, name: name.clone() }).await?;
            inner.emit(CoreEvent::PluginRemoved(name));
            Ok(())
        }
        .boxed()
    }

    fn plugin_library(&self) -> CoreResult<Vec<LibraryPlugin>> {
        let inner = self.inner.clone();
        async move {
            let project_id = inner.project_id().ok();
            Ok(inner.call::<m::PluginLibraryList>(m::PluginLibraryListParams { project_id }).await?.plugins)
        }
        .boxed()
    }

    fn plugin_promote(&self, name: String) -> CoreResult<LibraryPlugin> {
        let inner = self.inner.clone();
        async move { inner.call::<m::PluginLibraryPromote>(m::PluginRef { project_id: inner.project_id()?, name }).await }.boxed()
    }

    fn plugin_library_add(&self, name: String) -> CoreResult<PluginInfo> {
        let inner = self.inner.clone();
        async move {
            let info = inner.call::<m::PluginLibraryAdd>(m::PluginRef { project_id: inner.project_id()?, name }).await?;
            inner.emit(CoreEvent::PluginUpserted(Box::new(info.clone())));
            Ok(info)
        }
        .boxed()
    }

    fn plugin_library_update(&self, name: String) -> CoreResult<PluginInfo> {
        let inner = self.inner.clone();
        async move {
            let info = inner.call::<m::PluginLibraryUpdate>(m::PluginRef { project_id: inner.project_id()?, name }).await?;
            inner.emit(CoreEvent::PluginUpserted(Box::new(info.clone())));
            Ok(info)
        }
        .boxed()
    }

    fn panel_fetch(&self, plugin: String, uri: String) -> CoreResult<PanelContent> {
        let inner = self.inner.clone();
        async move { inner.call::<m::PanelFetch>(m::PanelFetchParams { project_id: inner.project_id()?, plugin, uri }).await }.boxed()
    }

    fn panel_call_tool(&self, plugin: String, name: String, arguments: Value, session_id: Option<SessionId>) -> CoreResult<Value> {
        let inner = self.inner.clone();
        async move {
            let params = m::PanelCallToolParams { project_id: inner.project_id()?, plugin, name, arguments, session_id: session_id.map(Into::into) };
            inner.call::<m::PanelCallTool>(params).await
        }
        .boxed()
    }

    fn panel_read_resource(&self, plugin: String, uri: String) -> CoreResult<Value> {
        let inner = self.inner.clone();
        async move { inner.call::<m::PanelReadResource>(m::PanelReadResourceParams { project_id: inner.project_id()?, plugin, uri }).await }.boxed()
    }

    fn panel_message(&self, plugin: String, panel: Option<String>, session_id: Option<SessionId>, text: String) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let params = m::PanelMessageParams { project_id: inner.project_id()?, plugin, panel, session_id: session_id.map(Into::into), text };
            inner.call::<m::PanelMessage>(params).await.map(|_| ())
        }
        .boxed()
    }

    // Audit loop, skills, init (driver-proto `methods.rs`: audit, proposal, check, guideline,
    // manual, skill, init).

    fn audit_start(&self, request: AuditStart) -> CoreResult<SessionId> {
        let inner = self.inner.clone();
        async move {
            let params = m::AuditStartParams {
                project_id: inner.project_id()?,
                reference_repo: request.reference_repo,
                reference_label: request.reference_label,
                hint_id: request.hint_id,
                backend: Some(p::ids::BackendId::claude_code()),
                model: model_param(&request.run.model),
            };
            let s = inner.call::<m::AuditStart>(params).await?;
            let id = s.id.0.clone();
            inner.upsert_session(s);
            Ok(id)
        }
        .boxed()
    }

    fn audit_continue(&self, session: SessionId) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let s = inner.call::<m::AuditContinue>(m::SessionRef { session_id: session.into() }).await?;
            inner.upsert_session(s);
            Ok(())
        }
        .boxed()
    }

    fn proposals(&self, include_decided: bool) -> CoreResult<Vec<audit::Proposal>> {
        let inner = self.inner.clone();
        async move {
            let params = m::ProposalListParams { project_id: inner.project_id()?, include_decided };
            Ok(inner.call::<m::ProposalList>(params).await?.proposals)
        }
        .boxed()
    }

    fn decide_proposal(&self, id: String, decision: ProposalDecision) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            let r = inner.call::<m::ProposalDecide>(cv::decision(inner.project_id()?, id, decision)).await?;
            inner.emit(CoreEvent::ProposalUpdated(Box::new(r.proposal)));
            inner.emit(CoreEvent::InstructionsChanged);
            Ok(())
        }
        .boxed()
    }

    fn check_run(&self, target: Option<ChangesetId>) -> CoreResult<Vec<audit::CheckResult>> {
        let inner = self.inner.clone();
        async move {
            let params = m::CheckRunParams { project_id: inner.project_id()?, changeset_id: target.map(Into::into) };
            Ok(inner.call::<m::CheckRun>(params).await?.results)
        }
        .boxed()
    }

    fn check_list(&self) -> CoreResult<CheckList> {
        let inner = self.inner.clone();
        async move {
            let r = inner.call::<m::CheckList>(m::ProjectRef { project_id: inner.project_id()? }).await?;
            Ok(CheckList { checks: r.checks.into_iter().map(cv::check_entry).collect(), problems: r.problems })
        }
        .boxed()
    }

    fn skill_list(&self) -> CoreResult<Vec<audit::SkillInfo>> {
        let inner = self.inner.clone();
        async move { Ok(inner.call::<m::SkillList>(m::ProjectRef { project_id: inner.project_id()? }).await?.skills) }.boxed()
    }

    fn usage_summary(&self, session: Option<SessionId>) -> CoreResult<UsageSummary> {
        let inner = self.inner.clone();
        async move { Ok(inner.call::<m::UsageSummaryGet>(m::UsageSummaryParams { project_id: inner.project_id()?, session_id: session.map(Into::into) }).await?) }.boxed()
    }

    fn usage_limits(&self, refresh: bool) -> CoreResult<UsageLimits> {
        let inner = self.inner.clone();
        async move { Ok(inner.call::<m::UsageLimitsGet>(m::UsageLimitsParams { backend: None, refresh }).await?) }.boxed()
    }

    fn skill_get(&self, name: String, scope: Option<audit::SkillScope>) -> CoreResult<Vec<audit::ProposalFile>> {
        let inner = self.inner.clone();
        async move {
            let params = m::SkillGetParams { project_id: inner.project_id()?, name, scope };
            Ok(inner.call::<m::SkillGet>(params).await?.files)
        }
        .boxed()
    }

    fn skill_promote(&self, name: String) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            inner.call::<m::SkillPromote>(m::SkillRef { project_id: inner.project_id()?, name }).await?;
            inner.emit(CoreEvent::InstructionsChanged);
            Ok(())
        }
        .boxed()
    }

    fn skill_library_add(&self, name: String) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            inner.call::<m::SkillLibraryAdd>(m::SkillRef { project_id: inner.project_id()?, name }).await?;
            inner.emit(CoreEvent::InstructionsChanged);
            Ok(())
        }
        .boxed()
    }

    fn skill_library_update(&self, name: String) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            inner.call::<m::SkillLibraryUpdate>(m::SkillRef { project_id: inner.project_id()?, name }).await?;
            inner.emit(CoreEvent::InstructionsChanged);
            Ok(())
        }
        .boxed()
    }

    fn skill_remove(&self, name: String) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            inner.call::<m::SkillRemove>(m::SkillRef { project_id: inner.project_id()?, name }).await?;
            inner.emit(CoreEvent::InstructionsChanged);
            Ok(())
        }
        .boxed()
    }

    fn skill_save(&self, name: String, content: String, files: Option<Vec<audit::ProposalFile>>) -> CoreResult<Vec<String>> {
        let inner = self.inner.clone();
        async move {
            let params = m::SkillSaveParams { project_id: inner.project_id()?, name, content, files };
            let r = inner.call::<m::SkillSave>(params).await?;
            inner.emit(CoreEvent::InstructionsChanged);
            Ok(r.changes.into_iter().map(|c| c.path).collect())
        }
        .boxed()
    }

    fn guideline_list(&self) -> CoreResult<GuidelineSet> {
        let inner = self.inner.clone();
        async move {
            let r = inner.call::<m::GuidelineList>(m::ProjectRef { project_id: inner.project_id()? }).await?;
            Ok(GuidelineSet { guidelines: r.guidelines.into_iter().map(cv::guideline).collect(), rendered: r.rendered, standing_tokens: r.standing_tokens })
        }
        .boxed()
    }

    fn manual_get(&self) -> CoreResult<Option<ManualInfo>> {
        let inner = self.inner.clone();
        async move { Ok(inner.call::<m::ManualGet>(m::ProjectRef { project_id: inner.project_id()? }).await?.manual.map(cv::manual)) }.boxed()
    }

    fn manual_ensure(&self) -> CoreResult<ManualInfo> {
        let inner = self.inner.clone();
        async move {
            let r = inner.call::<m::ManualEnsure>(m::ProjectRef { project_id: inner.project_id()? }).await?;
            inner.emit(CoreEvent::InstructionsChanged);
            Ok(cv::manual(r))
        }
        .boxed()
    }

    fn manager_start(&self, prompt: Option<String>) -> CoreResult<SessionId> {
        let inner = self.inner.clone();
        async move {
            let s = inner.call::<m::ManagerStart>(m::ManagerStartParams { project_id: inner.project_id()?, prompt }).await?;
            let id = s.id.0.clone();
            inner.upsert_session(s);
            Ok(id)
        }
        .boxed()
    }

    fn manager_get(&self) -> CoreResult<ManagerInfo> {
        let inner = self.inner.clone();
        async move {
            let r = inner.call::<m::ManagerGet>(m::ProjectRef { project_id: inner.project_id()? }).await?;
            if let Some(s) = r.session.clone() {
                inner.upsert_session(s);
            }
            Ok(cv::manager_info(r))
        }
        .boxed()
    }

    fn manager_save(&self, instructions: String) -> CoreResult<ManagerInfo> {
        let inner = self.inner.clone();
        async move { Ok(cv::manager_info(inner.call::<m::ManagerSave>(m::ManagerSaveParams { project_id: inner.project_id()?, instructions }).await?)) }
            .boxed()
    }

    fn manager_reports(&self) -> CoreResult<Vec<ManagerReport>> {
        let inner = self.inner.clone();
        async move {
            let project_id = inner.project_id()?;
            let mut out = Vec::new();
            let mut after_seq = None;
            // Oldest first, a page at a time; the cursor is the last event of a page.
            loop {
                let params = m::EventsQueryParams {
                    project_id: project_id.clone(),
                    session_id: None,
                    after_seq,
                    limit: Some(PAGE),
                    kinds: Some(vec!["manager_report".into()]),
                };
                let page = inner.call::<m::EventsQuery>(params).await?;
                out.extend(page.events.iter().filter_map(cv::manager_report));
                match page.events.last() {
                    Some(last) if page.more => after_seq = Some(last.seq),
                    _ => break,
                }
            }
            Ok(out)
        }
        .boxed()
    }

    fn init_preview(&self, extra_roots: Vec<String>) -> CoreResult<CliHistoryPreview> {
        let inner = self.inner.clone();
        async move {
            let params = m::InitPreviewParams { project_id: inner.project_id()?, extra_roots };
            Ok(cv::init_preview(inner.call::<m::InitPreview>(params).await?))
        }
        .boxed()
    }

    fn init_start(&self, exclude: Vec<String>, extra_roots: Vec<String>, run: RunSpec) -> CoreResult<SessionId> {
        let inner = self.inner.clone();
        async move {
            let params = m::InitStartParams {
                project_id: inner.project_id()?,
                exclude,
                extra_roots,
                backend: Some(p::ids::BackendId::claude_code()),
                model: model_param(&run.model),
            };
            let s = inner.call::<m::InitStart>(params).await?;
            let id = s.id.0.clone();
            inner.upsert_session(s);
            Ok(id)
        }
        .boxed()
    }

    fn init_status(&self) -> CoreResult<InitStatusInfo> {
        let inner = self.inner.clone();
        async move { inner.call::<m::InitStatus>(m::ProjectRef { project_id: inner.project_id()? }).await }.boxed()
    }

    fn init_outcome(&self) -> CoreResult<InitOutcomeState> {
        let inner = self.inner.clone();
        async move {
            let r = inner.call::<m::InitOutcomeGet>(m::ProjectRef { project_id: inner.project_id()? }).await?;
            Ok(InitOutcomeState { session_id: r.session_id.map(|s| s.0), outcome: r.outcome, applied: r.applied })
        }
        .boxed()
    }

    fn init_apply(&self, apply: InitApply) -> CoreResult<Vec<CardId>> {
        let inner = self.inner.clone();
        async move {
            // Always called, also with nothing kept: it closes the outcome (status Done), which
            // is how "Create nothing" discards the results. One call: the core validates
            // everything before it creates the first card, so it creates all or nothing.
            let params = init_apply_params(inner.project_id()?, apply);
            let created = inner.call::<m::InitApply>(params).await?.cards;
            let mut ids = Vec::with_capacity(created.len());
            for card in &created {
                ids.push(card.id.0.clone());
                inner.emit(CoreEvent::CardUpserted(cv::card(card, 0)));
            }
            Ok(ids)
        }
        .boxed()
    }

    fn mcp_servers(&self) -> CoreResult<Vec<McpServerInfo>> {
        let inner = self.inner.clone();
        async move { Ok(inner.call::<m::McpList>(m::ProjectRef { project_id: inner.project_id()? }).await?.servers) }.boxed()
    }

    fn mcp_save(&self, scope: McpScope, server: McpServerConfig) -> CoreResult<McpServerInfo> {
        let inner = self.inner.clone();
        async move {
            let info = inner.call::<m::McpSave>(p::McpSaveParams { project_id: inner.project_id()?, scope, server }).await?;
            inner.emit(CoreEvent::McpUpserted(Box::new(info.clone())));
            Ok(info)
        }
        .boxed()
    }

    fn mcp_remove(&self, name: String, scope: Option<McpScope>) -> CoreResult<()> {
        let inner = self.inner.clone();
        async move {
            inner.call::<m::McpRemove>(p::McpRef { project_id: inner.project_id()?, name, scope }).await?;
            // The core says what the project sees now (`mcp.removed`, or `mcp.updated` for a
            // global server that a removed project server shadowed).
            Ok(())
        }
        .boxed()
    }

    fn mcp_set_enabled(&self, name: String, enabled: bool) -> CoreResult<McpServerInfo> {
        let inner = self.inner.clone();
        async move {
            let info = inner.call::<m::McpSetEnabled>(p::McpSetEnabledParams { project_id: inner.project_id()?, name, enabled }).await?;
            inner.emit(CoreEvent::McpUpserted(Box::new(info.clone())));
            Ok(info)
        }
        .boxed()
    }

    fn mcp_approve(&self, name: String, fingerprint: Option<String>) -> CoreResult<McpServerInfo> {
        let inner = self.inner.clone();
        async move {
            let info = inner.call::<m::McpApprove>(p::McpApproveParams { project_id: inner.project_id()?, name, fingerprint }).await?;
            inner.emit(CoreEvent::McpUpserted(Box::new(info.clone())));
            Ok(info)
        }
        .boxed()
    }

    fn mcp_reconnect(&self, name: String) -> CoreResult<McpServerInfo> {
        let inner = self.inner.clone();
        async move {
            let info = inner.call::<m::McpReconnect>(p::McpRef { project_id: inner.project_id()?, name, scope: None }).await?;
            inner.emit(CoreEvent::McpUpserted(Box::new(info.clone())));
            Ok(info)
        }
        .boxed()
    }

    fn mcp_secret_set(&self, name: String, value: String) -> CoreResult<McpSecret> {
        let inner = self.inner.clone();
        // The value goes out in this one request and is dropped with it; nothing logs params.
        async move { inner.call::<m::McpSecretSet>(p::McpSecretSetParams { name, value }).await }.boxed()
    }

    fn mcp_secret_delete(&self, name: String) -> CoreResult<McpSecret> {
        let inner = self.inner.clone();
        async move { inner.call::<m::McpSecretDelete>(p::McpSecretRef { name }).await }.boxed()
    }

    fn mcp_secret_status(&self, names: Vec<String>) -> CoreResult<Vec<McpSecret>> {
        let inner = self.inner.clone();
        async move { Ok(inner.call::<m::McpSecretStatus>(p::McpSecretStatusParams { names }).await?.secrets) }.boxed()
    }
}

/// The wire form of an import's confirm: only the fields the user changed go in `edits`.
fn init_apply_params(project_id: p::ProjectId, a: InitApply) -> m::InitApplyParams {
    m::InitApplyParams {
        project_id,
        cards: a.cards,
        plugin_suggestions: a.plugin_suggestions,
        edits: a
            .edits
            .into_iter()
            .map(|e| m::InitCardEdit { index: e.index, title: e.title, description: e.description, acceptance: e.acceptance, state: e.column.map(cv::column_to_proto) })
            .collect(),
        extra: a
            .extra
            .into_iter()
            .map(|d| m::InitExtraCard { title: d.title, description: d.description_md, acceptance: d.acceptance_md, state: d.column.map(cv::column_to_proto) })
            .collect(),
    }
}

/// The model field of a start request: empty or "default" lets the core pick.
fn model_param(model: &str) -> Option<String> {
    Some(model.trim().to_string()).filter(|m| !m.is_empty() && m != "default")
}

#[cfg(test)]
mod init_apply_tests {
    use super::*;

    #[test]
    fn init_apply_sends_only_changed_fields_and_extras() {
        let a = InitApply {
            cards: vec![0, 2],
            edits: vec![InitCardEdit { index: 2, title: Some("Renamed".into()), column: Some(Column::Backlog), ..Default::default() }],
            plugin_suggestions: vec![1],
            extra: vec![CardDraft { title: "Mine".into(), column: Some(Column::Ready), ..Default::default() }],
        };
        let v = serde_json::to_value(init_apply_params(p::ProjectId::new("p"), a)).unwrap();
        assert_eq!(v["cards"], serde_json::json!([0, 2]));
        assert_eq!(v["plugin_suggestions"], serde_json::json!([1]));
        assert_eq!(v["edits"], serde_json::json!([{ "index": 2, "title": "Renamed", "state": "backlog" }]));
        assert_eq!(v["extra"][0]["title"], "Mine");
        assert_eq!(v["extra"][0]["state"], "ready");
        // Nothing kept: the call still goes out (it closes the outcome) without edits or extras.
        let v = serde_json::to_value(init_apply_params(p::ProjectId::new("p"), InitApply::default())).unwrap();
        assert!(v.get("edits").is_none() && v.get("extra").is_none());
    }

    #[test]
    fn model_param_lets_core_pick() {
        assert_eq!(model_param(" "), None);
        assert_eq!(model_param("default"), None);
        assert_eq!(model_param(" opus "), Some("opus".into()));
    }
}
