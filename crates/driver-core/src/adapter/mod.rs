//! Backend adapters: one trait in front of every coding agent.
//!
//! # Design
//!
//! The core talks to a backend through two objects:
//!
//! * [`BackendAdapter`]: a factory, one per installed backend. It reports what the
//!   backend can do ([`BackendInfo`] / capabilities) and starts or resumes a
//!   [`BackendSession`].
//! * [`BackendSession`]: one live process (or connection) for one core session. It
//!   accepts user messages ([`BackendSession::send`]), interrupts the running turn,
//!   answers in-band permission requests, and shuts down. Everything the backend does
//!   comes back as a stream of [`AdapterEvent`]s, ending with [`AdapterEvent::Exited`].
//!
//! The event stream carries backend-neutral [`EventData`] (assistant text, tool calls
//! and results, turn ends with usage, rate limits, subagent tasks). The session manager
//! records them in the event log and derives the session state from them; it never
//! looks at a backend's wire format.
//!
//! ## Compared with ACP and the Codex app-server
//!
//! * **ACP** (Agent Client Protocol, JSON-RPC over stdio): `initialize` →
//!   `session/new` / `session/load` → `session/prompt` (one request per turn; its
//!   response carries the stop reason) with `session/update` notifications for message
//!   chunks, tool calls and plans, `session/cancel` to interrupt, and the agent calling
//!   back `session/request_permission` on the client. This trait maps one to one:
//!   `start`/`resume` ≈ `session/new`/`session/load`, `send` ≈ `session/prompt`,
//!   `interrupt` ≈ `session/cancel`, the event stream ≈ `session/update` plus the prompt
//!   response as [`EventData::TurnEnded`], and `request_permission` becomes
//!   [`AdapterEvent::PermissionAsked`] answered through
//!   [`BackendSession::answer_permission`].
//! * **Codex app-server** (JSON-RPC over stdio, thread/turn model): `thread/start` /
//!   `thread/resume`, `turn/start`, `turn/interrupt`, item notifications
//!   (`item/started`, `item/completed`, agent message deltas) and server-initiated
//!   approval requests for commands and patches. Same mapping: threads are sessions,
//!   turns end with [`EventData::TurnEnded`], approvals are
//!   [`AdapterEvent::PermissionAsked`].
//! * **Claude Code** has no client-side permission callback in its stream-json mode;
//!   it calls an MCP tool named by `--permission-prompt-tool`. The Claude adapter
//!   therefore routes permissions *out of band*: the CLI starts `driver-core mcp-bridge`
//!   as an MCP server, the bridge calls `bridge.permission` on the core's socket, and
//!   the core's permission broker answers. Its `answer_permission` is never called.
//!
//! What the trait deliberately does not model: streaming partial text (the core
//! records whole messages), per-turn model switching, and backend-specific slash
//! commands. Permission rules are passed as a compiled agreement; an adapter turns
//! them into whatever its backend supports (Claude: `--permission-mode`,
//! `--allowedTools`, `--disallowedTools`, `--settings`), and the core still checks
//! every request that reaches it.

pub mod claude;
pub mod fake;

use std::path::PathBuf;

use async_trait::async_trait;
use driver_proto::methods::BridgePermissionResult;
use driver_proto::{BackendId, BackendInfo, CompiledAgreement, EventData, ProjectId, SessionId};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::error::{CoreError, CoreResult};

/// How a backend reaches the core for permission prompts.
#[derive(Clone, Debug)]
pub struct BridgeSpec {
    /// `driver-core` executable (started as `driver-core mcp-bridge`).
    pub exe: PathBuf,
    /// Socket of this core.
    pub socket: String,
    /// Per-session secret the bridge authenticates with (handed over in the
    /// environment of the bridge process, see `crate::auth`).
    pub secret: crate::auth::Secret,
}

/// Everything needed to start (or resume) one backend process.
#[derive(Clone, Debug)]
pub struct SessionSpec {
    pub session_id: SessionId,
    pub project_id: ProjectId,
    /// Directory the backend runs in.
    pub workspace: PathBuf,
    pub model: Option<String>,
    /// Reasoning effort; `None`: the backend's default (no flag).
    pub effort: Option<driver_proto::Effort>,
    /// Model of the advisor tool the agent consults (Claude Code: `--advisor`);
    /// `None`: no advisor.
    pub advisor_model: Option<String>,
    pub compiled: CompiledAgreement,
    /// Extra system-prompt text (workspace and review rules).
    pub append_system_prompt: Option<String>,
    pub bridge: BridgeSpec,
    /// Per-session directory in app data for generated config files.
    pub session_dir: PathBuf,
    /// App-data root (protected paths in the backend's own rules).
    pub app_data: PathBuf,
    /// Backend session id to resume; `None` starts a new conversation.
    pub resume: Option<String>,
    /// With `resume`: continue the conversation from this message (an
    /// [`AdapterEvent::ResumePoint`]) and drop what came after it ("Edit from here").
    pub resume_at: Option<String>,
    /// Also start the MCP servers from the user's own backend configuration
    /// (project setting `inherit_user_mcp`).
    pub inherit_user_mcp: bool,
    /// Let the backend's own classifier decide default asks (`permission_classifier`;
    /// Claude Code: `--permission-mode auto`). Deny and ask rules stay in force.
    pub permission_classifier: bool,
    /// The project's checkout (relative agreement patterns also apply there).
    pub project_root: PathBuf,
}

/// Something a backend did.
#[derive(Clone, Debug)]
pub enum AdapterEvent {
    /// Record in the event log (and derive state from it).
    Record(EventData),
    /// The backend asks for permission in-band (ACP / Codex style). Answer with
    /// [`BackendSession::answer_permission`] and `key`.
    PermissionAsked {
        key: String,
        tool_name: String,
        input: Value,
        tool_use_id: Option<String>,
    },
    /// Usage of the running turn so far (not recorded). The core keeps the latest one
    /// and records it as a partial turn if the turn is cut off before its
    /// [`EventData::TurnEnded`].
    TurnUsage(driver_proto::Usage),
    /// The backend's id of the latest main-conversation message (not recorded): where
    /// the conversation can be resumed later ([`SessionSpec::resume_at`]). The core
    /// keeps it with the turn's checkpoint.
    ResumePoint(String),
    /// Output of a backend command run from a user message (not recorded; the text is
    /// also recorded as assistant text). Claude: local slash commands such as `goal`.
    CommandOutput { command: String, text: String },
    /// An image of a tool result (checked type and size). The core stores it as a blob;
    /// the `ToolResult` record that refers to it follows.
    Image { media_type: String, bytes: Vec<u8> },
    /// A line on the backend's stderr (logged, not recorded).
    Stderr(String),
    /// The process ended. Always the last event.
    Exited {
        code: Option<i32>,
        error: Option<String>,
    },
}

/// A started backend process.
pub struct StartedSession {
    pub handle: Box<dyn BackendSession>,
    pub events: mpsc::UnboundedReceiver<AdapterEvent>,
    pub pid: Option<u32>,
    /// Command line for the `backend_started` event.
    pub args: Vec<String>,
    /// The process runs with the classifier option (the spec asked for it and the
    /// agreement could be expressed for it).
    pub classifier: bool,
    /// Events to record right after `backend_started` (e.g. `classifier_inactive`).
    pub notices: Vec<EventData>,
}

/// One installed backend.
#[async_trait]
pub trait BackendAdapter: Send + Sync {
    fn id(&self) -> BackendId;
    /// Name, availability, version and capabilities.
    fn info(&self) -> BackendInfo;
    /// Look for the executable and its version (called at startup, and again before a
    /// session start while the backend is unavailable).
    async fn probe(&self) {}
    /// What the user should do while [`BackendInfo::available`] is false.
    fn unavailable_reason(&self) -> String {
        format!("{} is not available on this machine", self.info().name)
    }
    /// Whether an installed backend can run a session now (for Claude Code: logged in).
    /// Returns what the user should do when it cannot, `None` when it can or when that
    /// cannot be told. Called before every session start and resume and by
    /// `backend.list`; the answer also lands in [`BackendInfo::problem`].
    async fn check_ready(&self) -> Option<String> {
        None
    }
    /// Start a new conversation.
    async fn start(&self, spec: SessionSpec) -> CoreResult<StartedSession>;
    /// Continue the backend conversation `backend_session_id`.
    async fn resume(
        &self,
        mut spec: SessionSpec,
        backend_session_id: &str,
    ) -> CoreResult<StartedSession> {
        spec.resume = Some(backend_session_id.to_string());
        self.start(spec).await
    }
    /// Whether [`BackendAdapter::side_question`] is implemented.
    fn answers_side_questions(&self) -> bool {
        false
    }
    /// Answer a side question about a conversation (`session.btw`) in a throwaway,
    /// read-only fork of it: the conversation itself is not changed. Backends that
    /// cannot fork a conversation refuse.
    async fn side_question(&self, q: SideQuestion) -> CoreResult<SideAnswer> {
        let _ = q;
        Err(CoreError::backend(format!(
            "{} cannot answer side questions (/btw)",
            self.info().name
        )))
    }
    /// Whether [`BackendAdapter::one_shot`] is implemented.
    fn answers_one_shots(&self) -> bool {
        false
    }
    /// Answer one prompt in a fresh conversation that is not kept, with read-only tools
    /// (reading and searching files in the workspace) and no MCP servers: the review
    /// guide. Returns the final text and the usage.
    async fn one_shot(&self, q: OneShot) -> CoreResult<SideAnswer> {
        let _ = q;
        Err(CoreError::backend(format!(
            "{} cannot answer one-off requests",
            self.info().name
        )))
    }
    /// Whether [`BackendAdapter::plan_limits`] is implemented.
    fn reports_plan_limits(&self) -> bool {
        false
    }
    /// The account's plan limits (`usage.limits`), asked without a model call. Takes a
    /// few seconds; the core caches the answer.
    async fn plan_limits(&self) -> CoreResult<driver_proto::methods::UsageLimits> {
        Err(CoreError::backend(format!(
            "{} does not report plan limits",
            self.info().name
        )))
    }
}

/// A one-off read-only request for [`BackendAdapter::one_shot`], outside any session.
#[derive(Clone, Debug)]
pub struct OneShot {
    /// Where it runs; the backend may read files there.
    pub workspace: PathBuf,
    pub model: Option<String>,
    /// Added to the backend's system prompt.
    pub system_hint: String,
    pub prompt: String,
    /// Wall-clock limit; the process is killed after it.
    pub timeout: std::time::Duration,
}

/// A `/btw` question for [`BackendAdapter::side_question`].
#[derive(Clone, Debug)]
pub struct SideQuestion {
    /// The conversation to fork.
    pub backend_session_id: String,
    /// Where the fork runs (the session's workspace).
    pub workspace: PathBuf,
    pub model: Option<String>,
    pub question: String,
    /// Wall-clock limit; the fork is killed after it.
    pub timeout: std::time::Duration,
}

/// The answer to a [`SideQuestion`].
#[derive(Clone, Debug, Default)]
pub struct SideAnswer {
    pub text: String,
    pub usage: driver_proto::Usage,
}

/// Send `question` to a freshly started side-question process and collect its answer:
/// the turn's final text (else all top-level assistant text), its usage, or the error.
/// The process is killed after `timeout`, and shut down once the turn ended.
pub async fn collect_side_answer(
    started: StartedSession,
    question: &str,
    timeout: std::time::Duration,
) -> CoreResult<SideAnswer> {
    let StartedSession {
        handle, mut events, ..
    } = started;
    handle.send(question, &[]).await?;
    let collect = async {
        let mut said = String::new();
        let mut stderr: Vec<String> = Vec::new();
        while let Some(ev) = events.recv().await {
            match ev {
                AdapterEvent::Record(EventData::AssistantText {
                    text,
                    parent_tool_use_id: None,
                }) => {
                    if !said.is_empty() {
                        said.push_str("

");
                    }
                    said.push_str(text.trim());
                }
                AdapterEvent::Record(EventData::TurnEnded {
                    outcome,
                    result,
                    usage,
                    error,
                    ..
                }) => {
                    if outcome == driver_proto::TurnOutcome::Error {
                        let why = error
                            .or(result)
                            .unwrap_or_else(|| "the side question failed".into());
                        return Err(CoreError::backend(why));
                    }
                    let text = result
                        .filter(|r| !r.trim().is_empty())
                        .unwrap_or(said);
                    return Ok(SideAnswer { text, usage });
                }
                AdapterEvent::Stderr(line) => {
                    stderr.push(line);
                    if stderr.len() > 5 {
                        stderr.remove(0);
                    }
                }
                AdapterEvent::Exited { code, error } => {
                    let why = error.unwrap_or_else(|| {
                        let tail = stderr.join("
");
                        format!(
                            "the backend exited (code {}) before answering{}{}",
                            code.map(|c| c.to_string()).unwrap_or("?".into()),
                            if tail.is_empty() { "" } else { ": " },
                            tail
                        )
                    });
                    return Err(CoreError::backend(why));
                }
                _ => {}
            }
        }
        Err(CoreError::backend("the backend stopped before answering"))
    };
    match tokio::time::timeout(timeout, collect).await {
        Ok(r) => {
            handle.shutdown(std::time::Duration::from_secs(5)).await;
            r
        }
        Err(_) => {
            handle.kill();
            Err(CoreError::backend(format!(
                "no answer within {} s",
                timeout.as_secs()
            )))
        }
    }
}

/// One live backend process.
#[async_trait]
pub trait BackendSession: Send + Sync {
    /// Send a user message, with images (media type and base64) when it has any. While a
    /// turn runs the backend queues it.
    async fn send(&self, text: &str, images: &[crate::blobs::ImageData]) -> CoreResult<()>;
    /// End the running turn. The process stays alive and resumable.
    async fn interrupt(&self) -> CoreResult<()>;
    /// Answer an [`AdapterEvent::PermissionAsked`].
    async fn answer_permission(
        &self,
        key: &str,
        answer: &BridgePermissionResult,
    ) -> CoreResult<()> {
        let _ = (key, answer);
        Err(CoreError::backend(
            "this backend routes permissions through the MCP bridge",
        ))
    }
    /// Close the input and give the process `grace` to exit, then kill its tree.
    async fn shutdown(&self, grace: std::time::Duration);
    /// Kill the process tree now.
    fn kill(&self);
}
