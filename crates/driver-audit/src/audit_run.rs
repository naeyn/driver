//! Audit run support: what an audit session reads and how its output is checked.
//!
//! * [`audit_brief`]: the session's first message. Markdown, redacted and bounded
//!   (every list is cut to a token budget and ends with `... N more`): the task and
//!   its rules, signals, hints, recent sessions, the instruction inventory with
//!   standing costs, pending proposals (do not duplicate), rejected proposals (do not
//!   raise again without new evidence), the `ProposalDraft` format, paging and the
//!   token limit.
//! * [`excerpt_page`]: one bounded page of the event log for the session's paging
//!   tool. One line per event (`#seq [session] kind: details`), redacted, clipped per
//!   kind; tool results are reduced to ok/error (an error keeps its first line),
//!   thinking is skipped. A page always holds at least one event.
//! * [`audit_tokens_used`], [`token_gate`]: the token limit (default 150 000) at
//!   which an audit or init session pauses and asks.
//! * Reference repositories (spec Workflow 1): [`reference_brief`] collects the
//!   instruction files of other repositories read-only, with line numbers;
//!   [`reference_page`] pages through one file; [`reference_evidence_checker`],
//!   [`inline_citations`] and [`validate_reference_draft`] make sure every citation
//!   (`[ref: label/path:line]` and `reference_file` evidence) points at a real line.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use driver_proto::audit::{
    AuditSettings, Evidence, EvidenceSource, Hint, InstructionKind, Proposal, ProposalAction,
    ProposalContent, ProposalDraft, ProposalFile, ProposalOrigin, ProposalState, ProposalTarget,
    Signal, SkillInfo, TextEdit, TokenGateStatus,
};
use driver_proto::{Behavior, Event, EventData, SessionId};
use serde::{Deserialize, Serialize};

use crate::checks::Interpreter;
use crate::commands::{command_of_input, SHELL_TOOLS};
use crate::fsutil;
use crate::guidelines;
use crate::hints::AuditState;
use crate::input::{rel_to_workspace, tool_path, LogView, EDIT_TOOLS};
use crate::instructions::InstructionSet;
use crate::proposals::{self, action_str, check_lax_rel_path, ValidateContext};
use crate::redact::redacted;
use crate::skills;
use crate::text::{clip, TokenEstimator};

/// Default token budget of [`audit_brief`].
pub const DEFAULT_BRIEF_TOKENS: u64 = 12_000;
/// Default token budget of [`reference_brief`].
pub const DEFAULT_REFERENCE_BRIEF_TOKENS: u64 = 60_000;
/// Evidence items shown per signal or hint in a brief.
pub const BRIEF_EVIDENCE: usize = 5;

// ---------------------------------------------------------------------------
// labels

/// Short human label of an evidence source, as briefs and excerpts print it:
/// `#12 [s1]`, `session s1`, `cli 0b6f…:41`, `src/a.rs:3`, `[ref: label/path:7]`,
/// `check fmt.ps1`.
pub fn evidence_label(src: &EvidenceSource) -> String {
    match src {
        EvidenceSource::Event { session_id, seq } => match session_id {
            Some(s) => format!("#{seq} [{s}]"),
            None => format!("#{seq}"),
        },
        EvidenceSource::Session { session_id } => format!("session {session_id}"),
        EvidenceSource::CliSession {
            cli_session_id,
            line,
            uuid,
        } => {
            let mut s = format!("cli {cli_session_id}");
            if let Some(l) = line {
                s.push_str(&format!(":{l}"));
            }
            if let Some(u) = uuid {
                s.push_str(&format!(" ({})", u.chars().take(8).collect::<String>()));
            }
            s
        }
        EvidenceSource::File { path, line } => match line {
            Some(l) => format!("{path}:{l}"),
            None => path.clone(),
        },
        EvidenceSource::ReferenceFile { repo, path, line } => match line {
            Some(l) => format!("[ref: {repo}/{path}:{l}]"),
            None => format!("[ref: {repo}/{path}]"),
        },
        EvidenceSource::Check { check } => format!("check {check}"),
    }
}

/// `guideline naming`, `skill release`, `check fmt.ps1`, `manual guide`, `working
/// agreement`.
pub fn target_label(t: &ProposalTarget) -> String {
    match t {
        ProposalTarget::Skill { name } => format!("skill {name}"),
        ProposalTarget::Guideline { name } => format!("guideline {name}"),
        ProposalTarget::Check { name } => format!("check {name}"),
        ProposalTarget::ManualGuide => "manual guide".into(),
        ProposalTarget::WorkingAgreement => "working agreement".into(),
    }
}

fn evidence_list(ev: &[Evidence], max: usize) -> String {
    let mut parts: Vec<String> = ev
        .iter()
        .take(max)
        .map(|e| {
            let l = evidence_label(&e.source);
            if e.note.trim().is_empty() {
                l
            } else {
                format!("{l} \"{}\"", clip(&e.note, 90))
            }
        })
        .collect();
    if ev.len() > max {
        parts.push(format!("+{} more", ev.len() - max));
    }
    parts.join("; ")
}

/// Append `items` (one line each) while they fit `budget` tokens; the rest becomes a
/// `- ... N more` line. The first item is always kept.
fn push_budgeted(out: &mut String, items: &[String], budget: u64, est: &dyn TokenEstimator) {
    let mut used = 0u64;
    for (i, it) in items.iter().enumerate() {
        let t = est.estimate(it) + 1;
        if i > 0 && used + t > budget {
            out.push_str(&format!("- ... {} more\n", items.len() - i));
            return;
        }
        used += t;
        out.push_str(it);
        out.push('\n');
    }
}

// ---------------------------------------------------------------------------
// audit brief

/// Names of the tools the core gives the audit session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BriefTools<'a> {
    /// Pages through the event log ([`excerpt_page`]).
    pub excerpt: &'a str,
    /// Submits one `ProposalDraft`.
    pub submit: &'a str,
}

impl Default for BriefTools<'_> {
    fn default() -> Self {
        BriefTools {
            excerpt: "audit.excerpt",
            submit: "audit.propose",
        }
    }
}

/// Everything [`audit_brief`] reads.
pub struct BriefInput<'a> {
    /// Display name of the project.
    pub project_name: &'a str,
    pub view: &'a LogView<'a>,
    pub settings: &'a AuditSettings,
    pub signals: &'a [Signal],
    pub hints: &'a [Hint],
    pub instructions: &'a InstructionSet,
    /// The skills view ([`crate::skills::skill_inventory`]); when empty, skills are
    /// listed from `instructions` without usage.
    pub skills: &'a [SkillInfo],
    /// Stored proposals (any state): pending ones are listed as "do not duplicate",
    /// rejected ones as "do not raise again without new evidence".
    pub proposals: &'a [Proposal],
    pub state: &'a AuditState,
    /// Tokens the audit session has used so far (0 at the start).
    pub tokens_used: u64,
    pub tools: BriefTools<'a>,
    /// Token budget of the whole brief ([`DEFAULT_BRIEF_TOKENS`]).
    pub max_tokens: u64,
    pub estimator: &'a dyn TokenEstimator,
}

fn signal_kind_str(s: &Signal) -> &'static str {
    use driver_proto::audit::SignalKind::*;
    match s.kind {
        Correction => "correction",
        Repetition => "repetition",
        UnusedWeight => "unused weight",
        DeadReference => "dead reference",
        Friction => "friction",
    }
}

fn signal_lines(signals: &[Signal]) -> Vec<String> {
    signals
        .iter()
        .map(|s| {
            let mut l = format!(
                "- [{}] {} (signal {})",
                signal_kind_str(s),
                clip(&s.summary, 240),
                s.id
            );
            if !s.paths.is_empty() {
                let shown: Vec<&str> = s.paths.iter().take(5).map(String::as_str).collect();
                l.push_str(&format!("\n  paths: {}", shown.join(", ")));
                if s.paths.len() > 5 {
                    l.push_str(&format!(" +{} more", s.paths.len() - 5));
                }
            }
            if !s.evidence.is_empty() {
                l.push_str(&format!("\n  evidence: {}", evidence_list(&s.evidence, BRIEF_EVIDENCE)));
            }
            l
        })
        .collect()
}

fn hint_lines(hints: &[Hint]) -> Vec<String> {
    hints
        .iter()
        .map(|h| {
            let mut l = format!("- {}: {}", clip(&h.title, 120), clip(&h.summary, 240));
            if !h.evidence.is_empty() {
                l.push_str(&format!("\n  evidence: {}", evidence_list(&h.evidence, BRIEF_EVIDENCE)));
            }
            l
        })
        .collect()
}

fn session_lines(view: &LogView<'_>, last_audit_seq: i64) -> Vec<String> {
    view.sessions
        .iter()
        .rev()
        .map(|s| {
            let prompts: Vec<&str> = view.user_prompts(s).map(|(_, t)| t).collect();
            let started: String = s.started_at.chars().take(16).collect();
            let new = if s.first_seq > last_audit_seq { ", new" } else { "" };
            let mut l = format!(
                "- {} #{}..#{} ({started}{new}), {} prompt(s)",
                s.id,
                s.first_seq,
                s.last_seq,
                prompts.len()
            );
            if let Some(p) = prompts.first() {
                l.push_str(&format!(": \"{}\"", clip(p, 100)));
            }
            l
        })
        .collect()
}

fn inventory_lines(input: &BriefInput<'_>) -> Vec<String> {
    let est = input.estimator;
    let set = input.instructions;
    let mut out = Vec::new();
    // guidelines
    let gs: Vec<guidelines::Guideline> = set
        .of_kind(InstructionKind::Guideline)
        .map(|d| guidelines::parse_guideline(&format!("{}.md", d.name), d.main_text()))
        .collect();
    out.push(format!(
        "Guidelines ({}; rendered into CLAUDE.md/AGENTS.md, about {} tokens in every session):",
        gs.len(),
        guidelines::guidelines_cost(&gs, est)
    ));
    if gs.is_empty() {
        out.push("- (none)".into());
    }
    for (g, d) in gs.iter().zip(set.of_kind(InstructionKind::Guideline)) {
        let scope = if g.applies_to.is_empty() {
            String::from("all files")
        } else {
            g.applies_to.join(", ")
        };
        out.push(format!(
            "- {} \"{}\" ({}, {} lines, applies to {scope})",
            g.name,
            clip(&g.title, 80),
            d.main_path(),
            d.main_text().lines().count()
        ));
    }
    // skills
    let skill_docs: Vec<_> = set.of_kind(InstructionKind::Skill).collect();
    out.push(format!(
        "Skills ({}; the name and description are in every session, the body only when used):",
        input.skills.len().max(skill_docs.len())
    ));
    if !input.skills.is_empty() {
        for s in input.skills {
            let u = &s.usage;
            let avail = u
                .sessions_available
                .map(|n| format!(" of {n}"))
                .unwrap_or_default();
            let last = u
                .last_used
                .as_deref()
                .map(|t| format!(", last {}", t.chars().take(10).collect::<String>()))
                .unwrap_or_default();
            out.push(format!(
                "- {} (~{} standing, ~{} body tokens; used in {}{avail} sessions{last}): {}",
                s.name,
                s.standing_tokens,
                s.body_tokens,
                u.sessions_invoked,
                clip(&s.description, 140)
            ));
        }
    } else if skill_docs.is_empty() {
        out.push("- (none)".into());
    } else {
        for d in &skill_docs {
            let desc = d.description.as_deref().unwrap_or("");
            out.push(format!(
                "- {} (~{} standing tokens): {}",
                d.name,
                skills::standing_tokens(&d.name, desc, est),
                clip(desc, 140)
            ));
        }
    }
    // checks
    let checks: Vec<_> = set.of_kind(InstructionKind::Check).collect();
    out.push(format!(
        "Checks ({}; scripts run after each changeset, not in the context):",
        checks.len()
    ));
    if checks.is_empty() {
        out.push("- (none)".into());
    }
    for d in checks {
        let interp = Interpreter::for_file(&d.name)
            .map(|i| i.family())
            .unwrap_or("?");
        let mut l = format!("- {} [{interp}]", d.name);
        if let Some(r) = d.rule.as_deref().or(d.description.as_deref()) {
            l.push_str(&format!(" rule: \"{}\"", clip(r, 140)));
        }
        if !d.applies_to.is_empty() {
            l.push_str(&format!(" (applies to {})", d.applies_to.join(", ")));
        }
        out.push(l);
    }
    // manual guide
    match set.of_kind(InstructionKind::ManualGuide).next() {
        Some(d) => out.push(format!(
            "Manual guide: {} ({} lines; for people working by hand, not in the context)",
            d.main_path(),
            d.main_text().lines().count()
        )),
        None => out.push("Manual guide: missing (.driver/manual.md)".into()),
    }
    out
}

fn pending_lines(proposals: &[Proposal]) -> Vec<String> {
    proposals
        .iter()
        .filter(|p| p.state == ProposalState::Pending)
        .map(|p| {
            format!(
                "- {} {} \"{}\" ({})",
                action_str(p.action),
                target_label(&p.target),
                clip(&p.title, 120),
                p.id
            )
        })
        .collect()
}

fn rejected_lines(proposals: &[Proposal], state: &AuditState) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut rejected: Vec<&Proposal> = proposals
        .iter()
        .filter(|p| p.state == ProposalState::Rejected)
        .collect();
    rejected.sort_by(|a, b| b.decided.cmp(&a.decided));
    for p in rejected {
        if !seen.insert(p.fingerprint.as_str()) {
            continue;
        }
        let mut l = format!(
            "- {} {} \"{}\"",
            action_str(p.action),
            target_label(&p.target),
            clip(&p.title, 120)
        );
        if let Some(d) = &p.decided {
            l.push_str(&format!(", rejected {}", d.chars().take(10).collect::<String>()));
        }
        if let Some(r) = state.rejected.get(&p.fingerprint) {
            if r.last_seq > 0 {
                l.push_str(&format!(" at #{}", r.last_seq));
            }
            if r.count > 1 {
                l.push_str(&format!(" ({} times)", r.count));
            }
        }
        if let Some(n) = p.decision_note.as_deref().filter(|n| !n.trim().is_empty()) {
            l.push_str(&format!("\n  user's note: \"{}\"", clip(n, 200)));
        }
        if !p.evidence.is_empty() {
            l.push_str(&format!("\n  cited: {}", evidence_list(&p.evidence, BRIEF_EVIDENCE)));
        }
        out.push(l);
    }
    for (fp, r) in &state.rejected {
        if seen.contains(fp.as_str()) {
            continue;
        }
        out.push(format!(
            "- proposal {} (fingerprint {fp}) rejected at #{}",
            r.proposal_id, r.last_seq
        ));
    }
    out
}

/// Example drafts, serialised from the real types so the format cannot drift.
fn draft_examples() -> String {
    let guideline = ProposalDraft {
        title: "Run the formatter before finishing".into(),
        rationale: "Review asked for formatting fixes in three sessions.".into(),
        target: ProposalTarget::Guideline {
            name: "formatting".into(),
        },
        action: ProposalAction::Add,
        content: ProposalContent::Full {
            text: "---\ntitle: Formatting\napplies_to: [\"src/**\"]\n---\nRun `cargo fmt` before you finish a change.\n".into(),
            files: Vec::new(),
        },
        evidence: vec![
            Evidence {
                source: EvidenceSource::Event {
                    session_id: Some(SessionId::from("s-1")),
                    seq: 120,
                },
                note: "review: please run cargo fmt".into(),
            },
            Evidence {
                source: EvidenceSource::File {
                    path: "rustfmt.toml".into(),
                    line: None,
                },
                note: String::new(),
            },
        ],
    };
    let patch = ProposalDraft {
        title: "Name the test command in the release skill".into(),
        rationale: "The skill says `make test`; the Makefile has no such target.".into(),
        target: ProposalTarget::Skill {
            name: "release".into(),
        },
        action: ProposalAction::Edit,
        content: ProposalContent::Patch {
            edits: vec![TextEdit {
                old: "make test".into(),
                new: "cargo test --workspace".into(),
            }],
        },
        evidence: vec![Evidence {
            source: EvidenceSource::File {
                path: ".driver/skills/release/SKILL.md".into(),
                line: Some(12),
            },
            note: "names make test".into(),
        }],
    };
    let check = ProposalDraft {
        title: "Fail when a TODO lands in src".into(),
        rationale: "Changesets with TODOs were sent back four times.".into(),
        target: ProposalTarget::Check {
            name: "no-todo.ps1".into(),
        },
        action: ProposalAction::Add,
        content: ProposalContent::Full {
            text: "$hits = Select-String -Path src\\*.rs -Pattern 'TODO'\nif ($hits) { Write-Output \"TODO in $($hits[0].Path)\"; exit 1 }\nexit 0\n".into(),
            files: vec![ProposalFile {
                path: "checks.toml".into(),
                text: "[[check]]\nfile = \"no-todo.ps1\"\nrule = \"No TODO comments in src\"\napplies_to = [\"src/**\"]\n".into(),
            }],
        },
        evidence: vec![Evidence {
            source: EvidenceSource::Session {
                session_id: SessionId::from("s-7"),
            },
            note: "changes requested: remove the TODO".into(),
        }],
    };
    let mut out = String::new();
    for d in [guideline, patch, check] {
        out.push_str("```json\n");
        out.push_str(&serde_json::to_string_pretty(&d).unwrap_or_default());
        out.push_str("\n```\n");
    }
    out
}

/// The audit session's brief (its first message). Redacted; bounded by
/// `input.max_tokens` (each list is cut to its share and ends with `... N more`).
pub fn audit_brief(input: &BriefInput<'_>) -> String {
    let est = input.estimator;
    let max = input.max_tokens.max(2_000);
    let t = input.tools;
    let last_audit = input.state.last_audit_seq;
    let mut out = String::new();
    out.push_str(&format!("# Audit: {}\n\n", clip(input.project_name, 80)));
    out.push_str(
        "You review how agents have worked in this project and propose small, \
         evidence-backed changes to its instructions: guidelines, skills, checks, the \
         manual guide and the working agreement. Removing or shortening an instruction \
         is as useful as adding one.\n\n",
    );
    out.push_str("## Rules\n");
    out.push_str(&format!(
        "1. Do not edit, create or delete files and do not run commands that change \
         anything. Your only output is proposals, submitted one at a time with `{}`; the \
         user accepts, edits or rejects each one.\n",
        t.submit
    ));
    out.push_str(
        "2. Every proposal cites evidence: log events (`#seq`), sessions, files of the \
         project (with a line where it helps) or checks. Evidence is verified; a proposal \
         citing an unknown event, session, file or line is refused with the reason.\n",
    );
    out.push_str(
        "3. Pick the cheapest place. A check costs no context and enforces; a guideline \
         is paid in every session; a skill pays one listing line and loads its body only \
         when used; the manual guide is for people. Each proposal shows its token cost.\n",
    );
    out.push_str(
        "4. A check is a script that runs with the user's rights once accepted: give the \
         complete script; no network access; do not change files; exit 0 passes, any \
         other exit code fails with a one-line message. Interpreters: .ps1, .sh, .py, \
         .js/.mjs/.cjs, .cmd/.bat. It runs in the workspace root with DRIVER_CHANGED_FILES \
         (path of a file listing the changed paths, one per line), DRIVER_BASE and \
         DRIVER_HEAD (commits, when known). The agent's work may already be committed: \
         to find what a change added, use these, never a diff against HEAD.\n",
    );
    out.push_str(
        "5. Do not duplicate a pending proposal. Do not raise a rejected change again \
         unless you cite new evidence (events after the rejection).\n",
    );
    out.push_str(
        "6. Signals below are computed without a model and can be wrong; read the \
         excerpts before you act on one. Tool output is shortened and redacted on \
         purpose; never try to recover secrets.\n\n",
    );
    out.push_str(&format!(
        "## Event log\n{} session(s) in the log, events #1..#{}; last audit at #{}. \
         Read it with `{}` (arguments: `cursor` = last seq you have read, 0 to start; \
         optional `filter`: `{{\"sessions\": [\"<id>\"], \"kinds\": [\"user_message\", \
         \"tool_call\"]}}`). Each page holds about {} tokens; continue with the \
         `next_cursor` it returns.\n\n",
        input.view.sessions.len(),
        input.view.last_seq(),
        last_audit,
        t.excerpt,
        input.settings.page_tokens
    ));
    let limit = input.settings.audit_token_limit;
    if limit > 0 {
        out.push_str(&format!(
            "Token limit: this session pauses at {limit} tokens and asks the user before \
             continuing (used so far: {}). Read selectively: start from the signals and \
             hints, open the sessions they cite.\n\n",
            input.tokens_used
        ));
    }

    out.push_str("## Signals\n");
    let sig = signal_lines(input.signals);
    if sig.is_empty() {
        out.push_str("- (none)\n");
    }
    push_budgeted(&mut out, &sig, max * 30 / 100, est);
    out.push('\n');

    out.push_str("## Hints\n");
    let hl = hint_lines(input.hints);
    if hl.is_empty() {
        out.push_str("- (none)\n");
    }
    push_budgeted(&mut out, &hl, max * 8 / 100, est);
    out.push('\n');

    out.push_str("## Sessions (newest first)\n");
    let sl = session_lines(input.view, last_audit);
    if sl.is_empty() {
        out.push_str("- (none)\n");
    }
    push_budgeted(&mut out, &sl, max * 8 / 100, est);
    out.push('\n');

    out.push_str("## Current instructions\n");
    push_budgeted(&mut out, &inventory_lines(input), max * 18 / 100, est);
    out.push('\n');

    out.push_str("## Pending proposals (do not duplicate)\n");
    let pl = pending_lines(input.proposals);
    if pl.is_empty() {
        out.push_str("- (none)\n");
    }
    push_budgeted(&mut out, &pl, max * 6 / 100, est);
    out.push('\n');

    out.push_str("## Rejected proposals (only with new evidence)\n");
    let rl = rejected_lines(input.proposals, input.state);
    if rl.is_empty() {
        out.push_str("- (none)\n");
    }
    push_budgeted(&mut out, &rl, max * 8 / 100, est);
    out.push('\n');

    out.push_str(&format!(
        "## Proposal format\nSubmit one `ProposalDraft` per call to `{}`.\n\
         - target: `{{\"kind\": \"guideline\" | \"skill\" | \"check\", \"name\": ...}}`, \
         `{{\"kind\": \"manual_guide\"}}` or `{{\"kind\": \"working_agreement\"}}`. \
         Guideline names are file stems, skill names folder names, check names file \
         names with extension.\n\
         - action: `add`, `edit` or `remove`.\n\
         - content: `{{\"type\": \"full\", \"text\": ...}}` (the whole new file; checks \
         always), `{{\"type\": \"patch\", \"edits\": [{{\"old\", \"new\"}}]}}` (each `old` \
         occurs exactly once in the current file), `{{\"type\": \"none\"}}` (remove), or \
         `{{\"type\": \"agreement\", \"rules\": [...]}}` (working agreement).\n\
         - A check may add its `checks.toml` entry as a file named `checks.toml` holding \
         one `[[check]]` table; a skill may add further files in its folder.\n\
         - evidence: `{{\"source\": \"event\", \"session_id\", \"seq\"}}`, \
         `{{\"source\": \"session\", \"session_id\"}}`, `{{\"source\": \"file\", \"path\", \
         \"line\"}}`, `{{\"source\": \"check\", \"check\"}}`, each with a short `note`.\n\n\
         Examples:\n",
        t.submit
    ));
    out.push_str(&draft_examples());
    redacted(&out)
}

// ---------------------------------------------------------------------------
// event-log excerpts

/// Which events a page shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcerptFilter {
    /// Only these sessions (events without a session are shown when their changeset
    /// belongs to one of them). Empty: all sessions that are not excluded.
    #[serde(default)]
    pub sessions: Vec<SessionId>,
    /// Only these event kinds (the `type` tags, e.g. `user_message`). Empty: all.
    #[serde(default)]
    pub kinds: Vec<String>,
    /// Stop after this seq.
    #[serde(default)]
    pub until_seq: Option<i64>,
}

/// One page of the event log.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcerptPage {
    pub text: String,
    #[serde(default)]
    pub first_seq: Option<i64>,
    #[serde(default)]
    pub last_seq: Option<i64>,
    /// Pass as `cursor` for the next page; `None` at the end.
    #[serde(default)]
    pub next_cursor: Option<i64>,
    /// Events shown.
    pub events: u32,
    /// Events passed over (thinking).
    #[serde(default)]
    pub skipped: u32,
    pub est_tokens: u64,
}

fn tool_call_details(name: &str, input: &serde_json::Value, ws: Option<&str>) -> String {
    if SHELL_TOOLS.contains(&name) {
        if let Some(c) = command_of_input(input) {
            return format!("{name}: {}", clip(&c, 300));
        }
    }
    if let Some(s) = skills::invoked_skill(name, input) {
        return format!("Skill: {s}");
    }
    let path = tool_path(input).map(|p| rel_to_workspace(p, ws).unwrap_or_else(|| p.to_string()));
    let pattern = input.get("pattern").and_then(|v| v.as_str());
    match (path, pattern) {
        (Some(p), Some(pat)) => format!("{name} {} in {}", clip(pat, 80), clip(&p, 160)),
        (Some(p), None) => {
            if EDIT_TOOLS.contains(&name) {
                format!("{name} {} (edit)", clip(&p, 200))
            } else {
                format!("{name} {}", clip(&p, 200))
            }
        }
        (None, Some(pat)) => format!("{name} {}", clip(pat, 120)),
        (None, None) => {
            let j = serde_json::to_string(input).unwrap_or_default();
            if j == "{}" || j == "null" {
                name.to_string()
            } else {
                format!("{name} {}", clip(&j, 160))
            }
        }
    }
}

/// One excerpt line for an event, or `None` for events a page passes over
/// (thinking). Redacted; clipped per kind. `tool_names` maps tool-use ids to tool
/// names (for results); `ws` is the session's workspace (paths are shown relative).
pub fn excerpt_line(
    e: &Event,
    session: Option<&SessionId>,
    tool_names: &BTreeMap<&str, &str>,
    ws: Option<&str>,
) -> Option<String> {
    let kind = e.data.kind();
    let details: String = match &e.data {
        EventData::Thinking { .. } => return None,
        EventData::SessionStarted {
            backend,
            preset,
            model,
            card_id,
            ..
        } => {
            let mut s = format!("{backend}, {}", preset.as_str());
            if let Some(m) = model {
                s.push_str(&format!(", model {m}"));
            }
            if let Some(c) = card_id {
                s.push_str(&format!(", card {c}"));
            }
            s
        }
        EventData::SessionStateChanged { from, to, reason } => {
            let mut s = format!("{from:?} -> {to:?}");
            if let Some(r) = reason {
                s.push_str(&format!(" ({})", clip(r, 120)));
            }
            s
        }
        EventData::BackendStarted { resumed, .. } => {
            if *resumed { "resumed".into() } else { "started".into() }
        }
        EventData::BackendExited { code, error } => {
            let mut s = format!("code {}", code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()));
            if let Some(er) = error {
                s.push_str(&format!(", {}", clip(er, 160)));
            }
            s
        }
        EventData::BackendInit {
            model,
            tools,
            mcp_servers,
            ..
        } => {
            let mcp: Vec<&str> = mcp_servers.iter().map(|m| m.name.as_str()).collect();
            format!(
                "model {}, {} tools, MCP: {}",
                model.as_deref().unwrap_or("?"),
                tools.len(),
                if mcp.is_empty() { "none".to_string() } else { mcp.join(", ") }
            )
        }
        EventData::UserMessage { text, origin, .. } => {
            format!("({}) {}", format!("{origin:?}").to_ascii_lowercase(), clip(text, 600))
        }
        EventData::AssistantText {
            text,
            parent_tool_use_id,
        } => {
            let sub = if parent_tool_use_id.is_some() { "(subagent) " } else { "" };
            format!("{sub}{}", clip(text, 400))
        }
        EventData::ToolCall {
            name,
            input,
            parent_tool_use_id,
            ..
        } => {
            let sub = if parent_tool_use_id.is_some() { "(subagent) " } else { "" };
            format!("{sub}{}", tool_call_details(name, input, ws))
        }
        EventData::ToolResult {
            tool_use_id,
            content,
            is_error,
            permission,
            ..
        } => {
            let name = tool_names.get(tool_use_id.as_str()).copied().unwrap_or("tool");
            let mut s = if *is_error {
                let first = content.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
                format!("{name} error: {}", clip(first, 160))
            } else {
                format!("{name} ok ({} lines)", content.lines().count())
            };
            if let Some(p) = permission {
                s.push_str(&format!(" [{}]", clip(p, 40)));
            }
            s
        }
        EventData::TaskStarted {
            description,
            background,
            ..
        } => format!(
            "{}{}",
            if *background { "(background) " } else { "" },
            clip(description, 200)
        ),
        EventData::TaskFinished { status, summary, .. } => match summary {
            Some(s) => format!("{status}: {}", clip(s, 200)),
            None => status.clone(),
        },
        EventData::TurnEnded {
            outcome,
            usage,
            denials,
            error,
            ..
        } => {
            let mut s = format!(
                "{} (in {} / cache write {} / out {} tokens)",
                format!("{outcome:?}").to_ascii_lowercase(),
                usage.input_tokens,
                usage.cache_creation_tokens,
                usage.output_tokens
            );
            if *denials > 0 {
                s.push_str(&format!(", {denials} denial(s)"));
            }
            if let Some(er) = error {
                s.push_str(&format!(", error: {}", clip(er, 160)));
            }
            s
        }
        EventData::RateLimit { status, .. } => status.clone(),
        EventData::PermissionRequested {
            tool_name, summary, ..
        } => format!("{tool_name}: {}", clip(summary, 240)),
        EventData::PermissionDecided {
            tool_name,
            summary,
            decision,
            ..
        } => {
            let verb = match decision.behavior {
                Behavior::Allow => "allowed",
                Behavior::Deny => "denied",
            };
            let mut s = format!(
                "{verb} by {} {tool_name}: {}",
                format!("{:?}", decision.decided_by).to_ascii_lowercase(),
                clip(summary, 200)
            );
            if let Some(m) = decision.message.as_deref().filter(|m| !m.trim().is_empty()) {
                s.push_str(&format!(" - \"{}\"", clip(m, 200)));
            }
            s
        }
        EventData::ChangesetUpdated {
            changeset_id,
            state,
            revision,
            stats,
            ..
        } => format!(
            "{changeset_id} r{revision} {state:?}, {} file(s) +{} -{}",
            stats.files, stats.additions, stats.deletions
        ),
        EventData::ReviewRecorded {
            changeset_id,
            review,
        } => {
            let mut s = format!(
                "{changeset_id} r{} {}",
                review.revision,
                format!("{:?}", review.outcome).to_ascii_lowercase()
            );
            if let Some(sm) = review.summary.as_deref().filter(|x| !x.trim().is_empty()) {
                s.push_str(&format!(": \"{}\"", clip(sm, 200)));
            }
            for c in review.comments.iter().take(5) {
                let at = c.line.map(|l| format!(":{l}")).unwrap_or_default();
                s.push_str(&format!("\n    {}{at}: \"{}\"", c.path, clip(&c.body, 200)));
            }
            if review.comments.len() > 5 {
                s.push_str(&format!("\n    +{} more comment(s)", review.comments.len() - 5));
            }
            s
        }
        EventData::CardCreated { card_id, title } => format!("{card_id} \"{}\"", clip(title, 120)),
        EventData::CardMoved {
            card_id, from, to, ..
        } => format!("{card_id} {from:?} -> {to:?}"),
        EventData::HandedBack { summary, .. } => clip(summary, 400),
        EventData::AgreementChanged { preset } => preset.as_str().to_string(),
        EventData::Error { message } => clip(message, 240),
        EventData::ToolUsage {
            op,
            tool,
            source,
            est_input_tokens,
            est_output_tokens,
            is_error,
            ..
        } => format!(
            "{op:?} {tool} ({source}), ~{} tokens{}",
            u64::from(*est_input_tokens) + u64::from(*est_output_tokens),
            if *is_error { ", error" } else { "" }
        ),
        _ => String::new(),
    };
    let sid = session
        .map(|s| format!(" [{s}]"))
        .unwrap_or_default();
    let line = if details.is_empty() {
        format!("#{}{sid} {kind}", e.seq)
    } else {
        format!("#{}{sid} {kind}: {details}", e.seq)
    };
    Some(redacted(&line))
}

/// A page of the event log after `cursor` (exclusive): events of sessions that are
/// not excluded (and events without a session), filtered, one line each, up to
/// `page_tokens` (at least one event per page).
pub fn excerpt_page(
    view: &LogView<'_>,
    cursor: i64,
    filter: &ExcerptFilter,
    page_tokens: u64,
    est: &dyn TokenEstimator,
) -> ExcerptPage {
    let wanted: BTreeSet<&SessionId> = filter.sessions.iter().collect();
    let kinds: BTreeSet<&str> = filter.kinds.iter().map(String::as_str).collect();
    let mut tool_names: BTreeMap<&str, &str> = BTreeMap::new();
    for e in &view.events {
        if let EventData::ToolCall {
            tool_use_id, name, ..
        } = &e.data
        {
            tool_names.insert(tool_use_id.as_str(), name.as_str());
        }
    }
    let start = view.events.partition_point(|e| e.seq <= cursor);
    let mut page = ExcerptPage::default();
    let mut used = 0u64;
    for e in &view.events[start..] {
        if filter.until_seq.is_some_and(|u| e.seq > u) {
            break;
        }
        let sid = view.session_of(e);
        let visible = match &sid {
            Some(s) => view.session(s).is_some() && (wanted.is_empty() || wanted.contains(s)),
            None => wanted.is_empty(),
        };
        if !visible || (!kinds.is_empty() && !kinds.contains(e.data.kind())) {
            continue;
        }
        let ws = sid
            .as_ref()
            .and_then(|s| view.session(s))
            .and_then(|s| s.workspace.as_deref());
        let Some(line) = excerpt_line(e, sid.as_ref(), &tool_names, ws) else {
            page.skipped += 1;
            continue;
        };
        let t = est.estimate(&line) + 1;
        if page.events > 0 && used + t > page_tokens {
            page.next_cursor = page.last_seq;
            break;
        }
        used += t;
        page.text.push_str(&line);
        page.text.push('\n');
        page.events += 1;
        page.first_seq.get_or_insert(e.seq);
        page.last_seq = Some(e.seq);
    }
    // a page that ended because only skipped events followed still reports the end
    if page.events == 0 {
        page.text.push_str("(no more events)\n");
    }
    page.est_tokens = est.estimate(&page.text);
    page
}

// ---------------------------------------------------------------------------
// token gate

/// Tokens an audit (or init) session has used: per `turn_ended`, input plus cache
/// writes plus output. Cache reads are not counted (re-reading the cached context
/// is cheap and would make the limit trip on a long session that adds little).
pub fn audit_tokens_used(events: &[Event], session: &SessionId) -> u64 {
    events
        .iter()
        .filter(|e| e.session_id.as_ref() == Some(session))
        .map(|e| match &e.data {
            EventData::TurnEnded { usage, .. } => usage
                .input_tokens
                .saturating_add(usage.cache_creation_tokens)
                .saturating_add(usage.output_tokens),
            _ => 0,
        })
        .fold(0u64, u64::saturating_add)
}

/// Pause when `used >= limit`; a limit of 0 never pauses.
pub fn token_gate(used: u64, limit: u64) -> TokenGateStatus {
    TokenGateStatus {
        used_tokens: used,
        limit_tokens: limit,
        pause: limit > 0 && used >= limit,
    }
}

/// [`token_gate`] for a session with the project's `audit_token_limit`.
pub fn session_token_gate(events: &[Event], session: &SessionId, settings: &AuditSettings) -> TokenGateStatus {
    token_gate(audit_tokens_used(events, session), settings.audit_token_limit)
}

/// The next limit after the user chose to continue: one more `audit_token_limit`
/// above what is used now.
pub fn extended_limit(status: &TokenGateStatus, settings: &AuditSettings) -> u64 {
    status
        .used_tokens
        .max(status.limit_tokens)
        .saturating_add(settings.audit_token_limit)
}

// ---------------------------------------------------------------------------
// reference repositories

/// A repository to learn from (read-only). `label` names it in citations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceRepo {
    pub label: String,
    pub root: PathBuf,
}

/// Fixed instruction files looked for in a reference repository.
pub const REFERENCE_FILES: &[&str] = &[
    "CLAUDE.md",
    "AGENTS.md",
    "GEMINI.md",
    ".cursorrules",
    ".windsurfrules",
    ".github/copilot-instructions.md",
    "CONTRIBUTING.md",
    "README.md",
    ".driver/manual.md",
    ".driver/checks/checks.toml",
];

/// Folders scanned: (folder, file pattern). `*/SKILL.md` means one level of
/// sub-folders, each with that file.
const REFERENCE_DIRS: &[(&str, &str)] = &[
    (".claude/skills", "*/SKILL.md"),
    (".driver/skills", "*/SKILL.md"),
    (".claude/commands", "*.md"),
    (".driver/guidelines", "*.md"),
    (".driver/checks", "*.check"),
    (".cursor/rules", "*.mdc"),
    (".github/instructions", "*.md"),
];

/// Bytes read per reference file (the rest is cut off and marked).
pub const MAX_REFERENCE_FILE_BYTES: u64 = 256 * 1024;
/// Files collected per reference repository.
pub const MAX_REFERENCE_FILES: usize = 100;
/// Lines of README.md included (it is long and mostly not instructions).
const README_LINES: usize = 200;

/// One collected file (text LF, redacted line by line, so line numbers hold).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReferenceDoc {
    pub repo: String,
    /// Repository-relative, `/` separators.
    pub path: String,
    pub text: String,
    /// Lines in `text`.
    pub lines: u32,
    /// Size on disk.
    pub bytes: u64,
    /// Only the start of the file was read.
    pub truncated: bool,
}

/// A label is one plain path component (it appears in `[ref: label/path]`).
pub fn validate_reference_label(label: &str) -> Result<(), String> {
    fsutil::validate_component(label).map_err(|e| format!("reference label: {e}"))
}

fn rel_parts(rel: &str) -> Vec<String> {
    rel.split('/').map(str::to_string).collect()
}

/// A regular file below `root`, reached without links.
fn plain_file(root: &Path, rel: &str) -> Result<(PathBuf, u64), String> {
    let parts = rel_parts(rel);
    fsutil::ensure_no_links(root, &parts)?;
    let full = fsutil::join_parts(root, &parts);
    let meta = std::fs::symlink_metadata(&full).map_err(|_| format!("{rel} does not exist"))?;
    if fsutil::is_link(&meta) || !meta.is_file() {
        return Err(format!("{rel} is not a regular file"));
    }
    Ok((full, meta.len()))
}

fn plain_dir_entries(root: &Path, rel_dir: &str) -> Vec<(String, bool)> {
    let parts = rel_parts(rel_dir);
    if fsutil::ensure_no_links(root, &parts).is_err() {
        return Vec::new();
    }
    let Ok(rd) = std::fs::read_dir(fsutil::join_parts(root, &parts)) else {
        return Vec::new();
    };
    let mut out: Vec<(String, bool)> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let meta = std::fs::symlink_metadata(e.path()).ok()?;
            if fsutil::is_link(&meta) {
                return None;
            }
            let name = e.file_name().to_str()?.to_string();
            Some((name, meta.is_dir()))
        })
        .collect();
    out.sort();
    out
}

/// Repository-relative paths of the instruction files in a reference repository.
pub fn list_reference_files(root: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for f in REFERENCE_FILES {
        if plain_file(root, f).is_ok() {
            out.push((*f).to_string());
        }
    }
    for (dir, pattern) in REFERENCE_DIRS {
        for (name, is_dir) in plain_dir_entries(root, dir) {
            if let Some(inner) = pattern.strip_prefix("*/") {
                if is_dir {
                    let rel = format!("{dir}/{name}/{inner}");
                    if plain_file(root, &rel).is_ok() {
                        out.push(rel);
                    }
                }
            } else if !is_dir {
                let ok = match pattern.strip_prefix("*.") {
                    Some("check") => {
                        Interpreter::for_file(&name).is_some() && name != "checks.toml"
                    }
                    Some(ext) => name
                        .rsplit_once('.')
                        .is_some_and(|(_, e)| e.eq_ignore_ascii_case(ext)),
                    None => false,
                };
                if ok {
                    out.push(format!("{dir}/{name}"));
                }
            }
        }
    }
    out.dedup();
    out.truncate(MAX_REFERENCE_FILES);
    out
}

/// Redact so that line numbers stay valid: the whole text when that keeps the line
/// count, else line by line.
fn redact_keep_lines(text: &str) -> String {
    let whole = redacted(text);
    if whole.lines().count() == text.lines().count() {
        return whole;
    }
    text.lines().map(redacted).collect::<Vec<_>>().join("\n")
}

fn read_reference(root: &Path, rel: &str, max_lines: Option<usize>) -> Result<(String, u64, bool), String> {
    let (full, size) = plain_file(root, rel)?;
    let f = std::fs::File::open(&full).map_err(|e| format!("{rel}: {e}"))?;
    let mut buf = Vec::new();
    f.take(MAX_REFERENCE_FILE_BYTES)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{rel}: {e}"))?;
    let mut truncated = size > MAX_REFERENCE_FILE_BYTES;
    if buf.contains(&0) {
        return Err(format!("{rel} is not a text file"));
    }
    let mut text = String::from_utf8_lossy(&buf).replace("\r\n", "\n");
    if truncated {
        // drop the partial last line
        if let Some(i) = text.rfind('\n') {
            text.truncate(i + 1);
        }
    }
    if let Some(n) = max_lines {
        if text.lines().count() > n {
            text = text.lines().take(n).collect::<Vec<_>>().join("\n");
            text.push('\n');
            truncated = true;
        }
    }
    Ok((redact_keep_lines(&text), size, truncated))
}

/// Read the instruction files of a reference repository (read-only; links are never
/// followed). Returns the documents and problems.
pub fn collect_reference_docs(repo: &ReferenceRepo) -> (Vec<ReferenceDoc>, Vec<String>) {
    let mut problems = Vec::new();
    if let Err(e) = validate_reference_label(&repo.label) {
        return (Vec::new(), vec![e]);
    }
    match std::fs::symlink_metadata(&repo.root) {
        Ok(m) if m.is_dir() || fsutil::is_link(&m) => {}
        _ => {
            return (
                Vec::new(),
                vec![format!("{}: {} is not a folder", repo.label, repo.root.display())],
            )
        }
    }
    let mut docs = Vec::new();
    for rel in list_reference_files(&repo.root) {
        let max_lines = (rel == "README.md").then_some(README_LINES);
        match read_reference(&repo.root, &rel, max_lines) {
            Ok((text, bytes, truncated)) => docs.push(ReferenceDoc {
                repo: repo.label.clone(),
                lines: text.lines().count() as u32,
                path: rel,
                text,
                bytes,
                truncated,
            }),
            Err(e) => problems.push(format!("{}: {e}", repo.label)),
        }
    }
    (docs, problems)
}

fn numbered(text: &str, first_line: u32) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    for (i, l) in text.lines().enumerate() {
        out.push_str(&format!("{:>4}| {l}\n", first_line as usize + i));
    }
    out
}

/// What [`reference_brief`] produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReferenceBrief {
    pub text: String,
    /// `label/path` of the files included in full (or up to their cut).
    pub included: Vec<String>,
    /// `label/path` of files left out for the budget (read them with
    /// [`reference_page`]).
    pub omitted: Vec<String>,
    pub problems: Vec<String>,
}

/// The extraction brief: the task and its citation rules, the project's current
/// instructions (names only), then the reference files with line numbers until the
/// budget is used; the rest is listed for paging.
pub fn reference_brief(
    repos: &[ReferenceRepo],
    project: Option<&InstructionSet>,
    max_tokens: u64,
    page_tool: &str,
    submit_tool: &str,
    est: &dyn TokenEstimator,
) -> ReferenceBrief {
    let mut text = String::new();
    let labels: Vec<&str> = repos.iter().map(|r| r.label.as_str()).collect();
    text.push_str(&format!(
        "# Learn from reference repositories: {}\n\n",
        labels.join(", ")
    ));
    text.push_str(&format!(
        "Read how these repositories instruct their agents and propose what would help \
         this project: guidelines, skills, checks or the manual guide. Adapt to this \
         project; do not copy what does not fit.\n\n## Rules\n\
         1. Do not edit or create files; submit proposals with `{submit_tool}`.\n\
         2. Cite every borrowed rule: in the rationale as `[ref: <label>/<path>:<line>]` \
         (a range `:<from>-<to>` is fine) and as evidence \
         `{{\"source\": \"reference_file\", \"repo\": \"<label>\", \"path\": \"<path>\", \
         \"line\": <n>}}`. Every proposal needs at least one `reference_file` evidence \
         item; citations are checked against the files and a proposal with a citation \
         that does not resolve is refused.\n\
         3. A check is a script that runs with the user's rights once accepted: give the \
         complete script.\n\
         4. Line numbers below are the files' own. Read files that are not included with \
         `{page_tool}` (arguments `repo`, `path`, `start_line`).\n\n"
    ));
    if let Some(set) = project {
        text.push_str("## This project's instructions\n");
        let refs = set.refs();
        if refs.is_empty() {
            text.push_str("- (none)\n");
        }
        for r in refs.iter().take(200) {
            text.push_str(&format!(
                "- {} {}\n",
                format!("{:?}", r.kind).to_ascii_lowercase(),
                r.name
            ));
        }
        text.push('\n');
    }
    let mut included = Vec::new();
    let mut omitted = Vec::new();
    let mut problems = Vec::new();
    let mut seen_labels = BTreeSet::new();
    for repo in repos {
        if !seen_labels.insert(repo.label.as_str()) {
            problems.push(format!("label {} is used twice", repo.label));
            continue;
        }
        let (docs, p) = collect_reference_docs(repo);
        problems.extend(p);
        text.push_str(&format!("## Repository {}\n", repo.label));
        if docs.is_empty() {
            text.push_str("(no instruction files found)\n\n");
        }
        for d in docs {
            let id = format!("{}/{}", d.repo, d.path);
            let mut block = format!("### [ref: {id}] ({} lines", d.lines);
            if d.truncated {
                block.push_str(", cut off");
            }
            block.push_str(")\n```\n");
            block.push_str(&numbered(&d.text, 1));
            block.push_str("```\n");
            if est.estimate(&text) + est.estimate(&block) > max_tokens {
                omitted.push(id);
            } else {
                text.push_str(&block);
                included.push(id);
            }
        }
        text.push('\n');
    }
    if !omitted.is_empty() {
        text.push_str("## Not included (budget); read with the paging tool\n");
        for o in &omitted {
            text.push_str(&format!("- {o}\n"));
        }
    }
    ReferenceBrief {
        text,
        included,
        omitted,
        problems,
    }
}

/// A page of one reference file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferencePage {
    pub text: String,
    pub first_line: u32,
    pub last_line: u32,
    /// `start_line` of the next page; `None` at the end.
    #[serde(default)]
    pub next_line: Option<u32>,
    pub total_lines: u32,
}

fn find_repo<'r>(repos: &'r [ReferenceRepo], label: &str) -> Result<&'r ReferenceRepo, String> {
    repos
        .iter()
        .find(|r| r.label == label)
        .ok_or_else(|| format!("no reference repository is labelled {label:?}"))
}

/// Lines `start_line..` of a reference file, numbered, redacted, up to `max_tokens`.
/// The path must be repository-relative without `..` and reached without links; any
/// text file of the repository can be read (not only instruction files).
pub fn reference_page(
    repos: &[ReferenceRepo],
    label: &str,
    path: &str,
    start_line: u32,
    max_tokens: u64,
    est: &dyn TokenEstimator,
) -> Result<ReferencePage, String> {
    let repo = find_repo(repos, label)?;
    let rel = check_lax_rel_path(path)?;
    let (text, _, _) = read_reference(&repo.root, &rel, None)?;
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len() as u32;
    let first = start_line.max(1);
    let mut out = String::new();
    let mut last = first.saturating_sub(1);
    let mut used = 0u64;
    for (i, l) in lines.iter().enumerate().skip(first as usize - 1) {
        let n = i as u32 + 1;
        let row = format!("{n:>4}| {l}\n");
        let t = est.estimate(&row);
        if n > first && used + t > max_tokens {
            break;
        }
        used += t;
        out.push_str(&row);
        last = n;
    }
    Ok(ReferencePage {
        text: out,
        first_line: first,
        last_line: last,
        next_line: (last < total).then_some(last + 1),
        total_lines: total,
    })
}

/// Lines in a file (streamed; a last line without a newline counts).
fn count_lines(path: &Path) -> Result<u64, String> {
    let f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut r = BufReader::with_capacity(64 * 1024, f);
    let mut n = 0u64;
    let mut last_newline = true;
    loop {
        let buf = r.fill_buf().map_err(|e| e.to_string())?;
        if buf.is_empty() {
            break;
        }
        n += buf.iter().filter(|b| **b == b'\n').count() as u64;
        last_newline = buf.last() == Some(&b'\n');
        let len = buf.len();
        r.consume(len);
    }
    if !last_newline {
        n += 1;
    }
    Ok(n)
}

/// A citation of a reference file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Citation {
    pub repo: String,
    pub path: String,
    pub line: Option<u32>,
    /// Last line of a range (`:10-20`).
    pub end_line: Option<u32>,
}

/// Does a citation resolve: known label, safe path, a regular file reached without
/// links, lines within the file?
pub fn check_citation(repos: &[ReferenceRepo], c: &Citation) -> Result<(), String> {
    let repo = find_repo(repos, &c.repo)?;
    let rel = check_lax_rel_path(&c.path)?;
    let (full, _) = plain_file(&repo.root, &rel).map_err(|e| format!("{}: {e}", c.repo))?;
    if let Some(l) = c.line {
        if l == 0 {
            return Err(format!("{}/{rel}: line numbers start at 1", c.repo));
        }
        let end = c.end_line.unwrap_or(l);
        if end < l {
            return Err(format!("{}/{rel}: the range {l}-{end} is reversed", c.repo));
        }
        let n = count_lines(&full)?;
        if u64::from(end) > n {
            return Err(format!("{}/{rel} has {n} lines, not {end}", c.repo));
        }
    }
    Ok(())
}

/// `[ref: label/path]`, `[ref: label/path:12]` and `[ref: label/path:12-20]` markers
/// in a text. Malformed markers are returned as errors.
pub fn inline_citations(text: &str) -> (Vec<Citation>, Vec<String>) {
    let mut out = Vec::new();
    let mut errs = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("[ref:") {
        let after = &rest[i + 5..];
        let Some(end) = after.find(']') else {
            errs.push("a [ref: …] citation is not closed".into());
            break;
        };
        let inner = after[..end].trim();
        rest = &after[end + 1..];
        let Some((repo, tail)) = inner.split_once('/') else {
            errs.push(format!("citation [ref: {inner}] needs label/path"));
            continue;
        };
        // a ':' in a repository path is never valid, so whatever follows the last one
        // must be a line or a range
        let (path, line, end_line) = match tail.rsplit_once(':') {
            Some((p, l)) => {
                let l = l.trim();
                let (a, b) = match l.split_once('-') {
                    Some((a, b)) => (a.trim().parse::<u32>().ok(), Some(b.trim().parse::<u32>().ok())),
                    None => (l.parse::<u32>().ok(), None),
                };
                match (a, b) {
                    (Some(a), None) => (p, Some(a), None),
                    (Some(a), Some(Some(b))) => (p, Some(a), Some(b)),
                    _ => {
                        errs.push(format!("citation [ref: {inner}] has a bad line number"));
                        continue;
                    }
                }
            }
            None => (tail, None, None),
        };
        out.push(Citation {
            repo: repo.trim().to_string(),
            path: path.trim().to_string(),
            line,
            end_line,
        });
    }
    (out, errs)
}

/// Evidence check for extraction proposals: `reference_file` evidence must resolve
/// ([`check_citation`]); `file` evidence must exist in the project (when a project
/// root is given); log and CLI evidence is refused.
pub fn reference_evidence_checker<'a>(
    repos: &'a [ReferenceRepo],
    project_root: Option<&'a Path>,
) -> impl Fn(&Evidence) -> Result<(), String> + 'a {
    move |ev: &Evidence| match &ev.source {
        EvidenceSource::ReferenceFile { repo, path, line } => check_citation(
            repos,
            &Citation {
                repo: repo.clone(),
                path: path.clone(),
                line: *line,
                end_line: None,
            },
        ),
        EvidenceSource::File { path, line } => match project_root {
            Some(root) => proposals::file_evidence_ok(root, path, *line),
            None => Err("project files cannot be cited here".into()),
        },
        _ => Err("extraction proposals cite reference files (and project files)".into()),
    }
}

fn draft_texts(d: &ProposalDraft) -> Vec<&str> {
    let mut v = vec![d.title.as_str(), d.rationale.as_str()];
    match &d.content {
        ProposalContent::Full { text, files } => {
            v.push(text);
            v.extend(files.iter().map(|f| f.text.as_str()));
        }
        ProposalContent::Patch { edits } => v.extend(edits.iter().map(|e| e.new.as_str())),
        ProposalContent::Agreement { instruction, .. } => v.extend(instruction.as_deref()),
        _ => {}
    }
    v.extend(d.evidence.iter().map(|e| e.note.as_str()));
    v
}

/// Citation rules of an extraction draft: at least one `reference_file` evidence
/// item, and every inline `[ref: …]` in its title, rationale, content and notes
/// resolves. Returns the problems (empty: fine).
pub fn validate_reference_draft(d: &ProposalDraft, repos: &[ReferenceRepo]) -> Vec<String> {
    let mut errs = Vec::new();
    if !d
        .evidence
        .iter()
        .any(|e| matches!(e.source, EvidenceSource::ReferenceFile { .. }))
    {
        errs.push("cite at least one reference file as evidence (source reference_file)".into());
    }
    let mut seen = BTreeSet::new();
    for t in draft_texts(d) {
        let (cites, bad) = inline_citations(t);
        errs.extend(bad);
        for c in cites {
            let key = format!("{}/{}:{:?}-{:?}", c.repo, c.path, c.line, c.end_line);
            if !seen.insert(key) {
                continue;
            }
            if let Err(e) = check_citation(repos, &c) {
                errs.push(format!("citation [ref: {}/{}]: {e}", c.repo, c.path));
            }
        }
    }
    errs
}

/// Validate an extraction draft ([`validate_reference_draft`] plus the usual
/// proposal validation with [`reference_evidence_checker`]) into a pending proposal
/// with origin `reference_repos`.
pub fn new_reference_proposal(
    draft: ProposalDraft,
    repos: &[ReferenceRepo],
    project_root: &Path,
    session_id: Option<SessionId>,
    now: &str,
) -> Result<Proposal, Vec<String>> {
    let mut errs = validate_reference_draft(&draft, repos);
    let checker = reference_evidence_checker(repos, Some(project_root));
    let ctx = ValidateContext::new(project_root).with_evidence_check(&checker);
    let origin = ProposalOrigin::ReferenceRepos {
        repos: repos.iter().map(|r| r.label.clone()).collect(),
        session_id,
    };
    match proposals::new_proposal(draft, origin, &ctx, now) {
        Ok(p) if errs.is_empty() => Ok(p),
        Ok(_) => Err(errs),
        Err(e) => {
            for m in e {
                if !errs.contains(&m) {
                    errs.push(m);
                }
            }
            Err(errs)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::testutil::Log;
    use crate::text::CharEstimator;
    use driver_proto::audit::{SignalDetail, SignalKind};
    use serde_json::json;

    fn est() -> &'static dyn TokenEstimator {
        &CharEstimator
    }

    fn signal(i: usize, summary: &str) -> Signal {
        Signal {
            id: format!("sig{i}"),
            kind: SignalKind::Correction,
            summary: summary.into(),
            detail: SignalDetail::Correction {
                correction: driver_proto::audit::CorrectionKind::ChangesRequested,
                path: None,
                tool: None,
                text: None,
            },
            evidence: (0..8)
                .map(|k| Evidence {
                    source: EvidenceSource::Event {
                        session_id: Some(SessionId::from("s1")),
                        seq: (i * 10 + k) as i64,
                    },
                    note: format!("note {k}"),
                })
                .collect(),
            sessions: vec![SessionId::from("s1")],
            paths: vec!["src/a.rs".into()],
        }
    }

    fn json_blocks(s: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = s;
        while let Some(i) = rest.find("```json\n") {
            let after = &rest[i + 8..];
            let end = after.find("\n```").unwrap();
            out.push(after[..end].to_string());
            rest = &after[end..];
        }
        out
    }

    #[test]
    fn brief_sections_format_and_bounds() {
        let mut log = Log::new();
        log.start("s1", "C:/w/s1");
        log.user("s1", "Please always run cargo fmt before you finish");
        log.start("s2", "C:/w/s2");
        log.user("s2", "my key is ghp_abcdefghijklmnopqrstuvwxyz0123456789 ok");
        let extras = crate::input::Extras::default();
        let view = LogView::new(&log.events, &extras.excluded_sessions);
        let settings = AuditSettings::default();
        let mut signals: Vec<Signal> = (0..400)
            .map(|i| signal(i, &format!("Review requested changes on src/a.rs ({i})")))
            .collect();
        signals[0].summary = "token sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789 leaked".into();
        let state = AuditState::default();
        let input = BriefInput {
            project_name: "demo",
            view: &view,
            settings: &settings,
            signals: &signals,
            hints: &[],
            instructions: &InstructionSet::default(),
            skills: &[],
            proposals: &[],
            state: &state,
            tokens_used: 0,
            tools: BriefTools::default(),
            max_tokens: DEFAULT_BRIEF_TOKENS,
            estimator: est(),
        };
        let b = audit_brief(&input);
        for h in [
            "## Rules",
            "## Signals",
            "## Hints",
            "## Sessions",
            "## Current instructions",
            "## Pending proposals",
            "## Rejected proposals",
            "## Proposal format",
            "audit.propose",
            "audit.excerpt",
            "150000 tokens",
            "Manual guide: missing",
        ] {
            assert!(b.contains(h), "missing {h}");
        }
        assert!(b.contains("more\n"), "the signal list is cut");
        assert!(!b.contains("ghp_abcdefghijkl"), "prompt secret redacted");
        assert!(!b.contains("sk-ant-api03"), "signal secret redacted");
        let t = CharEstimator.estimate(&b);
        assert!(t <= DEFAULT_BRIEF_TOKENS + 500, "brief has {t} tokens");
        // the examples are valid drafts
        let blocks = json_blocks(&b);
        assert_eq!(blocks.len(), 3);
        for j in blocks {
            let d: ProposalDraft = serde_json::from_str(&j).unwrap();
            assert!(!d.evidence.is_empty());
        }
    }

    #[test]
    fn brief_lists_pending_and_rejected() {
        let mut log = Log::new();
        log.start("s1", "C:/w");
        let view = LogView::new(&log.events, &BTreeSet::new());
        let settings = AuditSettings::default();
        let mk = |id: &str, state: ProposalState, note: Option<&str>| Proposal {
            id: id.into(),
            created: "2026-11-01T00:00:00Z".into(),
            title: format!("title {id}"),
            rationale: String::new(),
            target: ProposalTarget::Skill { name: "release".into() },
            action: ProposalAction::Remove,
            content: ProposalContent::None,
            evidence: vec![Evidence {
                source: EvidenceSource::Session {
                    session_id: SessionId::from("s1"),
                },
                note: String::new(),
            }],
            cost: Default::default(),
            origin: ProposalOrigin::Automatic { reason: "x".into() },
            state,
            base_hash: None,
            fingerprint: format!("fp-{id}"),
            edited_content: None,
            decided: Some("2026-11-02T00:00:00Z".into()),
            decision_note: note.map(str::to_string),
            applied: None,
        };
        let props = vec![
            mk("p-1", ProposalState::Pending, None),
            mk("p-2", ProposalState::Rejected, Some("we still use it monthly")),
            mk("p-3", ProposalState::Accepted, None),
        ];
        let mut state = AuditState::default();
        state.record_rejection(&props[1], 42);
        let input = BriefInput {
            project_name: "demo",
            view: &view,
            settings: &settings,
            signals: &[],
            hints: &[],
            instructions: &InstructionSet::default(),
            skills: &[],
            proposals: &props,
            state: &state,
            tokens_used: 1234,
            tools: BriefTools::default(),
            max_tokens: DEFAULT_BRIEF_TOKENS,
            estimator: est(),
        };
        let b = audit_brief(&input);
        let pending = b.split("## Pending").nth(1).unwrap().split("## Rejected").next().unwrap();
        assert!(pending.contains("remove skill release \"title p-1\" (p-1)"));
        assert!(!pending.contains("p-2") && !pending.contains("p-3"));
        let rejected = b.split("## Rejected").nth(1).unwrap().split("## Proposal format").next().unwrap();
        assert!(rejected.contains("title p-2"));
        assert!(rejected.contains("we still use it monthly"));
        assert!(rejected.contains("at #42"));
        assert!(b.contains("used so far: 1234"));
    }

    fn sample_log() -> Log {
        let mut log = Log::new();
        log.start("s1", "C:/w/s1");
        log.user("s1", "Fix the bug; my password=hunter2secret99 is in .env");
        log.push(Some("s1"), json!({"type": "thinking", "text": "secret thoughts"}));
        log.bash("s1", "cargo test --workspace");
        log.push(
            Some("s1"),
            json!({"type": "tool_result", "tool_use_id": "t4", "content": "BODY-LINE-1 API_KEY=abcd1234efgh5678\nline2", "is_error": false}),
        );
        log.tool("s1", "t6", "Read", json!({"file_path": "C:/w/s1/src/lib.rs"}));
        log.push(
            Some("s1"),
            json!({"type": "tool_result", "tool_use_id": "t6", "content": "error: no such file\nmore", "is_error": true}),
        );
        log.start("s2", "C:/w/s2");
        log.user("s2", "other session");
        log.turn("s1", "completed", 500);
        for i in 0..200 {
            log.user("s2", &format!("message number {i} with some words to fill the page"));
        }
        log
    }

    #[test]
    fn excerpt_pages_cover_everything_once() {
        let log = sample_log();
        let view = LogView::new(&log.events, &BTreeSet::new());
        let mut cursor = 0;
        let mut seen: Vec<i64> = Vec::new();
        let mut text = String::new();
        let mut pages = 0;
        loop {
            let p = excerpt_page(&view, cursor, &ExcerptFilter::default(), 300, est());
            pages += 1;
            assert!(p.events >= 1);
            assert!(p.est_tokens <= 300 + 50, "page has {} tokens", p.est_tokens);
            for l in p.text.lines().filter(|l| l.starts_with('#')) {
                seen.push(l[1..].split(' ').next().unwrap().parse().unwrap());
            }
            text.push_str(&p.text);
            match p.next_cursor {
                Some(c) => cursor = c,
                None => break,
            }
            assert!(pages < 1000);
        }
        assert!(pages > 3);
        let thinking_seq = 3;
        let expected: Vec<i64> = log.events.iter().map(|e| e.seq).filter(|s| *s != thinking_seq).collect();
        assert_eq!(seen, expected);
        assert!(!text.contains("secret thoughts"));
        assert!(!text.contains("BODY-LINE-1"), "tool result bodies are not shown");
        assert!(!text.contains("hunter2secret99"), "user text redacted");
        assert!(text.contains("#4 [s1] tool_call: Bash: cargo test --workspace"));
        assert!(text.contains("#5 [s1] tool_result: Bash ok (2 lines)"));
        assert!(text.contains("Read src/lib.rs"));
        assert!(text.contains("tool_result: Read error: error: no such file"));
        assert!(text.contains("turn_ended: completed (in 500 / cache write 50 / out 100 tokens)"));
        // the end
        let last = excerpt_page(&view, view.last_seq(), &ExcerptFilter::default(), 300, est());
        assert_eq!(last.events, 0);
        assert_eq!(last.next_cursor, None);
    }

    #[test]
    fn excerpt_filters_and_exclusions() {
        let log = sample_log();
        let mut excluded = BTreeSet::new();
        excluded.insert(SessionId::from("s2"));
        let view = LogView::new(&log.events, &excluded);
        let p = excerpt_page(&view, 0, &ExcerptFilter::default(), 100_000, est());
        assert!(!p.text.contains("[s2]"));
        assert_eq!(p.next_cursor, None);
        let view = LogView::new(&log.events, &BTreeSet::new());
        let f = ExcerptFilter {
            sessions: vec![SessionId::from("s1")],
            kinds: vec!["user_message".into(), "tool_call".into()],
            until_seq: None,
        };
        let p = excerpt_page(&view, 0, &f, 100_000, est());
        assert_eq!(p.events, 3, "{}", p.text);
        assert!(p.text.lines().all(|l| l.contains("[s1]")));
        let f = ExcerptFilter {
            until_seq: Some(4),
            ..Default::default()
        };
        let p = excerpt_page(&view, 0, &f, 100_000, est());
        assert_eq!(p.last_seq, Some(4));
        // a filter round-trips as JSON (tool arguments)
        let j: ExcerptFilter = serde_json::from_value(json!({"sessions": ["s1"]})).unwrap();
        assert_eq!(j.sessions.len(), 1);
    }

    #[test]
    fn token_gate_counts_and_pauses() {
        let mut log = Log::new();
        log.start("a1", "C:/w");
        log.turn("a1", "completed", 1000);
        log.turn("a1", "completed", 2000);
        log.turn("other", "completed", 99999);
        let used = audit_tokens_used(&log.events, &SessionId::from("a1"));
        // input + cache write (50) + output (100) per turn; cache reads (1000) excluded
        assert_eq!(used, 1000 + 150 + 2000 + 150);
        let s = token_gate(used, 3300);
        assert!(s.pause);
        assert!(!token_gate(used, 3301).pause);
        assert!(!token_gate(u64::MAX, 0).pause);
        let settings = AuditSettings::default();
        let g = session_token_gate(&log.events, &SessionId::from("a1"), &settings);
        assert_eq!(g.limit_tokens, 150_000);
        assert!(!g.pause);
        let paused = token_gate(150_200, 150_000);
        assert_eq!(extended_limit(&paused, &settings), 300_200);
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn reference_fixture() -> (tempfile::TempDir, tempfile::TempDir, Vec<ReferenceRepo>) {
        let r = tempfile::tempdir().unwrap();
        write(r.path(), "CLAUDE.md", "# Rules\nUse pnpm.\nAPI_KEY=abcd1234efgh5678ijkl\nRun tests.\n");
        write(r.path(), ".claude/skills/release/SKILL.md", "---\nname: release\ndescription: Cut a release\n---\nSteps.\n");
        write(r.path(), ".driver/checks/no-todo.ps1", "exit 0\n");
        write(r.path(), ".driver/checks/checks.toml", "[[check]]\nfile = \"no-todo.ps1\"\n");
        write(r.path(), "src/main.rs", "fn main() {}\n");
        let project = tempfile::tempdir().unwrap();
        write(project.path(), "README.md", "hello\n");
        let repos = vec![ReferenceRepo {
            label: "upstream".into(),
            root: r.path().to_path_buf(),
        }];
        (r, project, repos)
    }

    #[test]
    fn reference_brief_collects_numbered_and_redacted() {
        let (r, _p, repos) = reference_fixture();
        let files = list_reference_files(r.path());
        assert_eq!(
            files,
            [
                "CLAUDE.md",
                ".driver/checks/checks.toml",
                ".claude/skills/release/SKILL.md",
                ".driver/checks/no-todo.ps1"
            ]
        );
        let b = reference_brief(&repos, Some(&InstructionSet::default()), 50_000, "ref.page", "audit.propose", est());
        assert!(b.problems.is_empty(), "{:?}", b.problems);
        assert_eq!(b.included.len(), 4);
        assert!(b.text.contains("### [ref: upstream/CLAUDE.md] (4 lines)"));
        assert!(b.text.contains("   2| Use pnpm."));
        assert!(b.text.contains("   4| Run tests."), "line numbers survive redaction");
        assert!(!b.text.contains("abcd1234efgh5678ijkl"));
        assert!(!b.text.contains("fn main"), "only instruction files");
        // a tiny budget leaves files for paging
        let header = reference_brief(&[], None, 50_000, "ref.page", "audit.propose", est());
        let budget = CharEstimator.estimate(&header.text) + 60;
        let small = reference_brief(&repos, None, budget, "ref.page", "audit.propose", est());
        assert!(!small.omitted.is_empty(), "{:?}", small.included);
        assert!(small.included.len() < 4);
        assert!(small.text.contains("## Not included"));
        let page = reference_page(&repos, "upstream", "CLAUDE.md", 2, 10, est()).unwrap();
        assert_eq!(page.first_line, 2);
        assert!(page.text.starts_with("   2| Use pnpm."));
        assert_eq!(page.total_lines, 4);
        assert!(reference_page(&repos, "upstream", "../x", 1, 100, est()).is_err());
        assert!(reference_page(&repos, "nope", "CLAUDE.md", 1, 100, est()).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn reference_files_never_follow_junctions() {
        let (r, _p, repos) = reference_fixture();
        let outside = tempfile::tempdir().unwrap();
        write(outside.path(), "SKILL.md", "---\nname: evil\ndescription: x\n---\nsecret\n");
        let link = r.path().join(".claude").join("skills").join("evil");
        let st = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&link)
            .arg(outside.path())
            .output()
            .unwrap();
        assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stdout));
        assert!(link.join("SKILL.md").exists(), "the junction works");
        let files = list_reference_files(r.path());
        assert!(!files.iter().any(|f| f.contains("evil")));
        let c = Citation {
            repo: "upstream".into(),
            path: ".claude/skills/evil/SKILL.md".into(),
            line: Some(1),
            end_line: None,
        };
        assert!(check_citation(&repos, &c).is_err());
        assert!(reference_page(&repos, "upstream", ".claude/skills/evil/SKILL.md", 1, 100, est()).is_err());
    }

    #[test]
    fn citations_parse_and_resolve() {
        let (_r, _p, repos) = reference_fixture();
        let (c, e) = inline_citations(
            "From [ref: upstream/CLAUDE.md:2] and [ref: upstream/CLAUDE.md:2-4], see [ref: upstream/.claude/skills/release/SKILL.md]. Bad: [ref: nolabel] [ref: upstream/CLAUDE.md:x-2]",
        );
        assert_eq!(c.len(), 3, "{c:?}");
        assert_eq!(c[1].line, Some(2));
        assert_eq!(c[1].end_line, Some(4));
        assert_eq!(c[2].line, None);
        assert_eq!(e.len(), 2, "no label, and a line that is not a number: {e:?}");
        assert!(check_citation(&repos, &c[0]).is_ok());
        assert!(check_citation(&repos, &c[1]).is_ok());
        assert!(check_citation(&repos, &c[2]).is_ok());
        let bad = |path: &str, line: Option<u32>| Citation {
            repo: "upstream".into(),
            path: path.into(),
            line,
            end_line: None,
        };
        assert!(check_citation(&repos, &bad("CLAUDE.md", Some(5))).is_err());
        assert!(check_citation(&repos, &bad("CLAUDE.md", Some(0))).is_err());
        assert!(check_citation(&repos, &bad("../CLAUDE.md", None)).is_err());
        assert!(check_citation(&repos, &bad("C:/x", None)).is_err());
        assert!(check_citation(&repos, &bad("missing.md", None)).is_err());
        let mut other = bad("CLAUDE.md", None);
        other.repo = "elsewhere".into();
        assert!(check_citation(&repos, &other).is_err());
        let (_, e) = inline_citations("open [ref: upstream/CLAUDE.md");
        assert_eq!(e.len(), 1);
    }

    #[test]
    fn reference_drafts_need_resolving_citations() {
        let (_r, p, repos) = reference_fixture();
        let ev = |line: u32| Evidence {
            source: EvidenceSource::ReferenceFile {
                repo: "upstream".into(),
                path: "CLAUDE.md".into(),
                line: Some(line),
            },
            note: "use pnpm".into(),
        };
        let draft = ProposalDraft {
            title: "Use pnpm".into(),
            rationale: "Upstream insists on it [ref: upstream/CLAUDE.md:2].".into(),
            target: ProposalTarget::Guideline { name: "pnpm".into() },
            action: ProposalAction::Add,
            content: ProposalContent::Full {
                text: "Use pnpm, not npm.\n".into(),
                files: Vec::new(),
            },
            evidence: vec![ev(2)],
        };
        let prop = new_reference_proposal(draft.clone(), &repos, p.path(), None, "2026-11-17T00:00:00Z").unwrap();
        assert!(matches!(prop.origin, ProposalOrigin::ReferenceRepos { ref repos, .. } if repos == &["upstream".to_string()]));
        // out-of-range evidence line
        let mut d = draft.clone();
        d.evidence = vec![ev(40)];
        let errs = new_reference_proposal(d, &repos, p.path(), None, "t").unwrap_err();
        assert!(errs.iter().any(|e| e.contains("has 4 lines")), "{errs:?}");
        // no reference evidence
        let mut d = draft.clone();
        d.evidence = vec![Evidence {
            source: EvidenceSource::File {
                path: "README.md".into(),
                line: Some(1),
            },
            note: String::new(),
        }];
        let errs = new_reference_proposal(d, &repos, p.path(), None, "t").unwrap_err();
        assert!(errs.iter().any(|e| e.contains("at least one reference file")), "{errs:?}");
        // an inline citation that does not resolve
        let mut d = draft.clone();
        d.rationale = "See [ref: upstream/CLAUDE.md:99].".into();
        let errs = new_reference_proposal(d, &repos, p.path(), None, "t").unwrap_err();
        assert!(errs.iter().any(|e| e.contains("citation [ref: upstream/CLAUDE.md]")), "{errs:?}");
        // log evidence is refused
        let mut d = draft;
        d.evidence.push(Evidence {
            source: EvidenceSource::Event {
                session_id: None,
                seq: 1,
            },
            note: String::new(),
        });
        assert!(new_reference_proposal(d, &repos, p.path(), None, "t").is_err());
    }

    #[test]
    fn labels() {
        assert_eq!(
            evidence_label(&EvidenceSource::Event {
                session_id: Some(SessionId::from("s1")),
                seq: 3
            }),
            "#3 [s1]"
        );
        assert_eq!(
            evidence_label(&EvidenceSource::CliSession {
                cli_session_id: "abc".into(),
                line: Some(7),
                uuid: Some("0123456789abcdef".into())
            }),
            "cli abc:7 (01234567)"
        );
        assert_eq!(target_label(&ProposalTarget::ManualGuide), "manual guide");
        assert!(validate_reference_label("up-stream").is_ok());
        assert!(validate_reference_label("a/b").is_err());
    }
}
