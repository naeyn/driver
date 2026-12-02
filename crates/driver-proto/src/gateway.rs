//! Gateway, plugins and web panels (spec "MCP gateway and context budget", "Plugin
//! system").
//!
//! * The **gateway** is the one extra tool every session sees, `driver`, with the verbs
//!   `find`, `describe` and `call`. The session's `mcp-bridge` forwards them to the core
//!   as `bridge.gateway.*`; the core's tool registry answers. Which tools a session can
//!   find depends on its [`ToolScope`].
//! * **Plugins** are folders `.driver/plugins/<name>/` with a `plugin.toml`
//!   ([`PluginManifest`]) and an MCP server over stdio. The core runs active plugins and
//!   puts their tools behind the gateway as `plugin.<name>.<tool>`.
//! * **Panels** are `ui://` HTML resources of a plugin's server (MCP Apps). The shell
//!   renders them; `panel.*` methods proxy their calls to that plugin only.
//!
//! Token numbers here are estimates (about four characters per token); show them as
//! such.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::{ProjectId, SessionId};
use crate::Timestamp;

// ---------------------------------------------------------------------------
// sessions: tool scope, reverse mode

/// Which tools a session can find behind the gateway. A tool registered for other
/// scopes does not exist for the session: `find` never lists it and `describe`/`call`
/// fail with `NotFound`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolScope {
    /// Every task session (default).
    #[default]
    Work,
    /// Audit sessions: the work tools plus event-log and history reads.
    Audit,
    /// Init-mode sessions (project setup): the work tools plus setup tools.
    Init,
    /// Quick chats (`quick.*`): a light conversation in the user's checkout. The work
    /// tools minus the board tools that create, change or focus cards.
    Quick,
    /// Orchestrators: an advisor session on a card with a plan, which starts, watches,
    /// messages and stops sessions on the plan's steps (`plan.*`). The work tools minus
    /// `board.focus` and `board.include` (it never takes a step on itself).
    Plan,
    /// The project manager (`manager.start`): one advisor session per project, without a
    /// card, that starts sessions on the board's ready cards, watches them, reports to
    /// the user and proposes changes to the project's instructions (`manage.*`, history
    /// reads, `instructions.propose`, and the board tools that write cards).
    Manage,
}

impl ToolScope {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolScope::Work => "work",
            ToolScope::Audit => "audit",
            ToolScope::Init => "init",
            ToolScope::Quick => "quick",
            ToolScope::Plan => "plan",
            ToolScope::Manage => "manage",
        }
    }
    pub fn is_plan(&self) -> bool {
        *self == ToolScope::Plan
    }
    pub fn is_manage(&self) -> bool {
        *self == ToolScope::Manage
    }
    /// Orchestrators and the project manager: they start sessions of their own and hear
    /// what happens to them in core messages.
    pub fn runs_sessions(&self) -> bool {
        matches!(self, ToolScope::Plan | ToolScope::Manage)
    }
    pub fn is_work(&self) -> bool {
        *self == ToolScope::Work
    }
    /// Audit and init sessions: read-only, token-gated, not mined for audit signals.
    pub fn is_audit_like(&self) -> bool {
        matches!(self, ToolScope::Audit | ToolScope::Init)
    }
    pub fn is_quick(&self) -> bool {
        *self == ToolScope::Quick
    }
}

/// How a session gets its card.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardsMode {
    /// Reverse mode: a session started from a prompt alone creates its own card(s)
    /// through the gateway's board tools. The first card it creates becomes the
    /// session's card. Without one by the end of the first turn, the core creates it
    /// from the prompt.
    Create,
}

/// Optional extra fields of the `session.start` params object, next to the fields of
/// [`crate::methods::SessionStartParams`] (kept out of that struct so existing struct
/// literals stay valid; the same pattern as [`crate::methods::InitializeAuth`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStartExtra {
    /// `create`: reverse mode. Only without `card_id`; any preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cards: Option<CardsMode>,
    /// Default `work`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_scope: Option<ToolScope>,
    /// Overrides the project's `permission_classifier` for this session. Only Pair and
    /// Implementer work sessions use it; other sessions ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_classifier: Option<bool>,
}

// ---------------------------------------------------------------------------
// gateway (bridge-only methods)

/// What a [`crate::event::EventData::ToolUsage`] event measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOp {
    /// The `driver` tool definition itself was served to the backend (standing cost).
    Standing,
    /// `driver find`: the one-line descriptions it returned.
    Find,
    /// `driver describe`: the full definition it returned.
    Describe,
    /// `driver call`: arguments and result.
    Call,
    /// A panel called a tool of its plugin (`panel.call_tool`). Not in any agent's
    /// context; recorded for attribution.
    PanelCall,
    /// A panel read a resource of its plugin (`panel.fetch`, `panel.read_resource`).
    PanelRead,
}

/// `bridge.gateway.find` params.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayFindParams {
    pub session_id: SessionId,
    /// Words to look for in tool names and descriptions. Empty lists every tool.
    #[serde(default)]
    pub query: String,
    /// Default 8, max 50.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// One tool in a `find` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolMatch {
    /// Namespaced id, e.g. `board.create`, `plugin.hello.time`.
    pub name: String,
    /// First line of the description.
    pub description: String,
    /// Estimated tokens the full definition costs (what `describe` would add).
    pub est_tokens: u32,
    /// `builtin`, `plugin:<name>` or `mcp:<server>`.
    pub source: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GatewayFindResult {
    /// Best match first.
    pub tools: Vec<ToolMatch>,
    /// Matches before `limit` was applied.
    pub total: u32,
}

/// `bridge.gateway.describe` params.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayDescribeParams {
    pub session_id: SessionId,
    pub tool: String,
}

/// Full definition of one tool.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDescription {
    pub name: String,
    pub description: String,
    /// JSON schema of `arguments`.
    pub input_schema: Value,
    pub source: String,
    /// Estimated tokens of this definition.
    pub est_tokens: u32,
}

/// `bridge.gateway.call` params.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayCallParams {
    pub session_id: SessionId,
    pub tool: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default)]
    pub tool_use_id: Option<String>,
}

/// Result of a gateway call, in MCP `CallToolResult` shape.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GatewayCallResult {
    /// MCP content blocks, e.g. `{"type":"text","text":"..."}`.
    pub content: Vec<Value>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    /// The result was larger than the project's `max_tool_result_tokens`: it was
    /// written to this file and `content` holds a summary and the path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spilled: Option<String>,
}

/// `bridge.gateway.served` params: the bridge served its tool list to the backend.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayServedParams {
    pub session_id: SessionId,
    /// Names of the tools in the list, e.g. `["permission_prompt", "driver"]`.
    #[serde(default)]
    pub tools: Vec<String>,
}

// ---------------------------------------------------------------------------
// plugins

/// `.driver/plugins/<name>/plugin.toml`.
///
/// ```toml
/// name = "hello"
/// description = "Says hello and tells the time"
///
/// [server]
/// command = "node"
/// args = ["server/index.mjs"]
///
/// [[panels]]
/// id = "main"
/// title = "Hello"
/// uri = "ui://hello/main.html"
///
/// [capabilities]
/// network = []   # domains panels may connect to, e.g. "api.example.com"
/// paths = []     # paths outside the project the server uses
/// env = []       # environment variables passed to the server
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    /// Must equal the folder name: lowercase letters, digits, `-` and `_`.
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub server: PluginServer,
    #[serde(default)]
    pub panels: Vec<PanelDecl>,
    #[serde(default)]
    pub capabilities: PluginCapabilities,
}

/// How the core starts the plugin's MCP server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginServer {
    /// Program, found on `PATH` (e.g. `node`, `python`) or relative to the plugin
    /// folder (e.g. `server/run.cmd`).
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Working directory relative to the plugin folder; default the plugin folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// A panel the plugin offers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelDecl {
    pub id: String,
    pub title: String,
    /// `ui://...` resource of the plugin's server.
    pub uri: String,
}

/// What a plugin asks for beyond the project folder.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCapabilities {
    /// Domains its panels may connect to (CSP `connect-src`, `img-src`, ...). Empty:
    /// panels have no network.
    #[serde(default)]
    pub network: Vec<String>,
    /// Paths outside the project the server says it uses (shown for approval; the
    /// server process is not sandboxed).
    #[serde(default)]
    pub paths: Vec<String>,
    /// Environment variables passed to the server, on top of a minimal base (PATH,
    /// SystemRoot, TEMP, ...). Every other variable of the core is withheld.
    #[serde(default)]
    pub env: Vec<String>,
}

/// Lifecycle state of a plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginState {
    /// Detected, waiting for the user (`plugin.activate`). An inbox item of kind
    /// `plugin_activation` carries the request. Also after a change of the server
    /// command or capabilities (`changes` says what).
    Pending,
    /// The server is starting (or restarting after an edit or a crash).
    Starting,
    /// Running; its tools are behind the gateway.
    Active,
    /// The server crashed or failed to start; `error` and `stderr_tail` say why. The
    /// core retries with backoff (`restarts` counts).
    Failed,
    /// Turned off by the user. Nothing runs.
    Disabled,
    /// `plugin.toml` is missing or invalid; `error` says why. Nothing runs.
    Invalid,
}

impl PluginState {
    pub fn as_str(self) -> &'static str {
        match self {
            PluginState::Pending => "pending",
            PluginState::Starting => "starting",
            PluginState::Active => "active",
            PluginState::Failed => "failed",
            PluginState::Disabled => "disabled",
            PluginState::Invalid => "invalid",
        }
    }
}

/// One file of a plugin folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginFile {
    /// Relative to the plugin folder, `/` separators.
    pub path: String,
    /// FNV-1a 64 of the content, 16 hex digits (change detection, not security).
    pub hash: String,
    pub size: u64,
}

/// A tool the plugin's server lists.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginTool {
    /// The server's own name, e.g. `time`. Behind the gateway: `plugin.<plugin>.<name>`.
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub est_tokens: u32,
    /// MCP Apps `_meta.ui.visibility` contains `model` (default): behind the gateway.
    pub model_visible: bool,
    /// Contains `app` (default): panels may call it.
    pub app_visible: bool,
    /// `_meta.ui.resourceUri`: the panel that shows this tool's results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_uri: Option<String>,
}

/// How a project plugin relates to the personal library.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryLink {
    /// The library has a plugin of this name.
    pub in_library: bool,
    /// The library copy differs from the project copy and was saved later:
    /// `plugin.library.update` would bring it in.
    pub newer: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_updated: Option<Timestamp>,
}

/// A plugin of an open project.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginInfo {
    pub project_id: ProjectId,
    /// Folder name.
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub state: PluginState,
    /// `None` when `plugin.toml` is invalid.
    #[serde(default)]
    pub manifest: Option<PluginManifest>,
    /// Absolute path of the plugin folder.
    pub dir: String,
    /// The user approved this server command and these capabilities.
    #[serde(default)]
    pub approved: bool,
    /// Pending after an approval: what changed against it, one line each.
    #[serde(default)]
    pub changes: Vec<String>,
    /// Tools the running server lists (empty unless it ran at least once).
    #[serde(default)]
    pub tools: Vec<PluginTool>,
    /// Failed / invalid: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Last lines the server wrote to stderr.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_tail: Option<String>,
    /// Absolute path of the server's stderr log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    /// Restarts after crashes since the last start by the user or an edit.
    #[serde(default)]
    pub restarts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Hash over every file of the folder; changes with any edit.
    pub fingerprint: String,
    #[serde(default)]
    pub files: Vec<PluginFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<LibraryLink>,
    pub updated: Timestamp,
}

/// Payload of a `plugin_activation` inbox item: everything the user approves.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginRequest {
    pub name: String,
    /// Absolute path of the plugin folder (the code is there).
    pub dir: String,
    pub manifest: PluginManifest,
    pub files: Vec<PluginFile>,
    /// Pass to `plugin.activate`: it fails with `PluginChanged` if the folder changed
    /// since this request.
    pub fingerprint: String,
    /// Re-approval: what changed against the last approval, one line each. Empty for a
    /// new plugin.
    #[serde(default)]
    pub changes: Vec<String>,
}

/// A plugin in the personal library (`<appdata>/library/plugins/<name>`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LibraryPlugin {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub dir: String,
    #[serde(default)]
    pub manifest: Option<PluginManifest>,
    pub fingerprint: String,
    #[serde(default)]
    pub files: Vec<PluginFile>,
    /// When it was promoted or last updated.
    pub updated: Timestamp,
    /// With `project_id`: the project has a plugin of this name.
    #[serde(default)]
    pub in_project: bool,
    /// With `project_id`: this library copy is newer than the project's.
    #[serde(default)]
    pub newer: bool,
}

// ---------------------------------------------------------------------------
// panels

/// A panel of an active plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelInfo {
    pub project_id: ProjectId,
    pub plugin: String,
    pub id: String,
    pub title: String,
    pub uri: String,
    /// The plugin is active (its server can serve the panel).
    pub available: bool,
}

/// Content-security domains of a panel (MCP Apps `_meta.ui.csp`), already limited to
/// the plugin's approved `capabilities.network`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelCsp {
    #[serde(default)]
    pub connect_domains: Vec<String>,
    #[serde(default)]
    pub resource_domains: Vec<String>,
    #[serde(default)]
    pub frame_domains: Vec<String>,
    #[serde(default)]
    pub base_uri_domains: Vec<String>,
}

/// A panel's HTML, ready to render.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PanelContent {
    pub project_id: ProjectId,
    pub plugin: String,
    pub uri: String,
    /// `text/html;profile=mcp-app` for MCP Apps views.
    pub mime_type: String,
    pub html: String,
    /// The CSP to enforce, after limiting to approved domains.
    pub csp: PanelCsp,
    /// `csp` rendered as a `Content-Security-Policy` header value.
    pub csp_header: String,
    /// `_meta.ui.permissions` as the server sent it (camera, microphone, ...).
    #[serde(default)]
    pub permissions: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefers_border: Option<bool>,
    /// The resource's whole `_meta` as the server sent it.
    #[serde(default)]
    pub meta: Value,
}
