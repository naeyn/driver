//! `usage.summary`: where context tokens went, per project or per session.
//!
//! One pass over the event log (`session_started`, `tool_usage`, `turn_ended`,
//! `instructions_rendered`), computed on request; nothing is stored. Token numbers
//! other than the backend totals are estimates (about four characters per token).
//!
//! Context shares:
//! * instructions: the guideline block of `CLAUDE.md` as last rendered before each
//!   session started (`instructions_rendered` is project-wide, so it is read in session
//!   scope too), once per session;
//! * skills: the project's skill descriptions as they are now, once per session;
//! * gateway: the standing cost the bridge recorded (`standing` events), per session;
//! * definitions: what `find` and `describe` returned;
//! * results: call results as shown to the agent (after spilling), by source.
//!
//! Standing costs are paid once per session, so the project view adds them up over
//! its sessions. Panel calls and reads come from the user's panels, not an agent's
//! context, and are left out.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use driver_audit::skills::{list_skills, standing_tokens, SKILLS_DIR};
use driver_proto::event::{Event, EventData};
use driver_proto::gateway::ToolOp;
use driver_proto::methods::{
    UsageBudget, UsageLimits, UsageLimitsParams, UsageShare, UsageShareKind, UsageSummary,
    UsageSummaryParams, UsageToolRow,
};
use driver_proto::{BackendId, SessionId, Usage};

use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::store::MAX_LIMIT;

/// Event kinds the summary reads.
pub const KINDS: [&str; 4] = [
    "session_started",
    "tool_usage",
    "turn_ended",
    "instructions_rendered",
];

/// Folds events (in `seq` order) into a [`UsageSummary`].
pub struct Summarizer {
    session: Option<SessionId>,
    /// With `session`: it and the sessions it started as an orchestrator (their
    /// `session_started` names it as parent), found as the events go by.
    scope: HashSet<SessionId>,
    /// Standing tokens of the project's skills, paid once per session.
    skill_tokens: u64,
    max_tool_result_tokens: u32,
    /// Tokens of the guideline block as last rendered.
    instructions_now: u64,
    sessions: u32,
    instructions: u64,
    gateway: u64,
    definitions: u64,
    results: BTreeMap<String, u64>,
    tools: BTreeMap<String, UsageToolRow>,
    spilled: u32,
    bytes_kept_out: u64,
    totals: Usage,
}

impl Summarizer {
    pub fn new(session: Option<SessionId>, skill_tokens: u64, max_tool_result_tokens: u32) -> Self {
        Summarizer {
            scope: session.iter().cloned().collect(),
            session,
            skill_tokens,
            max_tool_result_tokens,
            instructions_now: 0,
            sessions: 0,
            instructions: 0,
            gateway: 0,
            definitions: 0,
            results: BTreeMap::new(),
            tools: BTreeMap::new(),
            spilled: 0,
            bytes_kept_out: 0,
            totals: Usage::default(),
        }
    }

    pub fn add(&mut self, e: &Event) {
        if let EventData::InstructionsRendered { est_tokens, .. } = &e.data {
            // Project-wide: the latest render, never a sum of renders.
            self.instructions_now = *est_tokens;
            return;
        }
        if self.session.is_some() {
            let Some(sid) = &e.session_id else { return };
            if let EventData::SessionStarted { parent_session: Some(parent), .. } = &e.data {
                // A step session counts under the orchestrator that started it.
                if self.scope.contains(parent) {
                    self.scope.insert(sid.clone());
                }
            }
            if !self.scope.contains(sid) {
                return;
            }
        }
        match &e.data {
            EventData::SessionStarted { .. } => {
                self.sessions += 1;
                self.instructions += self.instructions_now;
            }
            EventData::TurnEnded { usage, .. } => add_usage(&mut self.totals, usage),
            EventData::ToolUsage {
                op,
                tool,
                source,
                est_input_tokens,
                est_output_tokens,
                output_bytes,
                is_error,
                spilled,
                full_bytes,
                ..
            } => {
                let (tin, tout) = (*est_input_tokens as u64, *est_output_tokens as u64);
                match op {
                    ToolOp::Standing => self.gateway += tout,
                    ToolOp::Find => self.definitions += tout,
                    ToolOp::Describe => {
                        self.definitions += tout;
                        self.row(tool, source).definitions += 1;
                    }
                    ToolOp::Call => {
                        *self.results.entry(source.clone()).or_default() += tout;
                        let r = self.row(tool, source);
                        r.calls += 1;
                        r.errors += u32::from(*is_error);
                        r.est_input_tokens += tin;
                        r.est_output_tokens += tout;
                        r.largest_result_tokens = r.largest_result_tokens.max(tout);
                        if spilled.is_some() {
                            r.spilled += 1;
                            self.spilled += 1;
                            self.bytes_kept_out +=
                                full_bytes.unwrap_or(0).saturating_sub(*output_bytes);
                        }
                    }
                    ToolOp::PanelCall | ToolOp::PanelRead => {}
                }
            }
            _ => {}
        }
    }

    fn row(&mut self, tool: &str, source: &str) -> &mut UsageToolRow {
        let r = self.tools.entry(tool.to_string()).or_default();
        if r.tool.is_empty() {
            r.tool = tool.to_string();
        }
        r.source = source.to_string();
        r
    }

    pub fn finish(self) -> UsageSummary {
        let mut shares = vec![
            share(UsageShareKind::Instructions, None, self.instructions),
            share(
                UsageShareKind::Skills,
                None,
                self.skill_tokens * self.sessions as u64,
            ),
            share(UsageShareKind::Gateway, None, self.gateway),
            share(UsageShareKind::Definitions, None, self.definitions),
        ];
        for (source, n) in self.results {
            shares.push(share(UsageShareKind::Results, Some(source), n));
        }
        shares.retain(|s| s.est_tokens > 0);
        shares.sort_by(|a, b| b.est_tokens.cmp(&a.est_tokens));
        let mut tools: Vec<UsageToolRow> = self.tools.into_values().collect();
        let never_called: Vec<String> = tools
            .iter()
            .filter(|r| r.calls == 0 && r.definitions > 0)
            .map(|r| r.tool.clone())
            .collect();
        tools.sort_by(|a, b| {
            (b.est_input_tokens + b.est_output_tokens)
                .cmp(&(a.est_input_tokens + a.est_output_tokens))
                .then_with(|| a.tool.cmp(&b.tool))
        });
        UsageSummary {
            session_id: self.session,
            sessions: self.sessions,
            shares,
            tools,
            never_called,
            budget: UsageBudget {
                max_tool_result_tokens: self.max_tool_result_tokens,
                spilled: self.spilled,
                bytes_kept_out: self.bytes_kept_out,
            },
            totals: self.totals,
        }
    }
}

fn share(kind: UsageShareKind, source: Option<String>, est_tokens: u64) -> UsageShare {
    UsageShare {
        kind,
        source,
        est_tokens,
    }
}

/// Like the session totals (`sessions.rs`): `turn_ended` carries one turn's usage.
fn add_usage(total: &mut Usage, turn: &Usage) {
    total.input_tokens += turn.input_tokens;
    total.output_tokens += turn.output_tokens;
    total.cache_read_tokens += turn.cache_read_tokens;
    total.cache_creation_tokens += turn.cache_creation_tokens;
    total.cost_usd += turn.cost_usd;
    total.turns += turn.turns;
    total.partial_turns += turn.partial_turns;
}

/// Standing tokens of the project's skills (descriptions as they are now).
fn skill_tokens(p: &ProjectCtx) -> u64 {
    list_skills(&p.root.join(SKILLS_DIR))
        .iter()
        .filter_map(|e| e.doc.as_ref().map(|d| (e, d)))
        .filter(|(_, d)| !d.description.is_empty())
        .map(|(e, d)| standing_tokens(&e.name, &d.description, &crate::audit::EST))
        .sum()
}

/// `usage.summary`.
/// How long a `usage.limits` answer is served from the cache.
pub const PLAN_LIMITS_TTL: Duration = Duration::from_secs(5 * 60);
/// How long a failed or empty answer is (so a logged-out CLI is not started on every ask).
pub const PLAN_LIMITS_FAILED_TTL: Duration = Duration::from_secs(60);

/// Answers of `usage.limits` by backend, with when they were asked. One ask at a time:
/// callers wait for a running one and get its answer.
pub type PlanCache = tokio::sync::Mutex<HashMap<BackendId, (Instant, UsageLimits)>>;

/// `usage.limits`: the account's plan limits from the backend (by default Claude Code),
/// from the cache when fresh. A backend that cannot answer gives `available: false` and
/// the reason, not an error; an unknown backend is an error.
pub async fn limits(app: &Arc<App>, params: UsageLimitsParams) -> CoreResult<UsageLimits> {
    let adapter = match &params.backend {
        Some(id) => Some(app.adapter(id)?),
        None => {
            let reporting = || app.adapters().iter().filter(|a| a.reports_plan_limits() && a.info().available);
            reporting()
                .find(|a| a.id() == BackendId::claude_code())
                .or_else(|| reporting().next())
                .cloned()
        }
    };
    let Some(adapter) = adapter.filter(|a| a.reports_plan_limits()) else {
        return Ok(UsageLimits {
            backend: params.backend.unwrap_or_else(BackendId::claude_code),
            available: false,
            reason: Some("No installed backend reports plan limits.".into()),
            plan: None,
            limits: Vec::new(),
            fetched_at: crate::util::now(),
        });
    };
    let id = adapter.id();
    let mut cache = app.plan_limits.lock().await;
    if !params.refresh {
        if let Some((at, u)) = cache.get(&id) {
            let ttl = if u.available { PLAN_LIMITS_TTL } else { PLAN_LIMITS_FAILED_TTL };
            if at.elapsed() < ttl {
                return Ok(u.clone());
            }
        }
    }
    let u = match adapter.plan_limits().await {
        Ok(mut u) => {
            u.backend = id.clone();
            u
        }
        Err(e) => {
            tracing::info!(backend = %id, "plan limits: {e}");
            UsageLimits {
                backend: id.clone(),
                available: false,
                reason: Some(e.to_string()),
                plan: None,
                limits: Vec::new(),
                fetched_at: crate::util::now(),
            }
        }
    };
    cache.insert(id, (Instant::now(), u.clone()));
    Ok(u)
}

pub async fn summary(app: &Arc<App>, params: UsageSummaryParams) -> CoreResult<UsageSummary> {
    let p = app.project(&params.project_id)?;
    crate::review::blocking(move || {
        let mut acc = Summarizer::new(
            params.session_id.clone(),
            skill_tokens(&p),
            crate::gateway::result_limit(&p),
        );
        let kinds: Vec<String> = KINDS.iter().map(|k| k.to_string()).collect();
        let mut after = 0i64;
        loop {
            let page = p
                .store
                .query(None, Some(after), Some(MAX_LIMIT), Some(&kinds))?;
            for e in &page.events {
                acc.add(e);
            }
            match page.events.last() {
                Some(last) if page.more => after = last.seq,
                _ => break,
            }
        }
        let out = acc.finish();
        if let Some(s) = &params.session_id {
            if out.sessions == 0 {
                return Err(CoreError::not_found(format!("session {s}")));
            }
        }
        Ok(out)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(seq: i64, session: Option<&str>, data: serde_json::Value) -> Event {
        serde_json::from_value(json!({
            "seq": seq,
            "project_id": "p-1",
            "session_id": session,
            "at": "2026-11-22T10:00:00.000Z",
            "data": data,
        }))
        .unwrap()
    }

    fn started(seq: i64, s: &str) -> Event {
        ev(
            seq,
            Some(s),
            json!({"type": "session_started", "backend": "fake", "preset": "pair",
                   "workspace": {"kind": "checkout", "path": "/repo"}}),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn usage(
        seq: i64,
        s: &str,
        op: &str,
        tool: &str,
        source: &str,
        tin: u32,
        tout: u32,
        spill: Option<(u64, u64)>,
    ) -> Event {
        let (out_bytes, full) = spill.unwrap_or((tout as u64 * 4, 0));
        ev(
            seq,
            Some(s),
            json!({"type": "tool_usage", "op": op, "tool": tool, "source": source,
                   "input_bytes": tin * 4, "est_input_tokens": tin,
                   "output_bytes": out_bytes, "est_output_tokens": tout, "is_error": false,
                   "spilled": spill.map(|_| "/tmp/x.txt"),
                   "full_bytes": spill.map(|_| full)}),
        )
    }

    fn turn(seq: i64, s: &str, input: u64, cost: f64) -> Event {
        ev(
            seq,
            Some(s),
            json!({"type": "turn_ended", "outcome": "completed",
                   "usage": {"input_tokens": input, "output_tokens": 10, "cache_read_tokens": 0,
                             "cache_creation_tokens": 0, "cost_usd": cost, "turns": 1}}),
        )
    }

    fn events() -> Vec<Event> {
        vec![
            ev(
                1,
                None,
                json!({"type": "instructions_rendered", "target": "CLAUDE.md", "est_tokens": 100, "changed": true}),
            ),
            started(2, "s-a"),
            usage(3, "s-a", "standing", "driver", "gateway", 0, 300, None),
            usage(4, "s-a", "find", "board list", "gateway", 5, 40, None),
            usage(5, "s-a", "describe", "board.list", "builtin", 0, 60, None),
            usage(
                6,
                "s-a",
                "describe",
                "plugin.x.big",
                "plugin:x",
                0,
                80,
                None,
            ),
            usage(7, "s-a", "call", "board.list", "builtin", 10, 200, None),
            usage(
                8,
                "s-a",
                "call",
                "mcp.gh.search",
                "mcp:gh",
                20,
                500,
                Some((2000, 50_000)),
            ),
            usage(
                9,
                "s-a",
                "panel_call",
                "plugin.x.big",
                "plugin:x",
                1,
                9_999,
                None,
            ),
            turn(10, "s-a", 1000, 0.5),
            // A re-render: later sessions see the new size; it is not added up.
            ev(
                11,
                None,
                json!({"type": "instructions_rendered", "target": "CLAUDE.md", "est_tokens": 150, "changed": true}),
            ),
            started(12, "s-b"),
            usage(13, "s-b", "standing", "driver", "gateway", 0, 300, None),
            usage(14, "s-b", "call", "board.list", "builtin", 10, 100, None),
            turn(15, "s-b", 500, 0.25),
            turn(16, "s-b", 500, 0.25),
        ]
    }

    fn run(session: Option<&str>) -> UsageSummary {
        let mut acc = Summarizer::new(session.map(SessionId::new), 20, 10_000);
        for e in &events() {
            acc.add(e);
        }
        acc.finish()
    }

    fn share_of(s: &UsageSummary, kind: UsageShareKind, source: Option<&str>) -> u64 {
        s.shares
            .iter()
            .find(|x| x.kind == kind && x.source.as_deref() == source)
            .map_or(0, |x| x.est_tokens)
    }

    #[test]
    fn project_summary() {
        let s = run(None);
        assert_eq!(s.sessions, 2);
        assert_eq!(share_of(&s, UsageShareKind::Instructions, None), 250);
        assert_eq!(share_of(&s, UsageShareKind::Skills, None), 40);
        assert_eq!(share_of(&s, UsageShareKind::Gateway, None), 600);
        assert_eq!(share_of(&s, UsageShareKind::Definitions, None), 180);
        assert_eq!(share_of(&s, UsageShareKind::Results, Some("builtin")), 300);
        assert_eq!(share_of(&s, UsageShareKind::Results, Some("mcp:gh")), 500);
        // Panel use never counts as agent context.
        assert!(s.shares.iter().all(|x| x.est_tokens < 9_999));
        assert!(s
            .shares
            .windows(2)
            .all(|w| w[0].est_tokens >= w[1].est_tokens));

        assert_eq!(s.tools[0].tool, "mcp.gh.search");
        let list = s.tools.iter().find(|r| r.tool == "board.list").unwrap();
        assert_eq!(
            (list.calls, list.definitions, list.est_output_tokens),
            (2, 1, 300)
        );
        assert_eq!(list.largest_result_tokens, 200);
        assert_eq!(s.never_called, ["plugin.x.big"]);

        assert_eq!(s.budget.spilled, 1);
        assert_eq!(s.budget.bytes_kept_out, 48_000);
        assert_eq!(s.budget.max_tool_result_tokens, 10_000);
        assert_eq!(s.totals.input_tokens, 2000);
        assert_eq!(s.totals.turns, 3);
        assert!((s.totals.cost_usd - 1.0).abs() < 1e-9);
    }

    #[test]
    fn session_summary() {
        let s = run(Some("s-b"));
        assert_eq!(s.sessions, 1);
        assert_eq!(s.session_id, Some(SessionId::new("s-b")));
        // The render before s-b started, read although it has no session.
        assert_eq!(share_of(&s, UsageShareKind::Instructions, None), 150);
        assert_eq!(share_of(&s, UsageShareKind::Skills, None), 20);
        assert_eq!(share_of(&s, UsageShareKind::Results, Some("mcp:gh")), 0);
        assert_eq!(s.tools.len(), 1);
        assert!(s.never_called.is_empty());
        assert_eq!(s.budget.spilled, 0);
        assert_eq!(s.totals.input_tokens, 1000);
        assert_eq!(s.totals.turns, 2);
    }

    #[test]
    fn orchestrator_summary_counts_its_steps() {
        let step = |seq: i64, s: &str, parent: &str| {
            ev(
                seq,
                Some(s),
                json!({"type": "session_started", "backend": "fake", "preset": "implementer",
                       "workspace": {"kind": "worktree", "path": "/wt"}, "parent_session": parent}),
            )
        };
        let mut events = events();
        events.extend([
            started(20, "s-o"),
            turn(21, "s-o", 100, 0.1),
            step(22, "s-c", "s-o"),
            turn(23, "s-c", 300, 0.2),
            // Started by another orchestrator: not counted.
            step(24, "s-x", "s-a"),
            turn(25, "s-x", 700, 0.4),
            usage(26, "s-c", "call", "board.list", "builtin", 10, 50, None),
        ]);
        let fold = |session: &str| {
            let mut acc = Summarizer::new(Some(SessionId::new(session)), 20, 10_000);
            for e in &events {
                acc.add(e);
            }
            acc.finish()
        };
        let o = fold("s-o");
        assert_eq!(o.sessions, 2);
        assert_eq!(o.totals.input_tokens, 400);
        assert_eq!(o.totals.turns, 2);
        assert_eq!(share_of(&o, UsageShareKind::Results, Some("builtin")), 50);
        // The step's own view is only the step.
        let c = fold("s-c");
        assert_eq!((c.sessions, c.totals.input_tokens), (1, 300));
        // s-a started s-x, so s-a's view holds both.
        let a = fold("s-a");
        assert_eq!((a.sessions, a.totals.input_tokens), (2, 1700));
    }
}
