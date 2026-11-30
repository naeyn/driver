//! The gateway: one MCP tool, `driver`, in front of every tool the core offers to an
//! agent (spec "MCP gateway and context budget").
//!
//! A session's context holds only the small `driver` definition. The agent looks tools
//! up with `find` (one line each, with an estimated cost), reads a full schema with
//! `describe`, and runs a tool with `call`. Task context costs nothing while idle: a
//! plugin's twenty tools add nothing to a session that never asks for them.
//!
//! The session's `mcp-bridge` forwards the verbs as `bridge.gateway.*`; the bridge
//! connection may act only for its own session. Every call is checked here, not in the
//! CLI: the tool must exist in the session's [`ToolScope`], be open to its preset
//! ([`Access`]), and pass the working agreement (rules on `driver:<tool>`; a deny
//! refuses, an explicit ask asks the user).
//!
//! # Registry
//!
//! Each open project has a [`ToolRegistry`]. Tools are registered declaratively
//! ([`ToolDef`]): a namespaced name, a description (its first line is what `find`
//! shows), a JSON schema, the source, the scopes and presets that may use it, and an
//! async handler. Builtins are registered when the project opens ([`builtins`]);
//! plugin tools (`plugin.<name>.<tool>`) when a plugin's server is up
//! ([`crate::plugins`]); external MCP servers' tools (`mcp.<server>.<tool>`) from the
//! cached or live tool list ([`crate::connections`]).
//!
//! ```ignore
//! reg.register(
//!     ToolDef::new("log.events", "Read the project's event log.", schema, handler(|cx, args| async move {
//!         Ok(ToolOutput::text("..."))
//!     }))
//!     .scopes(Scopes::Only(vec![ToolScope::Audit, ToolScope::Init]))
//!     .read_only(),
//! )?;
//! ```
//!
//! # Accounting and budget
//!
//! Every definition served and every call is recorded as a `tool_usage` event with
//! byte sizes and estimated tokens ([`est_tokens`], about four characters per token),
//! attributed to its source. A call result over the project's
//! `max_tool_result_tokens` is written to `<appdata>/projects/<id>/spill/<session>/`
//! and replaced by a summary and the path (the session may read its own spill files;
//! they are removed when the session finishes).

pub mod builtins;
pub mod templates;

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use driver_proto::methods::Empty;
use driver_proto::{
    Behavior, EventData, GatewayCallParams, GatewayCallResult, GatewayDescribeParams,
    GatewayFindParams, GatewayFindResult, GatewayServedParams, Preset, RuleAction, SessionState,
    ToolDescription, ToolMatch, ToolOp, ToolScope, DEFAULT_MAX_TOOL_RESULT_TOKENS,
};
use futures::future::BoxFuture;
use serde_json::{json, Value};

use crate::agreement::{self, DecideCtx};
use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::sessions::SessionEntry;
use crate::util;

/// Name of the gateway tool on the bridge (Claude Code: `mcp__driver__driver`).
pub const GATEWAY_TOOL: &str = "driver";
/// Its full name in Claude Code.
pub const GATEWAY_TOOL_CLI: &str = "mcp__driver__driver";
/// Prefix of gateway tools in the working agreement: rules on `driver:<tool>`.
pub const AGREEMENT_PREFIX: &str = "driver:";
/// `find` without a limit.
pub const DEFAULT_FIND_LIMIT: u32 = 8;
pub const MAX_FIND_LIMIT: u32 = 50;
/// `tool` of the standing-cost record for the bridge's server instructions.
pub const SERVER_INSTRUCTIONS: &str = "instructions";

/// Added to the first prompt of a reverse-mode session (`cards: "create"`). Kept tiny:
/// it is the only standing text reverse mode costs; the details come in the result of
/// `board.create`. See [`reverse_mode_instruction`] for the cards it lists.
pub const REVERSE_MODE_INSTRUCTION: &str = "Before you start, record the work as cards: call the `mcp__driver__driver` tool with verb \"call\", tool \"board.create\" and arguments {title, description, acceptance}, once per distinct unit of work. Your first card becomes this session's card; add this_session: true to every further card you will also do in this session, so the board shows it with yours. The board moves your cards itself (review when your turn ends, done when the user merges): never try to set their state. Then work on them.";

/// Most ready cards [`reverse_mode_instruction`] lists.
pub const REVERSE_MODE_MAX_LISTED: usize = 12;

/// [`REVERSE_MODE_INSTRUCTION`] plus the cards waiting in ready (board order, at most
/// [`REVERSE_MODE_MAX_LISTED`]), so a request that is already on the board takes its
/// card instead of creating a duplicate. `ready` holds only unblocked cards; `blocked`
/// counts the ready cards left out because they wait on cards not done yet.
pub fn reverse_mode_instruction(ready: &[driver_proto::board::Card], blocked: usize) -> String {
    let mut s = REVERSE_MODE_INSTRUCTION.to_string();
    if !ready.is_empty() {
        s.push_str("\nThese cards are already waiting in ready. If the request is one of them, call board.focus with its card_id instead of creating a card (board.include for each further one):");
        // Titles may be an agent's: listed as data.
        let mut list = String::new();
        for c in ready.iter().take(REVERSE_MODE_MAX_LISTED) {
            list.push_str(&format!("- {}: {}\n", c.id, c.title));
        }
        s.push('\n');
        s.push_str(&crate::untrusted::frame("the board's card titles", &list));
        if ready.len() > REVERSE_MODE_MAX_LISTED {
            s.push_str(&format!(
                "\n… {} more (board.list state ready)",
                ready.len() - REVERSE_MODE_MAX_LISTED
            ));
        }
    }
    if blocked > 0 {
        s.push_str(&format!(
            "\n{blocked} more ready card(s) wait on cards not done yet (board.list state ready)."
        ));
    }
    s
}

/// Estimated tokens of a text: about four characters per token. An estimate, and
/// labelled as one wherever it is shown.
pub fn est_tokens(s: &str) -> u32 {
    let chars = s.chars().count() as u64;
    chars.div_ceil(4).min(u32::MAX as u64) as u32
}

/// The `driver` tool as the bridge lists it. Deliberately small: this is the standing
/// cost of the whole gateway in every session.
pub fn driver_tool_schema() -> Value {
    json!({
        "name": GATEWAY_TOOL,
        "description": "Agentic Driver tools: board cards, plugins, session info. verb=find {query} lists matching tools with their cost; verb=describe {tool} returns a tool's input schema; verb=call {tool, arguments} runs it.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "verb": {"type": "string", "enum": ["find", "describe", "call"]},
                "query": {"type": "string"},
                "tool": {"type": "string"},
                "arguments": {"type": "object"}
            },
            "required": ["verb"]
        }
    })
}

// ---------------------------------------------------------------------------
// registry types

/// Where a tool comes from.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ToolSource {
    /// Built into the core.
    Builtin,
    /// A project plugin (folder name).
    Plugin(String),
    /// An external MCP server ([`crate::connections`]).
    Mcp(String),
}

impl ToolSource {
    /// `builtin`, `plugin:<name>` or `mcp:<server>`, as in `tool_usage` events.
    pub fn label(&self) -> String {
        match self {
            ToolSource::Builtin => "builtin".into(),
            ToolSource::Plugin(n) => format!("plugin:{n}"),
            ToolSource::Mcp(n) => format!("mcp:{n}"),
        }
    }
}

/// Session kinds a tool exists for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scopes {
    /// Every session.
    All,
    /// Only these scopes; other sessions cannot find it.
    Only(Vec<ToolScope>),
}

impl Scopes {
    pub fn admits(&self, s: ToolScope) -> bool {
        match self {
            Scopes::All => true,
            Scopes::Only(v) => v.contains(&s),
        }
    }
}

/// Presets that may use a tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Access {
    /// Every preset.
    Any,
    /// Presets that edit files: pair and implementer.
    Editing,
    /// Exactly these.
    Presets(Vec<Preset>),
}

impl Access {
    pub fn admits(&self, p: Preset) -> bool {
        match self {
            Access::Any => true,
            Access::Editing => is_editing(p),
            Access::Presets(v) => v.contains(&p),
        }
    }
}

/// Pair and implementer edit files; advisor and reviewer are read-only.
pub fn is_editing(p: Preset) -> bool {
    matches!(p, Preset::Pair | Preset::Implementer)
}

/// What a handler gets.
#[derive(Clone)]
pub struct CallCtx {
    pub app: Arc<App>,
    pub project: Arc<ProjectCtx>,
    pub session: Arc<SessionEntry>,
    /// The tool's registered name.
    pub tool: String,
    pub tool_use_id: Option<String>,
}

/// A tool result in MCP `CallToolResult` shape.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolOutput {
    pub content: Vec<Value>,
    pub is_error: bool,
    pub structured: Option<Value>,
}

impl ToolOutput {
    pub fn text(s: impl Into<String>) -> ToolOutput {
        ToolOutput {
            content: vec![json!({"type": "text", "text": s.into()})],
            ..Default::default()
        }
    }
    /// Compact JSON as one text block.
    pub fn json(v: &Value) -> ToolOutput {
        ToolOutput::text(v.to_string())
    }
    pub fn error(s: impl Into<String>) -> ToolOutput {
        ToolOutput {
            is_error: true,
            ..ToolOutput::text(s)
        }
    }
}

pub type Handler =
    Arc<dyn Fn(CallCtx, Value) -> BoxFuture<'static, CoreResult<ToolOutput>> + Send + Sync>;

/// Wrap an async fn as a [`Handler`].
pub fn handler<F, Fut>(f: F) -> Handler
where
    F: Fn(CallCtx, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = CoreResult<ToolOutput>> + Send + 'static,
{
    Arc::new(move |cx, args| Box::pin(f(cx, args)))
}

/// One tool behind the gateway.
pub struct ToolDef {
    /// Namespaced: `board.create`, `plugin.hello.time`. Letters, digits, `.`, `_`, `-`.
    pub name: String,
    /// First line: what `find` shows. The rest: what `describe` adds.
    pub description: String,
    /// JSON schema of the arguments.
    pub input_schema: Value,
    pub source: ToolSource,
    pub scopes: Scopes,
    pub access: Access,
    /// Changes nothing (MCP `readOnlyHint`).
    pub read_only: bool,
    pub handler: Handler,
}

impl std::fmt::Debug for ToolDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolDef")
            .field("name", &self.name)
            .field("source", &self.source)
            .field("scopes", &self.scopes)
            .field("access", &self.access)
            .field("read_only", &self.read_only)
            .finish()
    }
}

impl ToolDef {
    /// A builtin open to every session and preset.
    pub fn new(name: &str, description: &str, input_schema: Value, handler: Handler) -> ToolDef {
        ToolDef {
            name: name.to_string(),
            description: description.to_string(),
            input_schema,
            source: ToolSource::Builtin,
            scopes: Scopes::All,
            access: Access::Any,
            read_only: false,
            handler,
        }
    }
    pub fn source(mut self, s: ToolSource) -> Self {
        self.source = s;
        self
    }
    pub fn scopes(mut self, s: Scopes) -> Self {
        self.scopes = s;
        self
    }
    pub fn access(mut self, a: Access) -> Self {
        self.access = a;
        self
    }
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }
    /// The description's first line.
    pub fn summary(&self) -> String {
        util::one_line(self.description.lines().next().unwrap_or(""), 160)
    }
    /// The definition `describe` returns, in MCP tool shape.
    pub fn definition(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
        })
    }
    pub fn est_tokens(&self) -> u32 {
        est_tokens(&self.definition().to_string())
    }
}

/// Valid tool name: 1..=128 of `[A-Za-z0-9._-]`, not starting with `.`.
pub fn valid_tool_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 128
        && !n.starts_with('.')
        && n
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The tools of one project.
#[derive(Default)]
pub struct ToolRegistry {
    tools: RwLock<BTreeMap<String, Arc<ToolDef>>>,
}

impl ToolRegistry {
    pub fn new() -> ToolRegistry {
        ToolRegistry::default()
    }

    /// Add a tool. Fails on an invalid or taken name.
    pub fn register(&self, def: ToolDef) -> CoreResult<()> {
        if !valid_tool_name(&def.name) {
            return Err(CoreError::invalid_params(format!(
                "invalid tool name {:?}",
                def.name
            )));
        }
        let mut g = self.tools.write().unwrap();
        if g.contains_key(&def.name) {
            return Err(CoreError::invalid_params(format!(
                "tool {} is already registered",
                def.name
            )));
        }
        g.insert(def.name.clone(), Arc::new(def));
        Ok(())
    }

    /// Replace every tool of `source` with `defs` (a plugin restarted or changed its
    /// tool list). Names taken by another source or invalid are skipped (logged).
    pub fn replace_source(&self, source: &ToolSource, defs: Vec<ToolDef>) {
        let mut g = self.tools.write().unwrap();
        g.retain(|_, d| &d.source != source);
        for d in defs {
            if !valid_tool_name(&d.name) || g.contains_key(&d.name) {
                tracing::warn!("gateway: skipping tool {:?} of {}", d.name, source.label());
                continue;
            }
            g.insert(d.name.clone(), Arc::new(d));
        }
    }

    pub fn unregister_source(&self, source: &ToolSource) {
        self.tools.write().unwrap().retain(|_, d| &d.source != source);
    }

    pub fn get(&self, name: &str) -> Option<Arc<ToolDef>> {
        self.tools.read().unwrap().get(name).cloned()
    }

    pub fn all(&self) -> Vec<Arc<ToolDef>> {
        self.tools.read().unwrap().values().cloned().collect()
    }

    /// Tools a session of this scope and preset can see, by name.
    pub fn visible(&self, scope: ToolScope, preset: Preset) -> Vec<Arc<ToolDef>> {
        self.all()
            .into_iter()
            .filter(|d| d.scopes.admits(scope) && d.access.admits(preset))
            .collect()
    }

    /// Best matches first, and how many matched in all.
    pub fn find(
        &self,
        scope: ToolScope,
        preset: Preset,
        query: &str,
        limit: usize,
    ) -> (Vec<Arc<ToolDef>>, usize) {
        let words = query_words(query);
        let q = query.trim().to_lowercase();
        let mut scored: Vec<(u32, Arc<ToolDef>)> = self
            .visible(scope, preset)
            .into_iter()
            .filter_map(|d| {
                let s = score(&d, &q, &words);
                (s > 0).then_some((s, d))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        let total = scored.len();
        (
            scored.into_iter().take(limit).map(|(_, d)| d).collect(),
            total,
        )
    }
}

fn query_words(q: &str) -> Vec<String> {
    q.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

fn word_hit(word: &str, w: &str) -> bool {
    word == w || (w.len() >= 3 && word.len() >= 3 && (word.starts_with(w) || w.starts_with(word)))
}

/// Ranking: the exact name first, then name-word hits, then description hits; a tool
/// matching every query word gets a bonus. 0 = no match. An empty query matches all.
fn score(d: &ToolDef, q: &str, words: &[String]) -> u32 {
    if words.is_empty() {
        return 1;
    }
    let name = d.name.to_lowercase();
    if name == q {
        return 10_000;
    }
    let name_words = query_words(&name);
    let desc = d.description.to_lowercase();
    let desc_words = query_words(&desc);
    let mut total = 0;
    let mut all = true;
    for w in words {
        let hit = if name_words.iter().any(|n| n == w) {
            30
        } else if name_words.iter().any(|n| word_hit(n, w)) {
            20
        } else if desc_words.iter().any(|n| n == w) {
            10
        } else if desc_words.iter().any(|n| word_hit(n, w)) {
            5
        } else {
            0
        };
        if hit == 0 {
            all = false;
        }
        total += hit;
    }
    if total > 0 && all && words.len() > 1 {
        total += 50;
    }
    total
}

// ---------------------------------------------------------------------------
// rendering (shared by the bridge and the accounting)

/// What the agent sees for a `find`.
pub fn render_find(query: &str, r: &GatewayFindResult) -> String {
    if r.tools.is_empty() {
        return if query.trim().is_empty() {
            "No tools are available to this session.".to_string()
        } else {
            format!("No tools match {:?}. Try other words, or an empty query to list all.", query.trim())
        };
    }
    let mut s = String::new();
    for t in &r.tools {
        s.push_str(&format!("{} - {} (~{} tok)\n", t.name, t.description, t.est_tokens));
    }
    if (r.total as usize) > r.tools.len() {
        s.push_str(&format!(
            "{} more; narrow the query or raise limit.\n",
            r.total as usize - r.tools.len()
        ));
    }
    s.push_str("describe {tool} for its schema, then call {tool, arguments}.");
    s
}

/// What the agent sees for a `describe`.
pub fn render_describe(d: &ToolDescription) -> String {
    json!({
        "name": d.name,
        "description": d.description,
        "inputSchema": d.input_schema,
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// bridge methods

fn session_problem(s: &SessionEntry) -> Option<String> {
    let rec = s.snapshot();
    if rec.state.is_final() || rec.state == SessionState::TakenOver {
        Some(format!("The session is {}.", rec.state.as_str()))
    } else {
        None
    }
}

/// The tool, if this session may use it.
fn resolve(s: &SessionEntry, name: &str) -> Result<Arc<ToolDef>, String> {
    let rec = s.snapshot();
    let name = name.trim();
    let Some(def) = s
        .project
        .tools
        .get(name)
        .filter(|d| d.scopes.admits(rec.tool_scope))
    else {
        return Err(format!(
            "There is no tool {name:?}. Use verb \"find\" to list the tools."
        ));
    };
    if !def.access.admits(rec.preset) {
        return Err(format!(
            "{name} is not available in {} sessions.",
            rec.preset.as_str()
        ));
    }
    Ok(def)
}

#[allow(clippy::too_many_arguments)]
fn record_usage(
    app: &App,
    p: &ProjectCtx,
    s: &SessionEntry,
    op: ToolOp,
    tool: &str,
    source: &str,
    input: &str,
    output: &str,
    extra: UsageExtra,
) {
    app.record(
        p,
        Some(&s.id),
        EventData::ToolUsage {
            op,
            tool: tool.to_string(),
            source: source.to_string(),
            input_bytes: input.len() as u64,
            est_input_tokens: est_tokens(input),
            output_bytes: output.len() as u64,
            est_output_tokens: est_tokens(output),
            is_error: extra.is_error,
            duration_ms: extra.duration_ms,
            spilled: extra.spilled,
            full_bytes: extra.full_bytes,
        },
    );
}

#[derive(Default)]
struct UsageExtra {
    is_error: bool,
    duration_ms: Option<u64>,
    spilled: Option<String>,
    full_bytes: Option<u64>,
}

/// `bridge.gateway.find`.
pub async fn find(app: &Arc<App>, p: GatewayFindParams) -> CoreResult<GatewayFindResult> {
    let s = app.session(&p.session_id)?;
    let rec = s.snapshot();
    let limit = p
        .limit
        .unwrap_or(DEFAULT_FIND_LIMIT)
        .clamp(1, MAX_FIND_LIMIT) as usize;
    let (tools, total) = s
        .project
        .tools
        .find(rec.tool_scope, rec.preset, &p.query, limit);
    let r = GatewayFindResult {
        tools: tools
            .iter()
            .map(|d| ToolMatch {
                name: d.name.clone(),
                description: d.summary(),
                est_tokens: d.est_tokens(),
                source: d.source.label(),
            })
            .collect(),
        total: total as u32,
    };
    record_usage(
        app,
        &s.project,
        &s,
        ToolOp::Find,
        &p.query,
        "gateway",
        &p.query,
        &render_find(&p.query, &r),
        UsageExtra::default(),
    );
    Ok(r)
}

/// `bridge.gateway.describe`.
pub async fn describe(app: &Arc<App>, p: GatewayDescribeParams) -> CoreResult<ToolDescription> {
    let s = app.session(&p.session_id)?;
    let def = resolve(&s, &p.tool).map_err(CoreError::not_found_msg)?;
    let d = ToolDescription {
        name: def.name.clone(),
        description: def.description.clone(),
        input_schema: def.input_schema.clone(),
        source: def.source.label(),
        est_tokens: def.est_tokens(),
    };
    record_usage(
        app,
        &s.project,
        &s,
        ToolOp::Describe,
        &def.name,
        &def.source.label(),
        "",
        &render_describe(&d),
        UsageExtra::default(),
    );
    Ok(d)
}

/// Working-agreement check of a gateway call: rules on `driver:<tool>`. A deny
/// refuses; an explicit ask (a rule naming the tool) asks the user; anything else,
/// including the default action, allows (the registry already limited the tool to the
/// session's scope and preset).
async fn permit(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    def: &ToolDef,
    args: &Value,
    tool_use_id: Option<String>,
) -> Result<(), String> {
    let p = &s.project;
    app.check_agreement(p);
    let rec = s.snapshot();
    let tool = format!("{AGREEMENT_PREFIX}{}", def.name);
    let workspace = PathBuf::from(&rec.workspace.path);
    let verdict = agreement::decide(
        &s.compiled(),
        &s.session_rules(),
        &DecideCtx {
            workspace: &workspace,
            project_root: &p.root,
            appdata: &app.paths.root,
        },
        &tool,
        args,
    );
    match verdict.action {
        RuleAction::Deny => Err(format!(
            "Denied by the project's working agreement: {}",
            verdict.reason
        )),
        RuleAction::Ask if verdict.rule.as_ref().is_some_and(|r| r.tool != "*") => {
            let d = crate::permissions::request(app, s, &tool, args.clone(), tool_use_id).await;
            if d.behavior == Behavior::Allow {
                Ok(())
            } else {
                Err(d
                    .message
                    .unwrap_or_else(|| "The user denied this tool call.".into()))
            }
        }
        _ => Ok(()),
    }
}

/// `bridge.gateway.call`.
pub async fn call(app: &Arc<App>, p: GatewayCallParams) -> CoreResult<GatewayCallResult> {
    let s = app.session(&p.session_id)?;
    let proj = s.project.clone();
    let started = Instant::now();
    let args = if p.arguments.is_null() {
        json!({})
    } else {
        p.arguments
    };
    let tool = p.tool.trim().to_string();
    let (source, out) = match session_problem(&s).map_or_else(|| resolve(&s, &tool), Err) {
        Err(msg) => ("gateway".to_string(), ToolOutput::error(msg)),
        Ok(def) => {
            let out = match permit(app, &s, &def, &args, p.tool_use_id.clone()).await {
                Err(msg) => ToolOutput::error(msg),
                Ok(()) => {
                    let cx = CallCtx {
                        app: app.clone(),
                        project: proj.clone(),
                        session: s.clone(),
                        tool: def.name.clone(),
                        tool_use_id: p.tool_use_id.clone(),
                    };
                    match (def.handler)(cx, args.clone()).await {
                        Ok(o) => o,
                        Err(e) => ToolOutput::error(e.to_rpc().message),
                    }
                }
            };
            (def.source.label(), out)
        }
    };
    let (result, full_bytes) = budget(app, &proj, &s, &tool, out);
    let shown = serde_json::to_string(&result.content).unwrap_or_default();
    record_usage(
        app,
        &proj,
        &s,
        ToolOp::Call,
        &tool,
        &source,
        &args.to_string(),
        &shown,
        UsageExtra {
            is_error: result.is_error,
            duration_ms: Some(started.elapsed().as_millis() as u64),
            spilled: result.spilled.clone(),
            full_bytes,
        },
    );
    Ok(result)
}

/// `bridge.gateway.served`: the standing cost of what the bridge listed.
pub fn served(app: &Arc<App>, p: GatewayServedParams) -> CoreResult<Empty> {
    let s = app.session(&p.session_id)?;
    let mut names = p.tools.clone();
    names.push(SERVER_INSTRUCTIONS.to_string());
    for name in &names {
        let def = match name.as_str() {
            GATEWAY_TOOL => driver_tool_schema(),
            crate::bridge::TOOL_NAME => crate::bridge::tool_schema(),
            SERVER_INSTRUCTIONS => json!(crate::bridge::INSTRUCTIONS),
            _ => continue,
        };
        record_usage(
            app,
            &s.project,
            &s,
            ToolOp::Standing,
            name,
            "gateway",
            "",
            &def.to_string(),
            UsageExtra::default(),
        );
    }
    Ok(Empty {})
}

/// Text of a result for a spill file: text blocks as they are, anything else as JSON.
fn plain_text(out: &ToolOutput) -> String {
    let mut parts = Vec::new();
    for c in &out.content {
        match (c.get("type").and_then(Value::as_str), c.get("text").and_then(Value::as_str)) {
            (Some("text"), Some(t)) => parts.push(t.to_string()),
            _ => parts.push(serde_json::to_string_pretty(c).unwrap_or_default()),
        }
    }
    if parts.is_empty() {
        if let Some(v) = &out.structured {
            parts.push(serde_json::to_string_pretty(v).unwrap_or_default());
        }
    }
    parts.join("\n")
}

fn safe_file_part(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .take(40)
        .collect();
    if t.is_empty() {
        "result".into()
    } else {
        t
    }
}

/// The result's limit for this project (0 = never spill).
pub fn result_limit(p: &ProjectCtx) -> u32 {
    p.settings()
        .max_tool_result_tokens
        .unwrap_or(DEFAULT_MAX_TOOL_RESULT_TOKENS)
}

/// Apply the result budget: a result over the project's limit goes to a spill file and
/// is replaced by a summary with the path. Returns the result and, when spilled, the
/// full size.
fn budget(
    app: &App,
    p: &ProjectCtx,
    s: &SessionEntry,
    tool: &str,
    out: ToolOutput,
) -> (GatewayCallResult, Option<u64>) {
    apply_budget(
        out,
        tool,
        result_limit(p),
        &app.paths.spill_dir(&p.id, s.id.as_str()),
    )
}

/// [`budget`] with the limit and the spill directory given.
fn apply_budget(
    mut out: ToolOutput,
    tool: &str,
    limit: u32,
    dir: &std::path::Path,
) -> (GatewayCallResult, Option<u64>) {
    // Structured content alone is shown as text (the agent sees `content` only).
    if out.content.is_empty() {
        if let Some(v) = &out.structured {
            out.content.push(json!({"type": "text", "text": v.to_string()}));
        }
    }
    let body = plain_text(&out);
    let est = est_tokens(&body);
    if limit == 0 || est <= limit {
        return (
            GatewayCallResult {
                content: out.content,
                is_error: out.is_error,
                structured_content: out.structured,
                spilled: None,
            },
            None,
        );
    }
    let file = dir.join(format!(
        "{}-{}.txt",
        util::short_id("r"),
        safe_file_part(tool)
    ));
    let written = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&file, &body));
    let path = util::slash(&file);
    // The preview takes at most half the limit (and 1200 characters), so the summary
    // stays well below the full result even with a small limit.
    let preview_chars = (limit as usize * 2).min(1200);
    let preview: String = body.lines().take(20).collect::<Vec<_>>().join("\n");
    let preview = util::truncate(&preview, preview_chars);
    let text = match &written {
        Ok(()) => format!(
            "The result of {tool} is too large for the context (about {est} tokens, estimated; this project's limit is {limit}). The full result is in {path} ({} bytes): read or grep that file for what you need.\nBeginning:\n{preview}",
            body.len()
        ),
        Err(e) => {
            tracing::warn!("gateway: cannot spill to {path}: {e}");
            format!(
                "The result of {tool} is too large for the context (about {est} tokens, estimated; limit {limit}) and could not be saved ({e}). Beginning:\n{preview}"
            )
        }
    };
    let spilled = written.is_ok().then_some(path);
    (
        GatewayCallResult {
            content: vec![json!({"type": "text", "text": text})],
            is_error: out.is_error,
            structured_content: None,
            spilled,
        },
        Some(body.len() as u64),
    )
}

/// Remove a session's spill files.
pub fn remove_spill(app: &App, p: &ProjectCtx, session: &str) {
    let dir = app.paths.spill_dir(&p.id, session);
    if dir.exists() {
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            tracing::warn!("cannot remove {}: {e}", dir.display());
        }
    }
}

/// Remove spill directories of sessions that are finished or unknown (retention).
pub fn prune_spill(app: &App, p: &ProjectCtx) {
    let root = app.paths.spill_root(&p.id);
    let Ok(rd) = std::fs::read_dir(&root) else {
        return;
    };
    let live: Vec<String> = app
        .sessions_of(Some(&p.id))
        .iter()
        .map(|s| s.snapshot())
        .filter(|r| !r.state.is_final())
        .map(|r| crate::paths::short_session_dir(r.id.as_str()))
        .collect();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !live.contains(&name) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Whether `path` is inside this session's spill directory.
pub fn is_spill_file(app: &App, p: &ProjectCtx, session: &str, path: &std::path::Path) -> bool {
    let dir = app.paths.spill_dir(&p.id, session);
    let norm = agreement::normalize(path);
    util::relative_to(&norm.to_string_lossy(), &dir.to_string_lossy())
        .is_some_and(|r| !r.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(name: &str, desc: &str) -> ToolDef {
        ToolDef::new(
            name,
            desc,
            json!({"type": "object"}),
            handler(|_, _| async { Ok(ToolOutput::text("ok")) }),
        )
    }

    #[test]
    fn token_estimate() {
        assert_eq!(est_tokens(""), 0);
        assert_eq!(est_tokens("abc"), 1);
        assert_eq!(est_tokens("abcd"), 1);
        assert_eq!(est_tokens("abcde"), 2);
        assert_eq!(est_tokens(&"x".repeat(4000)), 1000);
        // Characters, not bytes.
        assert_eq!(est_tokens("äöüß"), 1);
        let standing = est_tokens(&driver_tool_schema().to_string());
        assert!(standing < 200, "the driver tool costs {standing} tokens");
    }

    #[test]
    fn find_ranking_and_scopes() {
        let reg = ToolRegistry::new();
        reg.register(def("board.create", "Create a card on the board.")).unwrap();
        reg.register(def("board.list", "List the board's cards.")).unwrap();
        reg.register(def("board.move", "Move a card to another column.")).unwrap();
        reg.register(def("session.info", "This session: preset, workspace, card.")).unwrap();
        reg.register(
            def("log.events", "Read the project's event log.")
                .scopes(Scopes::Only(vec![ToolScope::Audit])),
        )
        .unwrap();
        reg.register(def("plugin.scaffold", "Create a plugin folder.").access(Access::Editing))
            .unwrap();
        assert!(reg.register(def("board.list", "dup")).is_err());
        assert!(reg.register(def("bad name", "x")).is_err());

        let names = |v: Vec<Arc<ToolDef>>| v.iter().map(|d| d.name.clone()).collect::<Vec<_>>();
        // Exact name first.
        let (r, _) = reg.find(ToolScope::Work, Preset::Implementer, "board.create", 8);
        assert_eq!(names(r)[0], "board.create");
        // Description words count; name words beat them; all words get a bonus.
        let (_, total) = reg.find(ToolScope::Work, Preset::Implementer, "card", 8);
        assert_eq!(total, 4);
        let (r, _) = reg.find(ToolScope::Work, Preset::Implementer, "move card", 8);
        assert_eq!(names(r)[0], "board.move");
        let (r, _) = reg.find(ToolScope::Work, Preset::Implementer, "create card", 8);
        assert_eq!(names(r)[0], "board.create");
        let (r, _) = reg.find(ToolScope::Work, Preset::Implementer, "board", 8);
        assert_eq!(names(r), ["board.create", "board.list", "board.move"]);
        // Prefix stemming: "cards" finds "card" (and the exact word ranks higher).
        let (r, total) = reg.find(ToolScope::Work, Preset::Implementer, "cards", 8);
        assert_eq!(total, 4);
        assert_eq!(names(r)[0], "board.list");
        // Limit and total.
        let (r, total) = reg.find(ToolScope::Work, Preset::Implementer, "", 2);
        assert_eq!((r.len(), total), (2, 5));
        // Scope: the log tool exists only for audit sessions.
        let (_, total) = reg.find(ToolScope::Work, Preset::Implementer, "log events", 8);
        assert_eq!(total, 0);
        let (r, _) = reg.find(ToolScope::Audit, Preset::Advisor, "log events", 8);
        assert_eq!(names(r)[0], "log.events");
        // Access: scaffold only for editing presets.
        let (r, _) = reg.find(ToolScope::Work, Preset::Advisor, "plugin", 8);
        assert!(r.is_empty());
        let (r, _) = reg.find(ToolScope::Work, Preset::Pair, "plugin", 8);
        assert_eq!(names(r), ["plugin.scaffold"]);
        assert_eq!(reg.visible(ToolScope::Work, Preset::Advisor).len(), 4);

        // Sources are replaced as a whole.
        let src = ToolSource::Plugin("hello".into());
        reg.replace_source(
            &src,
            vec![
                def("plugin.hello.time", "Current time.").source(src.clone()),
                def("board.list", "collides").source(src.clone()),
            ],
        );
        assert!(reg.get("plugin.hello.time").is_some());
        assert_eq!(reg.get("board.list").unwrap().source, ToolSource::Builtin);
        reg.unregister_source(&src);
        assert!(reg.get("plugin.hello.time").is_none());
        assert_eq!(src.label(), "plugin:hello");
    }

    #[test]
    fn spill_over_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("spill").join("s1");
        // Under the limit: unchanged, nothing written.
        let (r, full) = apply_budget(ToolOutput::text("small"), "board.list", 10, &dir);
        assert_eq!((r.spilled, full), (None, None));
        assert_eq!(r.content[0]["text"], "small");
        assert!(!dir.exists());
        // Limit 0 never spills.
        let big = "line of text\n".repeat(400);
        let (r, _) = apply_budget(ToolOutput::text(big.clone()), "x", 0, &dir);
        assert!(r.spilled.is_none());
        // Over the limit: a file with the full text, a summary with its path.
        let (r, full) = apply_budget(ToolOutput::text(big.clone()), "plugin.a.dump/x", 100, &dir);
        let path = r.spilled.clone().expect("spilled");
        assert_eq!(full, Some(big.len() as u64));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), big);
        assert!(path.ends_with("-plugin_a_dump_x.txt"), "{path}");
        let text = r.content[0]["text"].as_str().unwrap();
        assert!(text.contains(&path) && text.contains("estimated"), "{text}");
        assert!(est_tokens(text) < 200, "the summary is small: {text}");
        // A small limit keeps the preview small too.
        let (r, _) = apply_budget(ToolOutput::text(big.clone()), "x", 20, &dir);
        let text = r.content[0]["text"].as_str().unwrap();
        assert!(text.len() < 400, "{text}");
        assert!(r.structured_content.is_none());
        // Structured content alone counts too, and errors stay errors.
        let o = ToolOutput {
            content: vec![],
            is_error: true,
            structured: Some(json!({"rows": vec!["x".repeat(50); 40]})),
        };
        let (r, _) = apply_budget(o, "t", 100, &dir);
        assert!(r.spilled.is_some() && r.is_error);
    }

    #[test]
    fn find_rendering() {
        let r = GatewayFindResult {
            tools: vec![ToolMatch {
                name: "board.create".into(),
                description: "Create a card.".into(),
                est_tokens: 120,
                source: "builtin".into(),
            }],
            total: 3,
        };
        let t = render_find("card", &r);
        assert!(t.starts_with("board.create - Create a card. (~120 tok)\n2 more"));
        assert!(render_find("zzz", &GatewayFindResult::default()).contains("No tools match"));
    }
}
