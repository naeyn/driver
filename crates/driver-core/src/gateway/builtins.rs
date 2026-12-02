//! Builtin gateway tools, registered when a project opens.
//!
//! | tool | presets | scopes | changes |
//! |---|---|---|---|
//! | `board.list`, `board.get`, `board.plan` | all | all | nothing |
//! | `board.create` | all | work, quick, plan | adds an agent-authored card (never `done`), maybe as a step of any card (`parent`; an orchestrator's default: its card); a quick chat's or orchestrator's card waits for a session |
//! | `board.update`, `board.move` | all | work, quick, plan | only agent-authored cards; never to/from `done` |
//! | `board.focus` | advisor, pair, implementer | work | the session's current card |
//! | `board.include` | advisor, pair, implementer | work | adds a card to the session's work; it moves with the current card |
//! | `plan.start` | advisor | plan | starts a session on a direct step of the orchestrator's card, as Start would |
//! | `plan.status` | advisor | plan | nothing |
//! | `plan.send` | advisor | plan | sends a message to a step's idle session |
//! | `plan.stop` | advisor | plan | stops a step's session (its work goes to review) |
//! | `session.info` | all | all | nothing |
//! | `plugin.list`, `plugin.status` | all | all | nothing |
//! | `plugin.scaffold` | pair, implementer | work | writes `.driver/plugins/<name>/` in the workspace |
//! | `mcp.list` | all | all | nothing |
//! | `mcp.add` | pair, implementer | work, quick | adds a *pending* project MCP server; the user approves it |
//! | `mcp.remove` | pair, implementer | work, quick | removes a project MCP server (not a global one) |
//! | `mcp.enable`, `mcp.disable` | pair, implementer | work, quick | switches a server on or off in this project (never approves one) |
//! | `instructions.propose` | all | work | stores a *pending* proposal (skill, guideline, check, manual guide, agreement); never applies it |
//! | `log.events`, `log.sessions` | all | audit, init | nothing |
//! | `audit.excerpt` | all | audit, init | nothing (reads the event log) |
//! | `audit.propose` | all | audit | stores a *pending* proposal; never applies it |
//! | `audit.reference_page` | all | audit | nothing (reads a reference repository) |
//! | `init.history_page` | all | init | nothing (reads the CLI history) |
//! | `init.submit` | all | init | stores the init outcome for the user to apply |
//!
//! The `audit.*`, `init.*` and `instructions.propose` tools live in [`crate::audit`]
//! ([`crate::audit::tools`]), the `plan.*` tools in [`crate::plan`]. Orchestrators
//! (scope `plan`) have no `board.focus` or `board.include`: they never take a step on
//! themselves. Audit and init sessions
//! change nothing on the board: what they find goes through proposals and the init
//! outcome, which only the user applies.
//!
//! Agents name secrets of MCP servers (`${secret:NAME}`) but never see or set values.
//!
//! Nothing here activates, approves, disables or removes a plugin, sets a card `done`,
//! or writes user-only state (skills, guidelines, checks, the manual guide, the
//! working agreement): those stay user RPCs (spec "Trust boundary").
//!
//! Reverse mode (`session.start { cards: "create" }`): the first card a cardless
//! reverse-mode session creates becomes its card (`in_progress`, linked); later ones
//! land in `ready` or `backlog`. Without a card by the end of the first turn,
//! [`ensure_card`] creates one from the prompt (`author: user`).
//!
//! A session can work on more than one card: `board.include` (or `board.create {
//! this_session: true }`) adds cards to `Session::also_card_ids`, which move with the
//! session's card ([`crate::sessions::move_work_cards`]): in progress, review with the
//! changeset, done when it merges, ready when the session stops without work.

use std::collections::BTreeMap;
use std::sync::Mutex;

use driver_proto::methods::{double_option, SessionListParams};
use driver_proto::{
    Author, Card, CardId, CardState, CardsMode, Effort, EventData, PluginState, Preset,
    SessionId, ToolScope, WorkspaceKind,
};
use driver_proto::{McpScope, McpSetEnabledParams, McpTransport};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use super::templates::{self, Scaffold, Template};
use super::{handler, Access, CallCtx, Scopes, ToolDef, ToolOutput, ToolRegistry};
use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::sessions::{other_session_on, SessionEntry};
use crate::util;

/// Serializes "has this session a card yet?" checks with setting one (`board.create`
/// and `board.focus` against [`ensure_card`]).
static ADOPT: Mutex<()> = Mutex::new(());

/// Default and maximum events per `log.events` call.
const LOG_DEFAULT: u32 = 100;
const LOG_MAX: u32 = 1000;

fn kv_reverse(sid: &SessionId) -> String {
    format!("reverse:{sid}")
}

/// Remember a reverse-mode session's prompt for the fallback card ([`ensure_card`]).
pub fn remember_reverse_prompt(p: &ProjectCtx, sid: &SessionId, prompt: &str) {
    if let Err(e) = p.store.kv_set(&kv_reverse(sid), prompt) {
        tracing::warn!("session {sid}: cannot remember the reverse-mode prompt: {e}");
    }
}

pub fn forget_reverse_prompt(p: &ProjectCtx, sid: &SessionId) {
    let _ = p.store.kv_delete(&kv_reverse(sid));
}

fn parse<T: DeserializeOwned>(args: Value) -> CoreResult<T> {
    serde_json::from_value(args)
        .map_err(|e| CoreError::invalid_params(format!("invalid arguments: {e}")))
}

fn schema(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required})
}

fn author_str(a: Author) -> &'static str {
    match a {
        Author::User => "user",
        Author::Agent => "agent",
    }
}

/// `cards`: the whole board, for the relations (shown only when there are some).
fn card_json(c: &Card, cards: &[Card]) -> Value {
    let mut v = json!({
        "id": c.id,
        "title": c.title,
        "state": c.state.as_str(),
        "author": author_str(c.author),
        "description": c.description,
        "acceptance": c.acceptance,
        "sessions": c.sessions,
        "file": c.file,
        "follows": c.follows,
    });
    let deps: Vec<String> = c
        .depends_on
        .iter()
        .map(|d| match cards.iter().find(|x| &x.id == d) {
            Some(x) => card_line(x),
            None => format!("{d} · (deleted)"),
        })
        .collect();
    if !deps.is_empty() {
        v["depends_on"] = json!(deps);
    }
    let blocks: Vec<String> = crate::board::blocks(cards, &c.id)
        .into_iter()
        .map(card_line)
        .collect();
    if !blocks.is_empty() {
        v["blocks"] = json!(blocks);
    }
    if let Some(parent) = &c.parent {
        v["parent"] = json!(match cards.iter().find(|x| &x.id == parent) {
            Some(x) => card_line(x),
            None => format!("{parent} · (deleted)"),
        });
    }
    if let Some(pr) = plan_progress(cards, &c.id) {
        v["plan"] = json!(pr);
    }
    if let Some(m) = &c.model {
        v["model"] = json!(m);
    }
    if let Some(e) = c.effort {
        v["effort"] = json!(e.as_str());
    }
    v
}

/// `id · title · state`: one related card in a tool result.
fn card_line(c: &Card) -> String {
    format!("{} · {} · {}", c.id, c.title, c.state.as_str())
}

/// " Warning: blocked by …" when card `id` waits on cards not done yet; empty
/// otherwise. Starting a blocked card is allowed; the agent is told.
fn blocked_warning(p: &ProjectCtx, id: &CardId) -> String {
    let cards = p.board.list().unwrap_or_default();
    let Some(card) = cards.iter().find(|c| &c.id == id) else {
        return String::new();
    };
    let open: Vec<String> = crate::board::blocked_by(&cards, card)
        .into_iter()
        .map(card_line)
        .collect();
    if open.is_empty() {
        return String::new();
    }
    format!(" Warning: blocked by {} (not done yet).", open.join("; "))
}

/// Register every builtin. Called once per opened project.
pub fn register(reg: &ToolRegistry) {
    for def in defs() {
        if let Err(e) = reg.register(def) {
            tracing::error!("gateway: builtin not registered: {e}");
        }
    }
    crate::audit::register_tools(reg);
    crate::plan::register_tools(reg);
    crate::manage::register_tools(reg);
}

fn defs() -> Vec<ToolDef> {
    let state_any = json!({"type": "string", "enum": ["backlog", "ready", "in_progress", "review", "done"]});
    let state_agent = json!({"type": "string", "enum": ["ready", "backlog"]});
    let card_id = json!({"type": "string"});
    let card_ids = json!({"type": "array", "items": {"type": "string"}});
    let effort = json!({"type": "string", "enum": ["low", "medium", "high", "xhigh", "max"]});
    let no_focus = Access::Presets(vec![Preset::Advisor, Preset::Pair, Preset::Implementer]);
    // The log: audit and init sessions, and the project manager, which reads what the
    // sessions it started did.
    let history = Scopes::Only(vec![ToolScope::Audit, ToolScope::Init, ToolScope::Manage]);
    // Board tools that take cards on (focus, include): task sessions only. A quick chat
    // may write cards for ideas that come up, but never works on them.
    let work = Scopes::Only(vec![ToolScope::Work]);
    let work_or_quick = Scopes::Only(vec![ToolScope::Work, ToolScope::Quick]);
    // Writing cards: also orchestrators, which shape their plan's steps, and the project
    // manager, which writes down missing work.
    let card_writers = Scopes::Only(vec![
        ToolScope::Work,
        ToolScope::Quick,
        ToolScope::Plan,
        ToolScope::Manage,
    ]);
    vec![
        ToolDef::new(
            "board.list",
            "List the board's cards: id, state, title, open dependencies.\nOptional: state (one column), query (words that must appear in the title or description), actionable (only ready cards whose dependencies are done).",
            schema(
                json!({"state": state_any, "query": {"type": "string"}, "actionable": {"type": "boolean"}}),
                &[],
            ),
            handler(|cx, a| async move { board_list(&cx, parse(a)?) }),
        )
        .read_only(),
        ToolDef::new(
            "board.get",
            "Read one card: title, state, author, description, acceptance notes, sessions, dependencies.",
            schema(json!({"card_id": card_id}), &["card_id"]),
            handler(|cx, a| async move { board_get(&cx, parse(a)?) }),
        )
        .read_only(),
        ToolDef::new(
            "board.plan",
            "Read a card's plan: the cards whose parent it is, in dependency order, with state, open dependencies, model, effort and their latest session's state.\ncard_id: default this session's card.",
            schema(json!({"card_id": card_id}), &[]),
            handler(|cx, a| async move { board_plan(&cx, parse(a)?) }),
        )
        .read_only(),
        ToolDef::new(
            "board.create",
            "Create a card (one per distinct unit of work).\nThe card is marked as written by an agent. In a reverse-mode session the first card you create becomes this session's card. Set this_session: true for every further card you will also work on in this session: it then moves with this session's card on the board (in progress, review, done). Other cards go to state ready (default) or backlog for later sessions. Cards are never created done.\nWhen the card follows up an earlier card (a fix for it, or the rest of its work), set follows to that card's id. depends_on: ids of cards that must be done first.\nTo split a card into steps, create one card per step with parent set to that card's id; the steps are its plan (board.plan). model and effort: what sessions on this card run with unless started with their own.",
            schema(
                json!({
                    "title": {"type": "string"},
                    "description": {"type": "string"},
                    "acceptance": {"type": "string", "description": "Acceptance notes: how to tell the work is done."},
                    "state": state_agent,
                    "this_session": {"type": "boolean", "description": "You will work on this card in this session too (default false)."},
                    "follows": {"type": "string", "description": "Id of the earlier card this one follows up."},
                    "depends_on": card_ids.clone(),
                    "parent": {"type": "string", "description": "Id of the card this one is a step of."},
                    "model": {"type": "string"},
                    "effort": effort.clone()
                }),
                &["title"],
            ),
            handler(|cx, a| async move { board_create(&cx, parse(a)?) }),
        )
        .scopes(card_writers.clone()),
        ToolDef::new(
            "board.update",
            "Edit the title, description, acceptance notes, dependencies, parent, model or effort of a card an agent created.\ndepends_on replaces the dependencies; add_depends_on and remove_depends_on change them. parent, model and effort: null clears them. Cards the user wrote and done cards cannot be edited.",
            schema(
                json!({
                    "card_id": card_id,
                    "title": {"type": "string"},
                    "description": {"type": "string"},
                    "acceptance": {"type": "string"},
                    "depends_on": card_ids.clone(),
                    "add_depends_on": card_ids.clone(),
                    "remove_depends_on": card_ids,
                    "parent": {"type": ["string", "null"]},
                    "model": {"type": ["string", "null"]},
                    "effort": {"type": ["string", "null"], "enum": [null, "low", "medium", "high", "xhigh", "max"]}
                }),
                &["card_id"],
            ),
            handler(|cx, a| async move { board_update(&cx, parse(a)?) }),
        )
        .scopes(card_writers.clone()),
        ToolDef::new(
            "board.move",
            "Move a card an agent created to ready or backlog (index: position in the column, 0 = top).\nOnly the core moves cards to in_progress or review, and only a merge or the user sets done. To work on a card, use board.focus or board.include. Moving a card this session included takes it out of this session's work.",
            schema(
                json!({"card_id": card_id, "state": state_agent, "index": {"type": "integer", "minimum": 0}}),
                &["card_id", "state"],
            ),
            handler(|cx, a| async move { board_move(&cx, parse(a)?) }),
        )
        .scopes(card_writers),
        ToolDef::new(
            "board.focus",
            "Make a card this session's current card (it goes to in_progress; the previous one back to ready).\nAn implementer session makes one changeset: switching is refused once its changes are queued for review.",
            schema(json!({"card_id": card_id}), &["card_id"]),
            handler(|cx, a| async move { board_focus(&cx, parse(a)?) }),
        )
        .scopes(work.clone())
        .access(no_focus.clone()),
        ToolDef::new(
            "board.include",
            "Add a card to this session's work besides its current card, when you work on both here (for example a card you created earlier in this session).\nThe card then moves with this session's card on the board: in progress now, review with this session's changeset, done when it merges. Without a current card, the card becomes this session's card.",
            schema(json!({"card_id": card_id}), &["card_id"]),
            handler(|cx, a| async move { board_include(&cx, parse(a)?) }),
        )
        .scopes(work.clone())
        .access(no_focus),
        ToolDef::new(
            "session.info",
            "This session: preset, workspace, current card, changeset, tool scope, result budget.",
            schema(json!({}), &[]),
            handler(|cx, _| async move { session_info(&cx) }),
        )
        .read_only(),
        ToolDef::new(
            "plugin.list",
            "List the project's plugins (.driver/plugins/<name>/) with their state.",
            schema(json!({}), &[]),
            handler(|cx, _| async move { plugin_list(&cx) }),
        )
        .read_only(),
        ToolDef::new(
            "plugin.status",
            "One plugin's state, tools, pending changes, last error and server log path.\nOnly the user can activate, disable or remove a plugin.",
            schema(json!({"name": {"type": "string"}}), &["name"]),
            handler(|cx, a| async move { plugin_status(&cx, parse(a)?) }),
        )
        .read_only(),
        ToolDef::new(
            "plugin.scaffold",
            "Create a plugin: .driver/plugins/<name>/ with plugin.toml, a stdio MCP server (node or python, no dependencies) and an optional ui/ panel.\nThe user must activate it before its tools appear (as plugin.<name>.<tool>). Afterwards, edits to the code restart the server; a change of [server] or [capabilities] in plugin.toml needs the user's approval again.",
            schema(
                json!({
                    "name": {"type": "string", "description": "Folder name: lowercase letters, digits, - and _."},
                    "template": {"type": "string", "enum": ["node", "python"]},
                    "description": {"type": "string"},
                    "panel": {"type": "boolean", "description": "Add a ui:// panel (default true)."}
                }),
                &["name"],
            ),
            handler(|cx, a| async move { plugin_scaffold(&cx, parse(a)?).await }),
        )
        .scopes(work_or_quick)
        .access(Access::Editing),
        ToolDef::new(
            "mcp.list",
            "List the external MCP servers this project sees: state, tools, estimated context cost, calls, missing secrets.\nTheir tools are behind this gateway as mcp.<server>.<tool> (find them with the server name).",
            schema(json!({}), &[]),
            handler(|cx, _| async move { mcp_list(&cx) }),
        )
        .read_only(),
        ToolDef::new(
            "mcp.add",
            "Ask to connect an external MCP server for this project. It stays pending until the user approves it in Agentic Driver; then its tools appear as mcp.<name>.<tool>.\nGive either command (+ args, env, cwd) for a local stdio server or url (+ headers) for a streamable HTTP server. Secrets: write ${secret:NAME} in env or header values and list the names in secrets; the user sets the values. Never put a secret value in the definition.",
            schema(
                json!({
                    "name": {"type": "string", "description": "Lowercase letters, digits, - and _."},
                    "description": {"type": "string"},
                    "command": {"type": "string", "description": "stdio: the program, e.g. npx."},
                    "args": {"type": "array", "items": {"type": "string"}},
                    "env": {"type": "object", "additionalProperties": {"type": "string"}},
                    "cwd": {"type": "string", "description": "Relative to the project root (default)."},
                    "url": {"type": "string", "description": "HTTP: the MCP endpoint."},
                    "headers": {"type": "object", "additionalProperties": {"type": "string"}},
                    "secrets": {"type": "array", "items": {"type": "string"}, "description": "Names of the secrets the definition uses."}
                }),
                &["name"],
            ),
            handler(|cx, a| async move { mcp_add(&cx, parse(a)?) }),
        )
        .scopes(Scopes::Only(vec![ToolScope::Work, ToolScope::Quick]))
        .access(Access::Editing),
        ToolDef::new(
            "mcp.remove",
            "Remove one of this project's external MCP servers (also a pending request). Global servers can only be switched off here (mcp.disable).",
            schema(json!({"name": {"type": "string"}}), &["name"]),
            handler(|cx, a| async move { mcp_remove(&cx, parse(a)?) }),
        )
        .scopes(Scopes::Only(vec![ToolScope::Work, ToolScope::Quick]))
        .access(Access::Editing),
        ToolDef::new(
            "mcp.enable",
            "Switch an external MCP server on in this project. A pending server still needs the user's approval.",
            schema(json!({"name": {"type": "string"}}), &["name"]),
            handler(|cx, a| async move { mcp_set_enabled(&cx, parse(a)?, true) }),
        )
        .scopes(Scopes::Only(vec![ToolScope::Work, ToolScope::Quick]))
        .access(Access::Editing),
        ToolDef::new(
            "mcp.disable",
            "Switch an external MCP server off in this project: it stops and its tools disappear.",
            schema(json!({"name": {"type": "string"}}), &["name"]),
            handler(|cx, a| async move { mcp_set_enabled(&cx, parse(a)?, false) }),
        )
        .scopes(Scopes::Only(vec![ToolScope::Work, ToolScope::Quick]))
        .access(Access::Editing),
        ToolDef::new(
            "log.events",
            "Read the project's event log, oldest first.\nOptional: session_id, after_seq (continue from a seq), limit (default 100, max 1000), kinds (event kinds such as session_started, tool_call, card_moved).",
            schema(
                json!({
                    "session_id": {"type": "string"},
                    "after_seq": {"type": "integer"},
                    "limit": {"type": "integer", "minimum": 1},
                    "kinds": {"type": "array", "items": {"type": "string"}}
                }),
                &[],
            ),
            handler(|cx, a| async move { log_events(&cx, parse(a)?) }),
        )
        .scopes(history.clone())
        .read_only(),
        ToolDef::new(
            "log.sessions",
            "List the project's sessions (including finished ones): preset, state, card, usage.",
            schema(json!({"include_final": {"type": "boolean"}}), &[]),
            handler(|cx, a| async move { log_sessions(&cx, parse(a)?) }),
        )
        .scopes(history)
        .read_only(),
    ]
}

// ---------------------------------------------------------------------------
// board

#[derive(Deserialize)]
struct ListArgs {
    #[serde(default)]
    state: Option<CardState>,
    #[serde(default)]
    query: Option<String>,
    /// Only ready cards whose dependencies are done.
    #[serde(default)]
    actionable: bool,
}

fn board_list(cx: &CallCtx, a: ListArgs) -> CoreResult<ToolOutput> {
    let p = &cx.project;
    let rec = cx.session.snapshot();
    let (current, also) = (rec.card_id, rec.also_card_ids);
    let words: Vec<String> = a
        .query
        .as_deref()
        .unwrap_or("")
        .to_lowercase()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let all = p.board.list()?;
    // Ready cards the actionable filter left out because they are blocked.
    let mut blocked_ready = 0;
    let mut cards: Vec<&Card> = all
        .iter()
        .filter(|c| a.state.is_none_or(|s| c.state == s))
        .filter(|c| {
            let hay = format!("{} {}", c.title, c.description).to_lowercase();
            words.iter().all(|w| hay.contains(w.as_str()))
        })
        .filter(|c| {
            if !a.actionable {
                return true;
            }
            if c.state != CardState::Ready {
                return false;
            }
            let blocked = !crate::board::blocked_by(&all, c).is_empty();
            if blocked {
                blocked_ready += 1;
            }
            !blocked
        })
        .collect();
    let col = |s: CardState| CardState::ALL.iter().position(|x| *x == s).unwrap_or(0);
    cards.sort_by(|x, y| {
        col(x.state)
            .cmp(&col(y.state))
            .then_with(|| crate::board::board_order(x, y))
    });
    let blocked_note = match blocked_ready {
        0 => String::new(),
        1 => "1 more ready card is blocked.".to_string(),
        n => format!("{n} more ready cards are blocked."),
    };
    if cards.is_empty() {
        return Ok(ToolOutput::text(
            format!("No cards match. {blocked_note}")
                .trim_end()
                .to_string(),
        ));
    }
    let mut s = String::new();
    for c in &cards {
        s.push_str(&format!("{} [{}] {}", c.id, c.state.as_str(), c.title));
        if c.author == Author::Agent {
            s.push_str(" (agent)");
        }
        if current.as_ref() == Some(&c.id) {
            s.push_str(" <- this session");
        } else if also.contains(&c.id) {
            s.push_str(" <- this session (included)");
        }
        if let Some(parent) = &c.parent {
            s.push_str(&format!(" step of {parent}"));
        }
        if let Some(pr) = plan_progress(&all, &c.id) {
            s.push_str(&format!(" plan: {pr}"));
        }
        let open: Vec<&str> = crate::board::blocked_by(&all, c)
            .into_iter()
            .map(|b| b.id.as_str())
            .collect();
        if !open.is_empty() && c.state != CardState::Done {
            s.push_str(&format!(" blocked_by: {}", open.join(",")));
        }
        s.push('\n');
    }
    s.push_str(&blocked_note);
    Ok(ToolOutput::text(s.trim_end().to_string()))
}

#[derive(Deserialize)]
struct CardArg {
    #[serde(alias = "id", alias = "card")]
    card_id: CardId,
}

fn board_get(cx: &CallCtx, a: CardArg) -> CoreResult<ToolOutput> {
    let c = cx.project.board.get(&a.card_id)?;
    let cards = cx.project.board.list().unwrap_or_default();
    Ok(ToolOutput::json(&card_json(&c, &cards)))
}

#[derive(Deserialize)]
struct PlanArgs {
    #[serde(default, alias = "id", alias = "card")]
    card_id: Option<CardId>,
}

/// `done/total` of the children of `id`, when it has any.
fn plan_progress(cards: &[Card], id: &CardId) -> Option<String> {
    let kids = crate::board::children(cards, id);
    if kids.is_empty() {
        return None;
    }
    let done = kids.iter().filter(|c| c.state == CardState::Done).count();
    Some(format!("{done}/{} done", kids.len()))
}

fn board_plan(cx: &CallCtx, a: PlanArgs) -> CoreResult<ToolOutput> {
    let p = &cx.project;
    let id = a.card_id.or_else(|| cx.session.snapshot().card_id).ok_or_else(|| {
        CoreError::invalid_params("card_id: this session has no card; name the card whose plan to read")
    })?;
    let cards = p.board.list()?;
    let parent = cards
        .iter()
        .find(|c| c.id == id)
        .ok_or_else(|| CoreError::not_found(format!("card {id}")))?;
    let kids = crate::board::children(&cards, &id);
    if kids.is_empty() {
        return Ok(ToolOutput::text(format!(
            "Card {id} \"{}\" has no plan: no card has it as parent.",
            parent.title
        )));
    }
    let sessions = cx.app.sessions_of(Some(&p.id));
    let mut s = format!(
        "Plan of {id} \"{}\" [{}]: {}.\n",
        parent.title,
        parent.state.as_str(),
        plan_progress(&cards, &id).unwrap_or_default()
    );
    for c in crate::board::plan_order(&kids) {
        s.push_str(&format!("{} [{}] {}", c.id, c.state.as_str(), c.title));
        if c.author == Author::Agent {
            s.push_str(" (agent)");
        }
        let open: Vec<&str> = crate::board::blocked_by(&cards, c)
            .into_iter()
            .map(|b| b.id.as_str())
            .collect();
        if !open.is_empty() && c.state != CardState::Done {
            s.push_str(&format!(" blocked_by: {}", open.join(",")));
        }
        if let Some(m) = &c.model {
            s.push_str(&format!(" model: {m}"));
        }
        if let Some(e) = c.effort {
            s.push_str(&format!(" effort: {}", e.as_str()));
        }
        if let Some(sid) = c.sessions.last() {
            match sessions.iter().find(|x| &x.id == sid) {
                Some(x) => s.push_str(&format!(" session: {sid} ({})", x.snapshot().state.as_str())),
                None => s.push_str(&format!(" session: {sid}")),
            }
        }
        if let Some(pr) = plan_progress(&cards, &c.id) {
            s.push_str(&format!(" plan: {pr}"));
        }
        s.push('\n');
    }
    Ok(ToolOutput::text(s.trim_end().to_string()))
}
#[derive(Deserialize)]
struct CreateArgs {
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    acceptance: String,
    #[serde(default)]
    state: Option<CardState>,
    /// The session works on this card too ([`take`]).
    #[serde(default)]
    this_session: bool,
    /// The earlier card this one follows up.
    #[serde(default)]
    follows: Option<CardId>,
    /// Cards that must be done first.
    #[serde(default)]
    depends_on: Vec<CardId>,
    /// The card this one is a step of.
    #[serde(default)]
    parent: Option<CardId>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<Effort>,
}

/// Target column of an agent move or extra card: ready or backlog only.
fn agent_column(s: Option<CardState>) -> CoreResult<CardState> {
    match s {
        None => Ok(CardState::Ready),
        Some(s @ (CardState::Ready | CardState::Backlog)) => Ok(s),
        Some(s) => Err(CoreError::forbidden(format!(
            "agents put cards in ready or backlog, not {}: the core moves cards to in_progress and review, and only a merge or the user sets done",
            s.as_str()
        ))),
    }
}

fn is_implementer(s: &driver_proto::Session) -> bool {
    s.preset == Preset::Implementer && s.workspace.kind == WorkspaceKind::Worktree
}

fn reviewer_takes_no_cards(rec: &driver_proto::Session) -> CoreResult<()> {
    if rec.preset == Preset::Reviewer {
        return Err(CoreError::forbidden(
            "a reviewer session does not take cards; leave this one for a later session",
        ));
    }
    Ok(())
}

/// An agent's `parent`: the core's checks, and the parent is not done (a finished card gets no
/// new steps from an agent; you may still add them).
fn agent_parent(p: &ProjectCtx, id: Option<&CardId>, parent: &CardId) -> CoreResult<()> {
    p.board.check_parent(id, parent)?;
    if p.board.get(parent).is_ok_and(|c| c.state == CardState::Done) {
        return Err(CoreError::invalid_params(format!(
            "parent: {parent} is done; an agent cannot add steps to a finished card"
        )));
    }
    Ok(())
}

fn board_create(cx: &CallCtx, a: CreateArgs) -> CoreResult<ToolOutput> {
    if a.title.trim().is_empty() {
        return Err(CoreError::invalid_params("title is empty"));
    }
    let mut extra_state = agent_column(a.state)?;
    let (app, p, s) = (&cx.app, &cx.project, &cx.session);
    // The project manager's cards go where its settings say; with `new_cards: backlog`
    // the user moves them to ready.
    let manager = s.scope.is_manage();
    let to_backlog = manager
        && p.settings().manager.new_cards == driver_proto::ManagerNewCards::Backlog
        && extra_state == CardState::Ready;
    if to_backlog {
        extra_state = CardState::Backlog;
    }
    if let Some(f) = &a.follows {
        // Refused before the card exists, so a refusal leaves nothing behind.
        p.board
            .get(f)
            .map_err(|_| CoreError::invalid_params(format!("follows: there is no card {f}")))?;
    }
    let deps = p.board.check_depends_on(None, &a.depends_on)?;
    // An orchestrator adds steps to its own card's plan unless it names another parent.
    let orchestrator = s.snapshot().tool_scope.is_plan();
    let parent = match (&a.parent, orchestrator) {
        (Some(x), _) => Some(x.clone()),
        (None, true) => s.snapshot().card_id,
        (None, false) => None,
    };
    if let Some(parent) = &parent {
        agent_parent(p, None, parent)?;
    }
    let model = a.model.as_deref().map(str::trim).filter(|m| !m.is_empty()).map(String::from);
    let _g = ADOPT.lock().unwrap();
    let rec = s.snapshot();
    // A quick chat writes cards down for task sessions; it never works on them. Nor
    // does an orchestrator: sessions it starts with plan.start do.
    let quick = rec.tool_scope.is_quick();
    if quick && a.this_session {
        return Err(CoreError::invalid_params(
            "a quick chat does not work on cards: create the card without this_session; a task session picks it up",
        ));
    }
    if manager && a.this_session {
        return Err(CoreError::invalid_params(
            "the project manager does not work on cards itself: create the card without this_session and start it with manage.start",
        ));
    }
    if orchestrator && a.this_session {
        return Err(CoreError::invalid_params(
            "an orchestrator does not work on cards itself: create the step without this_session and start it with plan.start",
        ));
    }
    let adopt = rec.cards == Some(CardsMode::Create)
        && rec.card_id.is_none()
        && rec.changeset_id.is_none();
    let include = a.this_session && !adopt;
    if include {
        // Refused before the card exists, so a refusal leaves nothing behind.
        reviewer_takes_no_cards(&rec)?;
    }
    let state = match (adopt, rec.preset) {
        (true, Preset::Reviewer) => CardState::Ready,
        (true, _) => CardState::InProgress,
        (false, _) => extra_state,
    };
    let card = {
        let _b = p.board_lock.lock().unwrap();
        let c = p.board.create(
            &a.title,
            &a.description,
            &a.acceptance,
            Some(state),
            Author::Agent,
        )?;
        // Linked to the session that created it (not a quick chat, an orchestrator or
        // the project manager: they never work on the card) and to the card it follows up.
        let id = c.id.clone();
        p.board
            .update(&id, |c| {
                if !quick && !orchestrator && !manager && !c.sessions.contains(&s.id) {
                    c.sessions.push(s.id.clone());
                }
                c.follows = a.follows.clone();
                c.depends_on = deps;
                c.parent = parent.clone();
                c.model = model;
                c.effort = a.effort;
            })
            .unwrap_or(c)
    };
    app.record(
        p,
        Some(&s.id),
        EventData::CardCreated {
            card_id: card.id.clone(),
            title: card.title.clone(),
        },
    );
    app.publish_card(p, &card);
    if !manager && !adopt && !include {
        crate::manage::card_created(app, p, &card);
    }
    let mut msg = format!(
        "Created card {} \"{}\" ({}).",
        card.id,
        card.title,
        card.state.as_str()
    );
    if let Some(f) = &card.follows {
        msg.push_str(&format!(" It follows up {f}."));
    }
    if let Some(parent) = &card.parent {
        msg.push_str(&format!(" It is a step of {parent}."));
    }
    if !card.depends_on.is_empty() {
        let deps: Vec<&str> = card.depends_on.iter().map(|d| d.as_str()).collect();
        msg.push_str(&format!(" It depends on {}.", deps.join(", ")));
    }
    if adopt {
        let (id, title) = (card.id.clone(), card.title.clone());
        s.update(app, |r| {
            r.card_id = Some(id);
            r.title = title;
        });
        forget_reverse_prompt(p, &s.id);
        msg.push_str(" It is this session's card now: work on it.");
        msg.push_str(&blocked_warning(p, &card.id));
        if is_implementer(&rec) {
            msg.push_str(" Your changes go to review as this card's changeset when your turn ends.");
        }
        return Ok(ToolOutput::text(msg));
    }
    if include {
        msg.push(' ');
        msg.push_str(&take(app, p, s, &card.id)?);
        return Ok(ToolOutput::text(msg));
    }
    if quick {
        msg.push_str(" It waits on the board for a task session; do not start its work in this chat.");
        return Ok(ToolOutput::text(msg));
    }
    if manager {
        if to_backlog {
            msg.push_str(" The manager settings put your cards in the backlog; the user moves them to ready.");
        } else if card.state == CardState::Ready {
            msg.push_str(" Start it with manage.start when it can start.");
        }
        return Ok(ToolOutput::text(msg));
    }
    if orchestrator {
        if card.parent == rec.card_id {
            msg.push_str(" Start its session with plan.start when it can start.");
        }
        return Ok(ToolOutput::text(msg));
    }
    match &rec.card_id {
        Some(cur) => {
            let with = if is_implementer(&rec) {
                "goes to review with this session's changeset".to_string()
            } else {
                format!("moves with {cur} on the board")
            };
            msg.push_str(&format!(
                " This session's card is still {cur}. If you work on {} in this session too, call board.include with its id now so it {with}; otherwise it stays {} for a later session.",
                card.id,
                card.state.as_str()
            ));
        }
        None if rec.preset != Preset::Reviewer => msg.push_str(
            " This session has no card; board.focus makes one its card (board.include too).",
        ),
        None => {}
    }
    Ok(ToolOutput::text(msg))
}

/// The card, if an agent may change it.
fn agent_card(p: &ProjectCtx, id: &CardId) -> CoreResult<Card> {
    let c = p.board.get(id)?;
    if c.author != Author::Agent {
        return Err(CoreError::forbidden(format!(
            "card {id} was written by the user; agents may change only cards an agent created"
        )));
    }
    if c.state == CardState::Done {
        return Err(CoreError::forbidden(format!("card {id} is done")));
    }
    Ok(c)
}


#[derive(Deserialize)]
struct UpdateArgs {
    #[serde(alias = "id", alias = "card")]
    card_id: CardId,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    acceptance: Option<String>,
    /// Replaces the dependencies.
    #[serde(default)]
    depends_on: Option<Vec<CardId>>,
    #[serde(default)]
    add_depends_on: Vec<CardId>,
    #[serde(default)]
    remove_depends_on: Vec<CardId>,
    /// Absent: unchanged; `null`: cleared.
    #[serde(default, deserialize_with = "double_option::deserialize")]
    parent: Option<Option<CardId>>,
    #[serde(default, deserialize_with = "double_option::deserialize")]
    model: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option::deserialize")]
    effort: Option<Option<Effort>>,
}

fn board_update(cx: &CallCtx, a: UpdateArgs) -> CoreResult<ToolOutput> {
    let (app, p, s) = (&cx.app, &cx.project, &cx.session);
    if a.title.as_deref().is_some_and(|t| t.trim().is_empty()) {
        return Err(CoreError::invalid_params("title is empty"));
    }
    let changed_deps =
        a.depends_on.is_some() || !a.add_depends_on.is_empty() || !a.remove_depends_on.is_empty();
    let card = {
        let _b = p.board_lock.lock().unwrap();
        let cur = agent_card(p, &a.card_id)?;
        let deps = if changed_deps {
            // Ids of deleted cards (a hand edit) are dropped from the current list.
            let mut d: Vec<CardId> = match &a.depends_on {
                Some(d) => d.clone(),
                None => cur
                    .depends_on
                    .iter()
                    .filter(|d| p.board.get(d).is_ok())
                    .cloned()
                    .collect(),
            };
            d.extend(a.add_depends_on.iter().cloned());
            d.retain(|x| !a.remove_depends_on.contains(x));
            Some(p.board.check_depends_on(Some(&a.card_id), &d)?)
        } else {
            None
        };
        if let Some(Some(parent)) = &a.parent {
            agent_parent(p, Some(&a.card_id), parent)?;
        }
        p.board.update(&a.card_id, |c| {
            if let Some(d) = deps {
                c.depends_on = d;
            }
            if let Some(parent) = a.parent {
                c.parent = parent;
            }
            if let Some(m) = a.model {
                c.model = m.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
            }
            if let Some(e) = a.effort {
                c.effort = e;
            }
            if let Some(t) = a.title {
                c.title = t.trim().to_string();
            }
            if let Some(d) = a.description {
                c.description = d.trim_end().to_string();
            }
            if let Some(x) = a.acceptance {
                c.acceptance = x.trim_end().to_string();
            }
        })?
    };
    app.record(
        p,
        Some(&s.id),
        EventData::CardUpdated {
            card_id: card.id.clone(),
        },
    );
    app.publish_card(p, &card);
    if s.snapshot().card_id.as_ref() == Some(&card.id) {
        let t = card.title.clone();
        s.update(app, |r| r.title = t);
    }
    let mut msg = format!("Updated card {}.", card.id);
    if changed_deps {
        let deps: Vec<&str> = card.depends_on.iter().map(|d| d.as_str()).collect();
        if deps.is_empty() {
            msg.push_str(" It depends on no card.");
        } else {
            msg.push_str(&format!(" It depends on {}.", deps.join(", ")));
        }
    }
    Ok(ToolOutput::text(msg))
}

#[derive(Deserialize)]
struct MoveArgs {
    #[serde(alias = "id", alias = "card")]
    card_id: CardId,
    state: CardState,
    #[serde(default)]
    index: Option<usize>,
}

fn board_move(cx: &CallCtx, a: MoveArgs) -> CoreResult<ToolOutput> {
    let (app, p, s) = (&cx.app, &cx.project, &cx.session);
    let to = agent_column(Some(a.state))?;
    if to == CardState::Ready
        && s.scope.is_manage()
        && p.settings().manager.new_cards == driver_proto::ManagerNewCards::Backlog
    {
        return Err(CoreError::forbidden(
            "the manager settings leave moving cards to ready to the user (new cards: backlog)",
        ));
    }
    let _g = ADOPT.lock().unwrap();
    let c = agent_card(p, &a.card_id)?;
    if c.state == CardState::Review {
        return Err(CoreError::forbidden(format!(
            "card {} is in review: its changeset decides where it goes",
            c.id
        )));
    }
    let rec = s.snapshot();
    if rec.card_id.as_ref() == Some(&c.id) {
        return Err(CoreError::invalid_state(format!(
            "card {} is this session's card; it moves with the session",
            c.id
        )));
    }
    if let Some(o) = other_session_on(app, p, &s.id, &c.id) {
        return Err(CoreError::invalid_state(format!(
            "session {o} is working on card {}",
            c.id
        )));
    }
    // Moving an included card back out of in_progress hands it to a later session.
    let dropped = rec.also_card_ids.contains(&c.id);
    if dropped {
        let id = c.id.clone();
        s.update(app, |r| r.also_card_ids.retain(|x| *x != id));
    }
    let card = app.move_card_to(
        p,
        &c.id,
        to,
        a.index,
        &format!("moved by session {}", s.id),
    )?;
    crate::manage::own_change(app, s, &card.id);
    let mut msg = format!("Card {} is in {}.", card.id, card.state.as_str());
    if dropped {
        msg.push_str(" It is no longer part of this session's work.");
    }
    Ok(ToolOutput::text(msg))
}

fn board_focus(cx: &CallCtx, a: CardArg) -> CoreResult<ToolOutput> {
    let _g = ADOPT.lock().unwrap();
    let msg = focus(&cx.app, &cx.project, &cx.session, a.card_id)?;
    Ok(ToolOutput::text(msg))
}

fn board_include(cx: &CallCtx, a: CardArg) -> CoreResult<ToolOutput> {
    let _g = ADOPT.lock().unwrap();
    let msg = take(&cx.app, &cx.project, &cx.session, &a.card_id)?;
    Ok(ToolOutput::text(msg))
}

/// Make `id` the session's current card. Caller holds [`ADOPT`].
fn focus(app: &App, p: &ProjectCtx, s: &SessionEntry, id: CardId) -> CoreResult<String> {
    let rec = s.snapshot();
    if rec.card_id.as_ref() == Some(&id) {
        return Ok(format!("{id} is already this session's card."));
    }
    let card = p.board.get(&id)?;
    if matches!(card.state, CardState::Done | CardState::Review) {
        return Err(CoreError::invalid_state(format!(
            "card {id} is {}",
            card.state.as_str()
        )));
    }
    if let Some(cs) = rec
        .changeset_id
        .as_ref()
        .and_then(|c| crate::review::flow::get(p, c).ok())
        .filter(|c| !c.state.is_final())
    {
        return Err(CoreError::invalid_state(format!(
            "this session's changes are already changeset {} for {}; one session makes one changeset, so {id} stays for a later session",
            cs.id,
            rec.card_id
                .as_ref()
                .map(|c| format!("card {c}"))
                .unwrap_or_else(|| "this session".into())
        )));
    }
    if let Some(o) = other_session_on(app, p, &s.id, &id) {
        return Err(CoreError::invalid_state(format!(
            "session {o} is working on card {id}"
        )));
    }
    let previous = rec.card_id.clone();
    // The previous card goes back to ready when no other session works on it; the
    // included cards stay with the session.
    crate::sessions::release_main_card(app, s);
    let card = {
        let _b = p.board_lock.lock().unwrap();
        p.board.add_session(&id, &s.id)?
    };
    let title = card.title.clone();
    let cid = id.clone();
    s.update(app, |r| {
        r.also_card_ids.retain(|x| *x != cid);
        r.card_id = Some(cid);
        r.title = title;
    });
    forget_reverse_prompt(p, &s.id);
    app.publish_card(p, &card);
    if rec.preset != Preset::Reviewer {
        app.move_card_quiet(p, Some(&id), CardState::InProgress, "focused by its session");
    }
    let mut msg = format!("Card {id} \"{}\" is this session's card now.", card.title);
    if let Some(prev) = previous {
        msg.push_str(&format!(" {prev} is no longer linked as current."));
    }
    if is_implementer(&rec) {
        msg.push_str(" Your changes go to review as this card's changeset.");
    }
    msg.push_str(&blocked_warning(p, &id));
    Ok(msg)
}

/// Add `id` to the session's work: as its current card when it has none, else as an
/// included card (`also_card_ids`) that moves with the current one
/// ([`crate::sessions::move_work_cards`]). Caller holds [`ADOPT`].
fn take(app: &App, p: &ProjectCtx, s: &SessionEntry, id: &CardId) -> CoreResult<String> {
    let rec = s.snapshot();
    reviewer_takes_no_cards(&rec)?;
    let Some(main) = rec.card_id.clone() else {
        return focus(app, p, s, id.clone());
    };
    if main == *id {
        return Ok(format!("{id} is already this session's card."));
    }
    if rec.also_card_ids.contains(id) {
        return Ok(format!("{id} is already part of this session's work."));
    }
    let card = p.board.get(id)?;
    if matches!(card.state, CardState::Done | CardState::Review) {
        return Err(CoreError::invalid_state(format!(
            "card {id} is {}",
            card.state.as_str()
        )));
    }
    if let Some(o) = other_session_on(app, p, &s.id, id) {
        return Err(CoreError::invalid_state(format!(
            "session {o} is working on card {id}"
        )));
    }
    let card = {
        let _b = p.board_lock.lock().unwrap();
        p.board.add_session(id, &s.id)?
    };
    let cid = id.clone();
    s.update(app, |r| r.also_card_ids.push(cid));
    app.publish_card(p, &card);
    // Where the current card is: in review once the changeset is queued (the next
    // revision carries this card's work too), else in progress.
    let to = match p.board.get(&main) {
        Ok(c) if c.state == CardState::Review => CardState::Review,
        _ => CardState::InProgress,
    };
    app.move_card_quiet(p, Some(id), to, "included in its session's work");
    let mut msg = format!(
        "Card {id} \"{}\" is part of this session's work now, together with {main}: it moves with {main} on the board",
        card.title
    );
    if is_implementer(&rec) {
        msg.push_str(" and goes to review with this session's changeset");
    }
    msg.push('.');
    msg.push_str(&blocked_warning(p, id));
    Ok(msg)
}

/// Reverse mode: give a session that created no card one made from its prompt
/// (`author: user`, since the agent did not write it). Called when a turn ends (and
/// before work is queued), so no implementing session reaches the review queue
/// without a card. No-op once the session has a card.
pub fn ensure_card(app: &App, s: &SessionEntry) {
    let p = &s.project;
    let _g = ADOPT.lock().unwrap();
    let rec = s.snapshot();
    if rec.cards != Some(CardsMode::Create) || rec.card_id.is_some() {
        return;
    }
    let Some(prompt) = p.store.kv_get(&kv_reverse(&s.id)).ok().flatten() else {
        return;
    };
    let first = prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or("Session");
    let title = util::one_line(first, 80);
    let state = if rec.preset == Preset::Reviewer {
        CardState::Ready
    } else {
        CardState::InProgress
    };
    let card = {
        let _b = p.board_lock.lock().unwrap();
        match p
            .board
            .create(&title, prompt.trim_end(), "", Some(state), Author::User)
        {
            Ok(c) => p.board.add_session(&c.id, &s.id).unwrap_or(c),
            Err(e) => {
                tracing::warn!(session = %s.id, "reverse mode: cannot create the card: {e}");
                return;
            }
        }
    };
    tracing::info!(session = %s.id, card = %card.id, "reverse mode: no card by the end of the first turn; created one from the prompt");
    app.record(
        p,
        Some(&s.id),
        EventData::CardCreated {
            card_id: card.id.clone(),
            title: card.title.clone(),
        },
    );
    app.publish_card(p, &card);
    let (id, t) = (card.id.clone(), card.title.clone());
    s.update(app, |r| {
        r.card_id = Some(id);
        r.title = t;
    });
    forget_reverse_prompt(p, &s.id);
}

// ---------------------------------------------------------------------------
// session

fn session_info(cx: &CallCtx) -> CoreResult<ToolOutput> {
    let p = &cx.project;
    let r = cx.session.snapshot();
    let card = r
        .card_id
        .as_ref()
        .and_then(|id| p.board.get(id).ok())
        .map(|c| json!({"id": c.id, "title": c.title, "state": c.state.as_str()}));
    let in_checkout = r.workspace.kind == WorkspaceKind::Checkout;
    Ok(ToolOutput::json(&json!({
        "session_id": r.id,
        "preset": r.preset.as_str(),
        "state": r.state.as_str(),
        "workspace": {
            "kind": if in_checkout { "checkout" } else { "worktree" },
            "path": r.workspace.path,
            "branch": r.workspace.branch,
            "base_branch": r.workspace.base_branch,
        },
        "card": card,
        "also_cards": r.also_card_ids,
        "cards_mode": r.cards.map(|_| "create"),
        "changeset_id": r.changeset_id,
        "tool_scope": r.tool_scope.as_str(),
        "max_tool_result_tokens": super::result_limit(p),
        "plugins": if in_checkout {
            "plugins in .driver/plugins/ are detected as you write them"
        } else {
            "plugins written in this worktree are detected after the changeset is merged"
        },
    })))
}

// ---------------------------------------------------------------------------
// plugins

fn plugin_list(cx: &CallCtx) -> CoreResult<ToolOutput> {
    let infos = crate::plugins::list(&cx.app, &cx.project);
    if infos.is_empty() {
        return Ok(ToolOutput::text(
            "No plugins. A plugin is a folder .driver/plugins/<name>/ with a plugin.toml; the user activates it.",
        ));
    }
    let mut s = String::new();
    for i in &infos {
        let tools = i.tools.iter().filter(|t| t.model_visible).count();
        s.push_str(&format!(
            "{} [{}] {} ({tools} tools)",
            i.name,
            i.state.as_str(),
            util::one_line(&i.description, 100)
        ));
        if let Some(e) = &i.error {
            s.push_str(&format!(" error: {}", util::one_line(e, 160)));
        }
        s.push('\n');
    }
    Ok(ToolOutput::text(s.trim_end().to_string()))
}

#[derive(Deserialize)]
struct NameArg {
    name: String,
}

fn plugin_status(cx: &CallCtx, a: NameArg) -> CoreResult<ToolOutput> {
    let i = crate::plugins::get(&cx.app, &cx.project, a.name.trim())?;
    let hint = match i.state {
        PluginState::Pending => "Waiting for the user to activate it in Agentic Driver. Agents cannot activate plugins.",
        PluginState::Starting => "The server is starting.",
        PluginState::Active => "Running. Its model-visible tools are behind the gateway as plugin.<name>.<tool>.",
        PluginState::Failed => "The server failed; see error, stderr_tail and the log. Fix the code: an edit restarts it.",
        PluginState::Disabled => "Turned off by the user.",
        PluginState::Invalid => "plugin.toml is missing or invalid; see error.",
    };
    let tools: Vec<Value> = i
        .tools
        .iter()
        .map(|t| {
            json!({
                "tool": format!("plugin.{}.{}", i.name, t.name),
                "description": util::one_line(&t.description, 160),
                "model_visible": t.model_visible,
                "app_visible": t.app_visible,
            })
        })
        .collect();
    Ok(ToolOutput::json(&json!({
        "name": i.name,
        "state": i.state.as_str(),
        "hint": hint,
        "description": i.description,
        "dir": i.dir,
        "approved": i.approved,
        "changes": i.changes,
        "tools": tools,
        "error": i.error,
        "stderr_tail": i.stderr_tail,
        "log": i.log,
        "restarts": i.restarts,
    })))
}

#[derive(Deserialize)]
struct ScaffoldArgs {
    name: String,
    #[serde(default)]
    template: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    panel: Option<bool>,
}

async fn plugin_scaffold(cx: &CallCtx, a: ScaffoldArgs) -> CoreResult<ToolOutput> {
    let name = a.name.trim().to_string();
    if !crate::plugins::valid_name(&name) {
        return Err(CoreError::invalid_params(format!(
            "invalid plugin name {name:?}: use lowercase letters, digits, - and _ (start with a letter or digit, at most 64)"
        )));
    }
    let template = match a.template.as_deref() {
        None => Template::Node,
        Some(t) => Template::parse(t).ok_or_else(|| {
            CoreError::invalid_params(format!("unknown template {t:?}: node or python"))
        })?,
    };
    let rec = cx.session.snapshot();
    let ws = std::path::PathBuf::from(&rec.workspace.path);
    let dir = ws.join(crate::plugins::PLUGINS_DIR).join(&name);
    if dir.exists() {
        return Err(CoreError::invalid_state(format!(
            "{} exists already; edit it instead",
            util::slash(&dir)
        )));
    }
    let sc = Scaffold {
        description: a
            .description
            .filter(|d| !d.trim().is_empty())
            .unwrap_or_else(|| format!("The {name} plugin.")),
        name: name.clone(),
        template,
        panel: a.panel.unwrap_or(true),
    };
    let files = templates::files(&sc);
    let d2 = dir.clone();
    let written = files.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        for (rel, text) in &written {
            let path = d2.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, text)?;
        }
        Ok(())
    })
    .await??;
    let list = files
        .iter()
        .map(|(f, _)| f.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let mut msg = format!(
        "Created {} ({list}) from the {} template.",
        util::slash(&dir),
        template.as_str()
    );
    if rec.workspace.kind == WorkspaceKind::Checkout {
        // Detect it now instead of at the next scan.
        let state = crate::plugins::refresh(&cx.app, &cx.project, &name)
            .await
            .map(|i| i.state.as_str())
            .unwrap_or("pending");
        msg.push_str(&format!(" The plugin is {state}: the user must activate it in Agentic Driver before its tools appear as plugin.{name}.<tool> (find them with verb find). Code edits restart the server; changing [server] or [capabilities] in plugin.toml needs the user's approval again."));
    } else {
        msg.push_str(" This is a worktree: Agentic Driver detects plugins in the user's checkout, so it appears (pending the user's activation) after your changeset is merged.");
    }
    if sc.panel {
        msg.push_str(&format!(
            " The panel is ui/main.html, served as {}.",
            templates::panel_uri(&name)
        ));
    }
    Ok(ToolOutput::text(msg))
}

// ---------------------------------------------------------------------------
// history (audit and init sessions)

#[derive(Deserialize)]
struct EventsArgs {
    #[serde(default)]
    session_id: Option<SessionId>,
    #[serde(default)]
    after_seq: Option<i64>,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    kinds: Option<Vec<String>>,
}

fn log_events(cx: &CallCtx, a: EventsArgs) -> CoreResult<ToolOutput> {
    let limit = a.limit.unwrap_or(LOG_DEFAULT).clamp(1, LOG_MAX);
    let page = cx.project.store.query(
        a.session_id.as_ref(),
        a.after_seq,
        Some(limit),
        a.kinds.as_deref(),
    )?;
    let mut s = String::new();
    for e in &page.events {
        s.push_str(
            &json!({"seq": e.seq, "at": e.at, "session_id": e.session_id, "data": e.data})
                .to_string(),
        );
        s.push('\n');
    }
    match (page.more, page.events.last()) {
        (true, Some(last)) => s.push_str(&format!(
            "More events follow: call again with after_seq {}.",
            last.seq
        )),
        _ if page.events.is_empty() => s.push_str("No events."),
        _ => s.push_str(&format!("End of log (last seq {}).", page.last_seq)),
    }
    Ok(ToolOutput::text(s))
}

#[derive(Deserialize)]
struct SessionsArgs {
    #[serde(default = "yes")]
    include_final: bool,
}

fn yes() -> bool {
    true
}

fn log_sessions(cx: &CallCtx, a: SessionsArgs) -> CoreResult<ToolOutput> {
    let all = crate::sessions::list(
        &cx.app,
        &SessionListParams {
            project_id: Some(cx.project.id.clone()),
            card_id: None,
            include_final: a.include_final,
        },
    );
    let rows: Vec<Value> = all
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "title": r.title,
                "preset": r.preset.as_str(),
                "state": r.state.as_str(),
                "card_id": r.card_id,
                "changeset_id": r.changeset_id,
                "backend": r.backend,
                "model": r.reported_model.as_ref().or(r.model.as_ref()),
                "turns": r.usage.turns,
                "cost_usd": r.usage.cost_usd,
                "created": r.created,
                "error": r.error,
            })
        })
        .collect();
    Ok(ToolOutput::json(&json!({"sessions": rows})))
}

// ---------------------------------------------------------------------------
// external MCP servers

fn mcp_list(cx: &CallCtx) -> CoreResult<ToolOutput> {
    let infos = crate::connections::list(&cx.app, &cx.project);
    if infos.is_empty() {
        return Ok(ToolOutput::text(
            "No external MCP servers. mcp.add asks the user to connect one.",
        ));
    }
    let mut s = String::new();
    for i in &infos {
        let scope = match i.scope {
            McpScope::Global => "global",
            McpScope::Project => "project",
        };
        s.push_str(&format!(
            "{} [{}] {scope}: {} tools, ~{} tokens, {} calls",
            i.name,
            i.state.as_str(),
            i.tools.len(),
            i.est_tokens,
            i.calls
        ));
        if !i.description.is_empty() {
            s.push_str(&format!(" - {}", util::one_line(&i.description, 100)));
        }
        let missing: Vec<&str> = i
            .secrets
            .iter()
            .filter(|x| !x.set)
            .map(|x| x.name.as_str())
            .collect();
        if !missing.is_empty() {
            s.push_str(&format!(" (missing secrets: {})", missing.join(", ")));
        }
        if let Some(e) = &i.error {
            s.push_str(&format!(" error: {}", util::one_line(e.lines().next().unwrap_or(""), 160)));
        }
        s.push('\n');
    }
    Ok(ToolOutput::text(s.trim_end().to_string()))
}

#[derive(Deserialize)]
struct McpAddArgs {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    secrets: Vec<String>,
}

fn mcp_add(cx: &CallCtx, a: McpAddArgs) -> CoreResult<ToolOutput> {
    let transport = match (a.command, a.url) {
        (Some(command), None) => McpTransport::Stdio {
            command,
            args: a.args,
            env: a.env,
            cwd: a.cwd,
        },
        (None, Some(url)) => McpTransport::Http {
            url,
            headers: a.headers,
        },
        _ => {
            return Err(CoreError::invalid_params(
                "give either command (stdio) or url (HTTP)",
            ))
        }
    };
    let i = crate::connections::agent_add(
        &cx.app,
        &cx.project,
        &cx.session.id,
        &a.name,
        &a.description,
        transport,
        a.secrets,
    )?;
    let missing: Vec<&str> = i
        .secrets
        .iter()
        .filter(|x| !x.set)
        .map(|x| x.name.as_str())
        .collect();
    let mut s = format!(
        "Requested: {} waits for the user's approval in Agentic Driver (inbox). Its tools appear as mcp.{}.<tool> once approved; agents cannot approve it.",
        i.name, i.name
    );
    if !missing.is_empty() {
        s.push_str(&format!(
            " The user also has to set the secrets {} in Connections.",
            missing.join(", ")
        ));
    }
    Ok(ToolOutput::text(s))
}

fn mcp_remove(cx: &CallCtx, a: NameArg) -> CoreResult<ToolOutput> {
    crate::connections::agent_remove(&cx.app, &cx.project, &a.name)?;
    Ok(ToolOutput::text(format!("Removed {}.", a.name.trim())))
}

fn mcp_set_enabled(cx: &CallCtx, a: NameArg, enabled: bool) -> CoreResult<ToolOutput> {
    let i = crate::connections::set_enabled(
        &cx.app,
        McpSetEnabledParams {
            project_id: cx.project.id.clone(),
            name: a.name.trim().to_string(),
            enabled,
        },
    )?;
    Ok(ToolOutput::text(format!("{} is {} in this project.", i.name, i.state.as_str())))
}
