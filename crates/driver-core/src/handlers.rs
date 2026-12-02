//! Method handlers: one function per JSON-RPC method, dispatched on the method name.
//! Params are decoded into the typed structs of `driver_proto::methods`; missing or
//! `null` params count as `{}`.

use std::future::Future;
use std::sync::{Arc, Mutex};

use driver_proto::methods::{self as m, *};
use driver_proto::notifications::{CardDeleted, CardDeletedParams, ProjectUpdated};
use driver_proto::{
    Author, Card, CardState, ErrorCode, EventData, MessageOrigin, Method, Project, ProjectSettings,
    RpcError, PROTOCOL_VERSION,
};
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::agreement;
use crate::app::{App, ProjectCtx};
use crate::audit;
use crate::auth::Role;
use crate::board;
use crate::cleanup;
use crate::connections;
use crate::error::{CoreError, CoreResult};
use crate::gateway;
use crate::inbox;
use crate::permissions;
use crate::plugins;
use crate::project;
use crate::questions;
use crate::quick;
use crate::review::{blocking, flow, Git};
use crate::sessions;
use crate::util;
use driver_proto::transport::token_file;

/// Client name the `mcp-bridge` subcommand uses.
pub const BRIDGE_CLIENT: &str = "mcp-bridge";

/// Per-connection state.
pub struct Conn {
    pub id: u64,
    pub client_name: Mutex<Option<String>>,
    /// Set by `initialize` from the credential it carries.
    pub role: Mutex<Role>,
    /// `None` until `subscribe`: no notifications.
    pub filter: watch::Sender<Option<SubscribeParams>>,
}

impl Conn {
    pub fn new(id: u64) -> Conn {
        Conn {
            id,
            client_name: Mutex::new(None),
            role: Mutex::new(Role::Unauthenticated),
            filter: watch::channel(None).0,
        }
    }
    pub fn role(&self) -> Role {
        self.role.lock().unwrap().clone()
    }
    /// A bridge may act only for its own session.
    fn check_bridge_session(&self, session: &driver_proto::SessionId) -> CoreResult<()> {
        match self.role() {
            Role::Bridge(s) if &s == session => Ok(()),
            _ => Err(CoreError::new(
                ErrorCode::Forbidden,
                format!("this bridge connection does not belong to session {session}"),
            )),
        }
    }
}

/// Role check before dispatch: `initialize` is open to everyone, `bridge.*` only to a
/// bridge, everything else only to a user client.
fn authorize(data_dir: &std::path::Path, role: Role, method: &str) -> Result<(), RpcError> {
    if method == m::Initialize::NAME {
        return Ok(());
    }
    let bridge_method = method.starts_with("bridge.");
    let msg = match (role, bridge_method) {
        (Role::User, false) | (Role::Bridge(_), true) => return Ok(()),
        (Role::User, true) => "bridge.* methods are reserved for the core's mcp-bridge".to_string(),
        (Role::Bridge(_), false) => "the mcp-bridge connection may only call bridge.* methods".to_string(),
        (Role::Unauthenticated, _) => format!(
            "this connection is not authenticated: send the caller token from {} as `token` in initialize",
            util::slash(&token_file(data_dir))
        ),
    };
    Err(RpcError::new(ErrorCode::Forbidden, msg))
}

async fn typed<M, F, Fut>(params: Value, f: F) -> CoreResult<Value>
where
    M: Method,
    F: FnOnce(M::Params) -> Fut,
    Fut: Future<Output = CoreResult<M::Result>>,
{
    let params = if params.is_null() { json!({}) } else { params };
    let p: M::Params = serde_json::from_value(params)
        .map_err(|e| CoreError::invalid_params(format!("invalid params for {}: {e}", M::NAME)))?;
    let r = f(p).await?;
    Ok(serde_json::to_value(r)?)
}

macro_rules! route {
    ($method:expr, $params:expr, { $($M:ty => $f:expr,)* }) => {
        match $method {
            $( n if n == <$M as Method>::NAME => typed::<$M, _, _>($params, $f).await, )*
            other => Err(CoreError::new(ErrorCode::MethodNotFound, format!("unknown method {other}"))),
        }
    };
}

/// Methods allowed while the core shuts down.
const DURING_SHUTDOWN: &[&str] = &[
    m::Initialize::NAME,
    m::Shutdown::NAME,
    m::Subscribe::NAME,
    m::Unsubscribe::NAME,
];

/// Handle one request.
pub async fn dispatch(
    app: &Arc<App>,
    conn: &Conn,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    authorize(&app.paths.root, conn.role(), method)?;
    // Credentials ride along in the initialize params (`InitializeAuth`).
    let cred: InitializeAuth = if method == m::Initialize::NAME {
        serde_json::from_value(params.clone()).unwrap_or_default()
    } else {
        InitializeAuth::default()
    };
    // Reverse mode and tool scope ride along in the session.start params.
    let start_extra: driver_proto::SessionStartExtra =
        if method == m::SessionStart::NAME && params.is_object() {
            serde_json::from_value(params.clone()).map_err(|e| {
                CoreError::invalid_params(format!("invalid params for session.start: {e}")).to_rpc()
            })?
        } else {
            Default::default()
        };
    if app.is_shutting_down() && !DURING_SHUTDOWN.contains(&method) {
        return Err(RpcError::new(
            ErrorCode::ShuttingDown,
            "the core is shutting down",
        ));
    }
    let r = route!(method, params, {
        Initialize => |p| initialize(app, conn, p, cred),
        Shutdown => |_p: Empty| async move {
            let app = app.clone();
            tokio::spawn(async move { app.shutdown("requested by a client").await });
            Ok(Empty {})
        },
        Subscribe => |p| subscribe(app, conn, p),
        Unsubscribe => |_p: Empty| async move {
            conn.filter.send_replace(None);
            Ok(Empty {})
        },
        BackendList => |_p: Empty| async move { Ok(BackendListResult { backends: app.refresh_backends().await }) },

        ProjectOpen => |p: ProjectOpenParams| async move {
            let ctx = app.open_project(&p.path).await?;
            Ok(app.project_view(&ctx).await)
        },
        ProjectInitGit => |p| project_init_git(app, p),
        ProjectList => |_p: Empty| project_list(app),
        ProjectGet => |p: ProjectRef| async move {
            let ctx = app.project(&p.project_id)?;
            Ok(app.project_view(&ctx).await)
        },
        ProjectUpdateSettings => |p| project_update_settings(app, p),
        ProjectClose => |p: ProjectRef| async move {
            app.close_project(&p.project_id).await?;
            Ok(Empty {})
        },
        ProjectSnapshot => |p| project_snapshot(app, p),

        CardList => |p: CardListParams| async move {
            let ctx = app.project(&p.project_id)?;
            let mut cards = ctx.board.list()?;
            cards.retain(|c| p.state.is_none_or(|s| c.state == s));
            if let Some(parent) = &p.parent {
                let kids = board::children(&cards, parent);
                cards = board::plan_order(&kids).into_iter().cloned().collect();
            }
            Ok(CardListResult { cards })
        },
        CardGet => |p: CardRef| async move { app.project(&p.project_id)?.board.get(&p.card_id) },
        CardCreate => |p| card_create(app, p),
        CardUpdate => |p| card_update(app, p),
        CardMove => |p: CardMoveParams| async move {
            let ctx = app.project(&p.project_id)?;
            let before = ctx.board.get(&p.card_id)?;
            let card = app.move_card_to(&ctx, &p.card_id, p.state, p.index.map(|i| i as usize), "moved by the user")?;
            crate::plan::card_updated(&app, &ctx, &before, &card);
            Ok(card)
        },
        CardDelete => |p| card_delete(app, p),

        AgreementGet => |p: ProjectRef| async move { Ok(agreement_view(app, &*app.project(&p.project_id)?)) },
        AgreementSet => |p: AgreementSetParams| async move {
            let ctx = app.project(&p.project_id)?;
            app.set_agreement(&ctx, p.agreement)?;
            Ok(agreement_view(app, &ctx))
        },
        AgreementCompile => |p: AgreementCompileParams| async move {
            let ctx = app.project(&p.project_id)?;
            Ok(agreement::compile(&ctx.agreement(), p.preset, p.card_id.as_ref(), p.workspace))
        },

        SessionStart => |p| sessions::start(app, p, start_extra),
        SessionList => |p: SessionListParams| async move {
            if let Some(id) = &p.project_id {
                app.project(id)?;
            }
            Ok(SessionListResult { sessions: sessions::list(app, &p) })
        },
        SessionGet => |p: SessionRef| async move { Ok(app.session(&p.session_id)?.snapshot()) },
        SessionSend => |p: SessionSendParams| async move {
            let s = app.session(&p.session_id)?;
            // Checked and stored before anything else: a refused image changes nothing.
            let images = app.blobs().ingest(&p.images)?;
            sessions::send_with(app, &s, &p.text, &images, MessageOrigin::User).await
        },
        BlobPath => |p: BlobPathParams| async move {
            match app.blobs().find(&p.sha256) {
                Some((path, r)) => Ok(BlobPathResult {
                    path: util::slash(&path),
                    media_type: r.media_type,
                    size: r.size,
                }),
                None => Err(CoreError::not_found(format!("blob {}", p.sha256))),
            }
        },
        SessionInterrupt => |p: SessionRef| async move { sessions::interrupt(app, &app.session(&p.session_id)?).await },
        SessionStop => |p: SessionStopParams| async move {
            let s = app.session(&p.session_id)?;
            quick::refuse(&s.snapshot(), "stopped")?;
            sessions::stop(app, &s, sessions::card_destination(p.card_to)?).await
        },
        SessionResume => |p: SessionResumeParams| async move {
            sessions::resume(app, &app.session(&p.session_id)?, p.text).await
        },
        SessionTakeOver => |p: SessionRef| async move {
            let s = app.session(&p.session_id)?;
            quick::refuse(&s.snapshot(), "taken over")?;
            sessions::take_over(app, &s).await
        },
        SessionHandBack => |p: SessionHandBackParams| async move {
            sessions::hand_back(app, &app.session(&p.session_id)?, p.note).await
        },
        SessionBrief => |p: SessionRef| async move { sessions::brief(app, &app.session(&p.session_id)?).await },
        SessionTranscript => |p: SessionTranscriptParams| async move {
            let s = app.session(&p.session_id)?;
            s.project.store.query(Some(&p.session_id), p.after_seq, p.limit, None)
        },
        SessionSetOptions => |p: SessionSetOptionsParams| async move {
            let s = app.session(&p.session_id)?;
            sessions::set_options(app, &s, p.model, p.effort, p.advisor_model)
        },
        SessionLimitAction => |p: SessionLimitActionParams| async move {
            let s = app.session(&p.session_id)?;
            crate::limits::set_action(app, &s, p.action)
        },
        SessionEditFrom => |p: SessionEditFromParams| async move {
            let s = app.session(&p.session_id)?;
            crate::review::checkpoint::edit_from(app, &s, p.seq).await
        },

        QuickGet => |p: ProjectRef| async move { quick::get(app, &p.project_id) },
        QuickSend => |p| quick::send(app, p),
        QuickNew => |p: ProjectRef| async move {
            quick::new_chat(app, &p.project_id).await?;
            Ok(Empty {})
        },
        QuickList => |p: ProjectRef| async move { quick::list(app, &p.project_id) },
        QuickOpen => |p| quick::open(app, p),

        PermissionList => |p: PermissionListParams| async move {
            let mut requests = Vec::new();
            for ctx in app.projects_filtered(p.project_id.as_ref())? {
                requests.extend(permissions::list(&ctx, p.session_id.as_ref(), p.include_resolved));
            }
            Ok(PermissionListResult { requests })
        },
        PermissionAnswer => |p| permissions::answer(app, p),
        QuestionList => |p: QuestionListParams| async move {
            let mut questions = Vec::new();
            for ctx in app.projects_filtered(p.project_id.as_ref())? {
                questions.extend(questions::list(&ctx, p.session_id.as_ref(), p.include_resolved));
            }
            Ok(QuestionListResult { questions })
        },
        QuestionAnswer => |p: QuestionAnswerParams| async move { questions::answer(app, p) },
        BridgePermission => |p: BridgePermissionParams| async move {
            conn.check_bridge_session(&p.session_id)?;
            Ok(permissions::on_bridge(app, p).await)
        },
        BridgeCancel => |p: BridgeCancelParams| async move {
            conn.check_bridge_session(&p.session_id)?;
            permissions::on_cancel(app, p);
            Ok(Empty {})
        },
        BridgeGatewayFind => |p: driver_proto::GatewayFindParams| async move {
            conn.check_bridge_session(&p.session_id)?;
            gateway::find(app, p).await
        },
        BridgeGatewayDescribe => |p: driver_proto::GatewayDescribeParams| async move {
            conn.check_bridge_session(&p.session_id)?;
            gateway::describe(app, p).await
        },
        BridgeGatewayCall => |p: driver_proto::GatewayCallParams| async move {
            conn.check_bridge_session(&p.session_id)?;
            gateway::call(app, p).await
        },
        BridgeGatewayServed => |p: driver_proto::GatewayServedParams| async move {
            conn.check_bridge_session(&p.session_id)?;
            gateway::served(app, p)
        },

        PluginList => |p: ProjectRef| async move {
            let ctx = app.project(&p.project_id)?;
            Ok(PluginListResult { plugins: plugins::list(app, &ctx) })
        },
        PluginGet => |p: PluginRef| async move { plugins::get(app, &*app.project(&p.project_id)?, &p.name) },
        PluginActivate => |p: PluginActivateParams| async move {
            let ctx = app.project(&p.project_id)?;
            plugins::activate(app, &ctx, &p.name, p.fingerprint.as_deref()).await
        },
        PluginDisable => |p: PluginRef| async move {
            plugins::disable(app, &app.project(&p.project_id)?, &p.name).await
        },
        PluginRestart => |p: PluginRef| async move {
            plugins::restart(app, &app.project(&p.project_id)?, &p.name).await
        },
        PluginRemove => |p: PluginRef| async move {
            plugins::remove(app, &app.project(&p.project_id)?, &p.name).await?;
            Ok(Empty {})
        },
        PluginLibraryList => |p: PluginLibraryListParams| async move {
            let ctx = match &p.project_id {
                Some(id) => Some(app.project(id)?),
                None => None,
            };
            Ok(PluginLibraryListResult { plugins: plugins::library::list(app, ctx.as_deref()) })
        },
        PluginLibraryPromote => |p: PluginRef| async move {
            plugins::library::promote(app, &app.project(&p.project_id)?, &p.name).await
        },
        PluginLibraryAdd => |p: PluginRef| async move {
            plugins::library::add(app, &app.project(&p.project_id)?, &p.name).await
        },
        PluginLibraryUpdate => |p: PluginRef| async move {
            plugins::library::update(app, &app.project(&p.project_id)?, &p.name).await
        },
        PluginFileGet => |p: PluginFileParams| async move {
            let ctx = app.project(&p.project_id)?;
            blocking(move || plugins::file(&ctx, &p)).await
        },

        PanelList => |p: ProjectRef| async move {
            Ok(PanelListResult { panels: plugins::panels::list(&*app.project(&p.project_id)?) })
        },
        PanelFetch => |p: PanelFetchParams| async move {
            plugins::panels::fetch(app, &app.project(&p.project_id)?, &p.plugin, &p.uri).await
        },
        PanelCallTool => |p: PanelCallToolParams| async move {
            let ctx = app.project(&p.project_id)?;
            plugins::panels::call_tool(app, &ctx, p).await
        },
        PanelReadResource => |p: PanelReadResourceParams| async move {
            let ctx = app.project(&p.project_id)?;
            plugins::panels::read_resource(app, &ctx, p).await
        },
        PanelMessage => |p: PanelMessageParams| async move {
            let ctx = app.project(&p.project_id)?;
            plugins::panels::message(app, &ctx, p)
        },

        ReviewQueue => |p: ReviewQueueParams| async move {
            let ctx = app.project(&p.project_id)?;
            Ok(ReviewQueueResult { entries: flow::queue(app, &ctx, p.include_final) })
        },
        ReviewGet => |p: ChangesetRef| async move { Ok(flow::find(app, &p.changeset_id)?.1) },
        ReviewDiff => |p: ChangesetRef| async move { flow::diff(app, &p.changeset_id).await },
        ReviewGuideGet => |p: ChangesetRef| async move { crate::review::guide::state(app, &p.changeset_id) },
        ReviewWriteGuide => |p: ChangesetRef| async move { crate::review::guide::write(app, &p.changeset_id).await },
        ReviewComments => |p| flow::comment(app, p),
        ReviewEdit => |p| flow::edit(app, p),
        ReviewEditLines => |p| flow::edit_lines(app, p),
        ReviewApprove => |p| flow::approve(app, p),
        ReviewDiscard => |p| flow::discard(app, p),
        ReviewRequestUpdate => |p| flow::request_update(app, p),
        ReviewResolveConflicts => |p| flow::resolve_conflicts(app, p),

        InboxList => |p: InboxListParams| async move {
            let mut items = Vec::new();
            for ctx in app.projects_filtered(p.project_id.as_ref())? {
                items.extend(inbox::list(&ctx, p.include_resolved));
            }
            Ok(InboxListResult { items })
        },
        InboxResolve => |p| cleanup::resolve(app, p),

        ProposalList => |p| audit::proposal_list(app, p),
        ProposalGet => |p| audit::proposal_get(app, p),
        ProposalDecide => |p| audit::decide(app, p),
        AuditSignals => |p| audit::signals(app, p),
        AuditCheck => |p| audit::check(app, p),
        AuditStart => |p| audit::start(app, p),
        AuditContinue => |p| audit::audit_continue(app, p),
        ManagerStart => |p| crate::manage::rpc_start(app, p),
        ManagerGet => |p: ProjectRef| async move { crate::manage::rpc_get(app, &p.project_id) },
        ManagerSave => |p| async move { crate::manage::rpc_save(app, p) },
        CheckList => |p| audit::checks::list(app, p),
        CheckRun => |p| audit::checks::run(app, p),
        GuidelineList => |p| audit::guideline_list(app, p),
        ManualGet => |p| audit::manual_get(app, p),
        ManualEnsure => |p| audit::manual_ensure(app, p),
        SkillList => |p| audit::skills::list(app, p),
        SkillGet => |p| audit::skills::get(app, p),
        SkillPromote => |p| audit::skills::promote(app, p),
        SkillLibraryAdd => |p| audit::skills::library_add(app, p),
        SkillLibraryUpdate => |p| audit::skills::library_update(app, p),
        SkillSave => |p| audit::skills::save(app, p),
        SkillRemove => |p| audit::skills::remove(app, p),
        InitPreview => |p| audit::init::preview(app, p),
        InitStart => |p| audit::init::start(app, p),
        InitStatus => |p| audit::init::status(app, p),
        InitOutcomeGet => |p| audit::init::outcome(app, p),
        InitApply => |p| audit::init::apply(app, p),
        SessionBtw => |p| crate::btw::ask(app, p),
        UsageSummaryGet => |p| crate::usage::summary(app, p),
        UsageLimitsGet => |p| crate::usage::limits(app, p),

        EventsQuery => |p: EventsQueryParams| async move {
            let ctx = app.project(&p.project_id)?;
            ctx.store.query(p.session_id.as_ref(), p.after_seq, p.limit, p.kinds.as_deref())
        },

        McpList => |p: ProjectRef| async move {
            let ctx = app.project(&p.project_id)?;
            Ok(driver_proto::McpListResult { servers: connections::list(app, &ctx) })
        },
        McpSave => |p| async move { connections::save(app, p) },
        McpRemove => |p| async move { connections::remove(app, p) },
        McpSetEnabled => |p| async move { connections::set_enabled(app, p) },
        McpApprove => |p| async move { connections::approve(app, p) },
        McpReconnect => |p| connections::reconnect(app, p),
        // The value goes to the keychain only; params are never logged.
        McpSecretSet => |p| async move { connections::secret_set(app, p) },
        McpSecretDelete => |p| async move { connections::secret_delete(app, p) },
        McpSecretStatus => |p| async move { connections::secret_status(p) },
    });
    r.map_err(|e| e.to_rpc())
}

// ---------------------------------------------------------------------- core

async fn initialize(
    app: &Arc<App>,
    conn: &Conn,
    p: InitializeParams,
    cred: InitializeAuth,
) -> CoreResult<InitializeResult> {
    if p.protocol_version != PROTOCOL_VERSION {
        return Err(CoreError::with_data(
            ErrorCode::VersionMismatch,
            format!(
                "protocol version {} is not supported (core speaks {PROTOCOL_VERSION})",
                p.protocol_version
            ),
            json!({ "supported": PROTOCOL_VERSION }),
        ));
    }
    *conn.client_name.lock().unwrap() = Some(p.client_name.clone());
    let role = app.auth.role(&cred);
    if role == Role::Unauthenticated && (cred.token.is_some() || cred.bridge_secret.is_some()) {
        tracing::warn!(
            "connection {} ({}): credential rejected",
            conn.id,
            p.client_name
        );
    }
    *conn.role.lock().unwrap() = role.clone();
    tracing::debug!(
        "connection {}: {} {} as {:?}",
        conn.id,
        p.client_name,
        p.client_version.unwrap_or_default(),
        role.proto()
    );
    Ok(InitializeResult {
        protocol_version: PROTOCOL_VERSION,
        core_version: env!("CARGO_PKG_VERSION").to_string(),
        pid: std::process::id(),
        data_dir: util::slash(&app.paths.root),
        socket: app.cfg.socket.clone(),
        backends: app.backends(),
        role: role.proto(),
    })
}

async fn subscribe(app: &Arc<App>, conn: &Conn, p: SubscribeParams) -> CoreResult<SubscribeResult> {
    // Filter first, then read the sequence numbers: an event appended in between is
    // both delivered and counted; clients de-duplicate by `seq`.
    conn.filter.send_replace(Some(p.clone()));
    let mut last_seq = std::collections::BTreeMap::new();
    for ctx in app.open_projects() {
        if p.project_ids
            .as_ref()
            .is_none_or(|ids| ids.contains(&ctx.id))
        {
            last_seq.insert(ctx.id.clone(), ctx.store.last_seq()?);
        }
    }
    Ok(SubscribeResult { last_seq })
}

// ---------------------------------------------------------------------- projects

async fn project_snapshot(
    app: &Arc<App>,
    p: ProjectSnapshotParams,
) -> CoreResult<ProjectSnapshotResult> {
    let ctx = match (&p.project_id, &p.path) {
        (Some(id), None) => app.project(id)?,
        (None, Some(path)) => app.open_project(path).await?,
        _ => {
            return Err(CoreError::invalid_params(
                "pass exactly one of project_id and path",
            ))
        }
    };
    // Read the log position first: everything below is at least this new, and later
    // events arrive as notifications (de-duplicated by seq).
    let last_seq = ctx.store.last_seq()?;
    let project = app.project_view(&ctx).await;
    let cards = ctx.board.list()?;
    let sessions = sessions::list(
        app,
        &SessionListParams {
            project_id: Some(ctx.id.clone()),
            card_id: None,
            include_final: p.include_final,
        },
    );
    Ok(ProjectSnapshotResult {
        project,
        cards,
        sessions,
        queue: flow::queue(app, &ctx, p.include_final),
        inbox: inbox::list(&ctx, false),
        permissions: permissions::list(&ctx, None, false),
        questions: questions::list(&ctx, None, false),
        last_seq,
    })
}

async fn project_init_git(app: &Arc<App>, p: ProjectOpenParams) -> CoreResult<Project> {
    let path = std::path::PathBuf::from(&p.path);
    if !path.is_dir() {
        return Err(CoreError::not_found(format!("folder {}", p.path)));
    }
    if Git::toplevel(&path).is_none() {
        let p2 = path.clone();
        blocking(move || Git::init_repo(&p2)).await?;
    }
    let ctx = app.open_project(&p.path).await?;
    Ok(app.project_view(&ctx).await)
}

async fn project_list(app: &Arc<App>) -> CoreResult<ProjectListResult> {
    let mut projects = Vec::new();
    for ctx in app.open_projects() {
        projects.push(app.project_view(&ctx).await);
    }
    for e in app.registry.load() {
        if projects.iter().any(|p| p.id == e.id) {
            continue;
        }
        let root = std::path::PathBuf::from(&e.root);
        projects.push(Project {
            id: e.id.clone(),
            name: project::display_name(&root),
            root: e.root.clone(),
            data_dir: util::slash(&app.paths.project_dir(&e.id)),
            settings: if root.is_dir() {
                project::load_settings(&root)
            } else {
                ProjectSettings::default()
            },
            current_branch: None,
            has_commits: false,
            open: false,
        });
    }
    Ok(ProjectListResult { projects })
}

async fn project_update_settings(
    app: &Arc<App>,
    p: ProjectUpdateSettingsParams,
) -> CoreResult<Project> {
    let ctx = app.project(&p.project_id)?;
    if p.settings.session_cap == Some(0) {
        return Err(CoreError::invalid_params(
            "session_cap must be at least 1 (or null for no cap)",
        ));
    }
    app.adapter(&p.settings.default_backend)?;
    let (root, git, s) = (ctx.root.clone(), ctx.git.clone(), p.settings.clone());
    blocking(move || {
        project::save_settings(&root, &s)?;
        project::apply_commit_rule(&git, s.commit_rule)?;
        Ok(())
    })
    .await?;
    let new_preset = p.settings.default_preset;
    *ctx.settings.lock().unwrap() = p.settings;
    // One project preset: the agreement's base follows `default_preset`.
    let a = ctx.agreement();
    if a.preset != new_preset {
        app.set_agreement(
            &ctx,
            driver_proto::agreement::WorkingAgreement {
                preset: new_preset,
                ..a
            },
        )?;
    }
    let view = app.project_view(&ctx).await;
    app.bus
        .publish::<ProjectUpdated>(Some(&ctx.id), None, &view);
    Ok(view)
}

fn agreement_view(app: &App, p: &ProjectCtx) -> AgreementView {
    let a = p.agreement();
    AgreementView {
        project_id: p.id.clone(),
        compiled: agreement::compile(&a, None, None, None),
        agreement: a,
        path: util::slash(&app.paths.agreement_file(&p.id)),
    }
}

// ---------------------------------------------------------------------- cards

async fn card_create(app: &Arc<App>, p: CardCreateParams) -> CoreResult<Card> {
    let ctx = app.project(&p.project_id)?;
    let card = {
        let _g = ctx.board_lock.lock().unwrap();
        let deps = ctx.board.check_depends_on(None, &p.depends_on)?;
        if let Some(parent) = &p.parent {
            ctx.board.check_parent(None, parent)?;
        }
        let model = p.model.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
        let card = ctx.board.create(
            &p.title,
            &p.description,
            &p.acceptance,
            p.state,
            Author::User,
        )?;
        if deps.is_empty() && p.parent.is_none() && model.is_none() && p.effort.is_none() {
            card
        } else {
            ctx.board.update(&card.id, |c| {
                c.depends_on = deps;
                c.parent = p.parent;
                c.model = model;
                c.effort = p.effort;
            })?
        }
    };
    app.record(
        &ctx,
        None,
        EventData::CardCreated {
            card_id: card.id.clone(),
            title: card.title.clone(),
        },
    );
    app.publish_card(&ctx, &card);
    crate::plan::card_created(app, &ctx, &card);
    crate::manage::card_created(app, &ctx, &card);
    Ok(card)
}

async fn card_update(app: &Arc<App>, p: CardUpdateParams) -> CoreResult<Card> {
    let ctx = app.project(&p.project_id)?;
    if p.title.as_deref().is_some_and(|t| t.trim().is_empty()) {
        return Err(CoreError::invalid_params("card title is empty"));
    }
    let (before, card) = {
        let _g = ctx.board_lock.lock().unwrap();
        let deps = match &p.depends_on {
            Some(d) => Some(ctx.board.check_depends_on(Some(&p.card_id), d)?),
            None => None,
        };
        if let Some(Some(parent)) = &p.parent {
            ctx.board.check_parent(Some(&p.card_id), parent)?;
        }
        let before = ctx.board.get(&p.card_id)?;
        let card = ctx.board.update(&p.card_id, |c| {
            if let Some(d) = deps {
                c.depends_on = d;
            }
            if let Some(parent) = p.parent {
                c.parent = parent;
            }
            if let Some(m) = p.model {
                c.model = m.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
            }
            if let Some(e) = p.effort {
                c.effort = e;
            }
            if let Some(t) = p.title {
                c.title = t.trim().to_string();
            }
            if let Some(d) = p.description {
                c.description = d.trim_end().to_string();
            }
            if let Some(a) = p.acceptance {
                c.acceptance = a.trim_end().to_string();
            }
            // An agent's card the user edits becomes theirs: agents no longer rewrite it.
            if c.author == Author::Agent && *c != before {
                c.author = Author::User;
            }
        })?;
        (before, card)
    };
    app.record(
        &ctx,
        None,
        EventData::CardUpdated {
            card_id: card.id.clone(),
        },
    );
    app.publish_card(&ctx, &card);
    crate::plan::card_updated(app, &ctx, &before, &card);
    Ok(card)
}

async fn card_delete(app: &Arc<App>, p: CardRef) -> CoreResult<Empty> {
    let ctx = app.project(&p.project_id)?;
    let card = ctx.board.get(&p.card_id)?;
    if card.state == CardState::InProgress
        && app.sessions_of(Some(&ctx.id)).iter().any(|s| {
            let r = s.snapshot();
            (r.card_id.as_ref() == Some(&card.id) || r.also_card_ids.contains(&card.id))
                && !r.state.is_final()
        })
    {
        return Err(CoreError::invalid_state(
            "a session is working on this card; stop it first",
        ));
    }
    // Cards that depended on it lose the dependency, and its children their parent (no
    // dangling ids on disk).
    let dependents = {
        let _g = ctx.board_lock.lock().unwrap();
        ctx.board.delete(&p.card_id)?;
        ctx.board.drop_dependency(&p.card_id).unwrap_or_else(|e| {
            tracing::warn!("cannot drop card {} from its dependents: {e}", p.card_id);
            Vec::new()
        })
    };
    for c in &dependents {
        app.publish_card(&ctx, c);
    }
    crate::plan::card_deleted(app, &ctx, &card);
    app.record(
        &ctx,
        None,
        EventData::CardDeleted {
            card_id: p.card_id.clone(),
        },
    );
    app.bus.publish::<CardDeleted>(
        Some(&ctx.id),
        None,
        &CardDeletedParams {
            project_id: ctx.id.clone(),
            card_id: p.card_id,
        },
    );
    Ok(Empty {})
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver_proto::SessionId;

    #[test]
    fn roles_gate_methods() {
        let dir = std::path::Path::new("/data");
        let forbidden =
            |r: Result<(), RpcError>| r.unwrap_err().code == ErrorCode::Forbidden as i64;
        for role in [
            Role::Unauthenticated,
            Role::User,
            Role::Bridge(SessionId::new("s1")),
        ] {
            assert!(authorize(dir, role, "initialize").is_ok());
        }
        let e = authorize(dir, Role::Unauthenticated, "project.list").unwrap_err();
        assert_eq!(e.code, ErrorCode::Forbidden as i64);
        assert!(e.message.contains("/data/core.token"), "{}", e.message);
        assert!(forbidden(authorize(
            dir,
            Role::Unauthenticated,
            "bridge.permission"
        )));
        assert!(authorize(dir, Role::User, "project.list").is_ok());
        assert!(forbidden(authorize(dir, Role::User, "bridge.permission")));
        let bridge = Role::Bridge(SessionId::new("s1"));
        assert!(authorize(dir, bridge.clone(), "bridge.permission").is_ok());
        assert!(forbidden(authorize(dir, bridge.clone(), "project.list")));
        assert!(forbidden(authorize(dir, bridge.clone(), "review.approve")));
        // Plugin activation, the library and panels are user-only; the gateway is
        // bridge-only.
        for user_only in [
            "plugin.activate",
            "plugin.disable",
            "plugin.remove",
            "plugin.library.promote",
            "plugin.library.add",
            "panel.call_tool",
            "panel.read_resource",
            "panel.message",
            "plugin.file",
            // The audit loop: proposals, checks, skills, guidelines, the manual guide,
            // audit and init sessions.
            "proposal.list",
            "proposal.get",
            "proposal.decide",
            "audit.signals",
            "audit.check",
            "audit.start",
            "audit.continue",
            // The project manager: started, set up and instructed by the user.
            "manager.start",
            "manager.get",
            "manager.save",
            "check.list",
            "check.run",
            "guideline.list",
            "manual.get",
            "manual.ensure",
            "skill.list",
            "skill.get",
            "skill.promote",
            "skill.library.add",
            "skill.library.update",
            "skill.save",
            "skill.remove",
            "init.preview",
            "init.start",
            "init.status",
            "init.outcome",
            "init.apply",
            // Sends a prepared message to a session: the user's decision, never an agent's.
            "review.resolve_conflicts",
            "review.request_update",
            // Answers to the agent's own questions come from the user only.
            "question.list",
            "question.answer",
            // External MCP servers and their secrets: the user's (agents use the
            // gateway's mcp.* tools, which never approve or touch secrets).
            "mcp.list",
            "mcp.save",
            "mcp.remove",
            "mcp.set_enabled",
            "mcp.approve",
            "mcp.reconnect",
            "mcp.secret_set",
            "mcp.secret_delete",
            "mcp.secret_status",
        ] {
            assert!(forbidden(authorize(dir, bridge.clone(), user_only)), "{user_only}");
            assert!(authorize(dir, Role::User, user_only).is_ok());
        }
        assert!(authorize(dir, bridge, "bridge.gateway.call").is_ok());
        assert!(forbidden(authorize(dir, Role::User, "bridge.gateway.call")));
    }

    #[test]
    fn bridge_is_bound_to_its_session() {
        let conn = Conn::new(1);
        *conn.role.lock().unwrap() = Role::Bridge(SessionId::new("s1"));
        assert!(conn.check_bridge_session(&SessionId::new("s1")).is_ok());
        let e = conn
            .check_bridge_session(&SessionId::new("s2"))
            .unwrap_err();
        assert_eq!(e.code(), Some(ErrorCode::Forbidden));
    }
}
