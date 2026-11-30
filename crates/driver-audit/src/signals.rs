//! Signals: facts computed from the event log (and the repository) without a model
//! call. Every signal carries evidence that points at log events, sessions, files or
//! checks.
//!
//! * **Corrections**: review requested changes or discarded, the user denied a
//!   permission request, the user rewrote lines (review edit, hand-back), the user
//!   interrupted a turn and sent a new instruction.
//! * **Repetition**: the same sequence of normalised shell commands in several
//!   sessions; the user explaining the same thing again in several sessions.
//! * **Unused weight**: skills and MCP servers loaded in many sessions without being
//!   used; gateway tool definitions described but never called.
//! * **Dead references** in guidelines, skills, checks and the manual guide
//!   (see [`crate::deadref`]).
//! * **Friction**: a check failing again and again; the user approving the same
//!   permission prompt again and again.
//!
//! Text taken from the log (comments, prompts, messages) is clipped and passed
//! through [`crate::redact`] before it is put into a signal.

use std::collections::{BTreeMap, BTreeSet};

use driver_proto::audit::{
    AuditSettings, CheckStatus, CorrectionKind, Evidence, EvidenceSource, FrictionKind,
    InstructionKind, RepetitionKind, Signal, SignalDetail, SignalKind, WeightKind,
};
use driver_proto::{
    Behavior, DecidedBy, Event, EventData, MessageOrigin, ReviewOutcome, SessionId, ToolOp,
    TurnOutcome,
};

use crate::commands::{command_of_input, normalize_command, SHELL_TOOLS};
use crate::deadref::{find_dead_references, DeadRef, RepoFacts, TextMode};
use crate::fsutil::RepoIndex;
use crate::input::{rel_to_workspace, tool_path, Extras, LogView, EDIT_TOOLS};
use crate::instructions::InstructionSet;
use crate::redact::redacted;
use crate::similarity::{self, KeyedSentence};
use crate::skills::{self, skill_invocations, skills_available_in};
use crate::text::{self, clip, short_id, TokenEstimator};

/// Evidence items kept per signal (the first ones in log order).
pub const MAX_EVIDENCE: usize = 20;
/// Paths kept per signal.
pub const MAX_PATHS: usize = 20;
/// Command patterns are 2 to 4 commands long.
pub const MIN_NGRAM: usize = 2;
pub const MAX_NGRAM: usize = 4;
/// Repetition signals of each kind kept (largest spread first).
pub const MAX_REPETITION_SIGNALS: usize = 20;
/// Prompt sentences considered for re-explained instructions (most recent kept).
pub const MAX_PROMPT_SENTENCES: usize = 5_000;
/// Rough standing cost of one MCP tool definition, used when the log has no better
/// number (the backend does not report definition sizes).
pub const MCP_TOOL_EST_TOKENS: u64 = 150;
/// MCP servers that are the app's own gateway and never count as unused weight.
pub const GATEWAY_SERVERS: &[&str] = &["driver"];

const CLIP_TEXT: usize = 300;
const CLIP_NOTE: usize = 160;

/// Everything signal computation reads.
pub struct SignalInput<'a> {
    pub events: &'a [Event],
    pub extras: &'a Extras,
    pub settings: &'a AuditSettings,
    /// The project's instructions (for "documented", skills and dead references).
    pub instructions: Option<&'a InstructionSet>,
    /// Repository index and facts; dead references are skipped without them.
    pub repo: Option<(&'a RepoIndex, &'a RepoFacts)>,
    pub estimator: &'a dyn TokenEstimator,
}

/// All signals, in a fixed order: corrections, repetition, unused weight, dead
/// references, friction.
pub fn compute_signals(input: &SignalInput<'_>) -> Vec<Signal> {
    let view = LogView::new(input.events, &input.extras.excluded_sessions);
    let mut out = corrections(&view, input.extras);
    out.extend(command_repetitions(&view, input.settings, input.instructions));
    out.extend(instruction_repetitions(&view, input.settings, input.instructions));
    out.extend(unused_weight(
        &view,
        input.extras,
        input.settings,
        input.instructions,
        input.estimator,
    ));
    if let (Some(set), Some((repo, facts))) = (input.instructions, input.repo) {
        out.extend(dead_reference_signals(&find_dead_references(set, repo, facts)));
    }
    out.extend(friction(&view, input.extras, input.settings));
    out
}

// ---------------------------------------------------------------------------
// helpers

fn event_ev(e: &Event, session: Option<&SessionId>, note: &str) -> Evidence {
    Evidence {
        source: EvidenceSource::Event {
            session_id: session.cloned().or_else(|| e.session_id.clone()),
            seq: e.seq,
        },
        note: note.to_string(),
    }
}

/// Clip and redact text taken from the log.
fn safe(s: &str, max: usize) -> String {
    redacted(&clip(s, max))
}

fn included(extras: &Extras, sid: Option<&SessionId>) -> bool {
    sid.is_none_or(|s| !extras.excluded_sessions.contains(s))
}

fn workspace_of<'v>(view: &'v LogView<'_>, sid: Option<&SessionId>) -> Option<&'v str> {
    sid.and_then(|s| view.session(s))
        .and_then(|s| s.workspace.as_deref())
}

fn finish(mut paths: Vec<String>, mut sessions: Vec<SessionId>) -> (Vec<String>, Vec<SessionId>) {
    paths.sort();
    paths.dedup();
    paths.truncate(MAX_PATHS);
    sessions.sort();
    sessions.dedup();
    (paths, sessions)
}

/// Files the session's edit tools wrote (repository-relative).
pub fn session_edited_paths(view: &LogView<'_>, sid: &SessionId) -> Vec<String> {
    let Some(s) = view.session(sid) else { return Vec::new() };
    let ws = s.workspace.as_deref();
    let mut out = BTreeSet::new();
    for e in view.session_events(s) {
        if let EventData::ToolCall { name, input, .. } = &e.data {
            if EDIT_TOOLS.contains(&name.as_str()) {
                if let Some(p) = tool_path(input).and_then(|p| rel_to_workspace(p, ws)) {
                    out.insert(p);
                }
            }
        }
    }
    out.into_iter().take(MAX_PATHS).collect()
}

/// What a permission summary (`Write src/a.rs`, `Bash: cargo test`, `WebFetch <url>`)
/// names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SummaryTarget {
    Path(String),
    Command(String),
    Url(String),
    None,
}

/// Parse a permission summary as the core writes it.
pub fn parse_permission_summary(tool: &str, summary: &str) -> SummaryTarget {
    let rest = summary.strip_prefix(tool).unwrap_or(summary);
    if let Some(cmd) = rest.strip_prefix(": ") {
        return SummaryTarget::Command(cmd.trim().to_string());
    }
    let r = rest.trim();
    if r.is_empty() {
        return SummaryTarget::None;
    }
    if r.contains("://") {
        return SummaryTarget::Url(r.to_string());
    }
    if SHELL_TOOLS.contains(&tool) {
        return SummaryTarget::Command(r.to_string());
    }
    SummaryTarget::Path(r.to_string())
}

/// The part of a normalised command before its flags (`cargo test -p` → `cargo test`).
pub fn command_head(normalized: &str) -> &str {
    match normalized.find(" -") {
        Some(i) => &normalized[..i],
        None => normalized,
    }
}

/// File paths named in free text (a hand-back summary): words with a `/` or a file
/// extension that pass the dead-reference path cleaner.
pub fn paths_in_text(text: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    for w in text.split_whitespace() {
        let w = w.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | ',' | ';' | '(' | ')' | ':'));
        let w = w.trim_end_matches('.');
        if w.len() < 3 || w.contains("://") {
            continue;
        }
        let has_ext = w
            .rsplit_once('.')
            .map(|(a, e)| {
                !a.is_empty()
                    && (1..=5).contains(&e.len())
                    && e.bytes().all(|b| b.is_ascii_alphanumeric())
                    && e.bytes().any(|b| b.is_ascii_alphabetic())
            })
            .unwrap_or(false);
        if !(w.contains('/') || has_ext) {
            continue;
        }
        if let Some(c) = crate::deadref::clean_path(w) {
            if !c.dir || c.path.contains('.') {
                out.insert(c.path);
            }
        }
        if out.len() >= MAX_PATHS {
            break;
        }
    }
    out.into_iter().collect()
}

// ---------------------------------------------------------------------------
// corrections

/// Correction signals, in log order.
pub fn corrections(view: &LogView<'_>, extras: &Extras) -> Vec<Signal> {
    let mut out = Vec::new();
    for e in &view.events {
        let sid = view.session_of(e);
        if !included(extras, sid.as_ref()) {
            continue;
        }
        match &e.data {
            EventData::ReviewRecorded { changeset_id, review } => {
                let kind = match review.outcome {
                    ReviewOutcome::ChangesRequested => CorrectionKind::ChangesRequested,
                    ReviewOutcome::Discarded => CorrectionKind::Discarded,
                    _ => continue,
                };
                let verb = if kind == CorrectionKind::Discarded {
                    "Review discarded the changes"
                } else {
                    "Review requested changes"
                };
                // comments grouped by path
                let mut by_path: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for c in &review.comments {
                    let p = c.path.trim().replace('\\', "/");
                    let mut body = c.body.trim().to_string();
                    if let Some(l) = c.line {
                        body = format!("(line {l}) {body}");
                    }
                    by_path.entry(p).or_default().push(body);
                }
                let summary_text = review
                    .summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if by_path.is_empty() {
                    // A discard without a reason says nothing an audit could learn
                    // from (the work may be settled, parked or done elsewhere).
                    if kind == CorrectionKind::Discarded && summary_text.is_none() {
                        continue;
                    }
                    let paths = if kind == CorrectionKind::Discarded {
                        sid.as_ref()
                            .map(|s| session_edited_paths(view, s))
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let text = summary_text.map(|s| safe(s, CLIP_TEXT));
                    let summary = match &text {
                        Some(t) => format!("{verb}: {}", clip(t, 120)),
                        None => format!("{verb} (changeset {})", changeset_id.as_str()),
                    };
                    let note = summary.clone();
                    let (paths, sessions) = finish(paths, sid.iter().cloned().collect());
                    out.push(Signal {
                        id: short_id(&["correction", &e.seq.to_string(), ""]),
                        kind: SignalKind::Correction,
                        summary,
                        detail: SignalDetail::Correction {
                            correction: kind,
                            path: None,
                            tool: None,
                            text,
                        },
                        evidence: vec![event_ev(e, sid.as_ref(), &note)],
                        sessions,
                        paths,
                    });
                    continue;
                }
                for (path, bodies) in by_path {
                    let joined = bodies.join(" | ");
                    let text = safe(&joined, CLIP_TEXT);
                    let p = (!path.is_empty()).then(|| path.clone());
                    let summary = match &p {
                        Some(p) => format!("{verb} on {p}: {}", clip(&text, 120)),
                        None => format!("{verb}: {}", clip(&text, 120)),
                    };
                    let (paths, sessions) =
                        finish(p.iter().cloned().collect(), sid.iter().cloned().collect());
                    out.push(Signal {
                        id: short_id(&["correction", &e.seq.to_string(), &path]),
                        kind: SignalKind::Correction,
                        summary,
                        detail: SignalDetail::Correction {
                            correction: kind,
                            path: p.clone(),
                            tool: None,
                            text: Some(text.clone()),
                        },
                        evidence: vec![event_ev(
                            e,
                            sid.as_ref(),
                            &format!(
                                "review comment{} on {}: {}",
                                if bodies.len() > 1 { "s" } else { "" },
                                p.as_deref().unwrap_or("the change"),
                                clip(&text, 120)
                            ),
                        )],
                        sessions,
                        paths,
                    });
                }
            }
            EventData::PermissionDecided {
                tool_name,
                summary,
                decision,
                ..
            } if decision.behavior == Behavior::Deny && decision.decided_by == DecidedBy::User => {
                let ws = workspace_of(view, sid.as_ref());
                let path = match parse_permission_summary(tool_name, summary) {
                    SummaryTarget::Path(p) => rel_to_workspace(&p, ws),
                    _ => None,
                };
                let text = decision
                    .message
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| safe(s, CLIP_TEXT));
                let what = safe(summary, 120);
                let s = match &text {
                    Some(t) => format!("Denied {what}: {}", clip(t, 120)),
                    None => format!("Denied {what}"),
                };
                let (paths, sessions) =
                    finish(path.iter().cloned().collect(), sid.iter().cloned().collect());
                out.push(Signal {
                    id: short_id(&["correction", &e.seq.to_string(), "deny"]),
                    kind: SignalKind::Correction,
                    summary: s,
                    detail: SignalDetail::Correction {
                        correction: CorrectionKind::PermissionDenied,
                        path,
                        tool: Some(tool_name.clone()),
                        text,
                    },
                    evidence: vec![event_ev(e, sid.as_ref(), &format!("user denied {what}"))],
                    sessions,
                    paths,
                });
            }
            EventData::HandedBack { summary, files } => {
                let text = safe(summary, CLIP_TEXT);
                // The structured file list when the core recorded one; older logs
                // only have the summary text.
                let paths = if files.is_empty() {
                    paths_in_text(summary)
                } else {
                    files.iter().map(|f| f.trim().replace('\\', "/")).collect()
                };
                let (paths, sessions) = finish(paths, sid.iter().cloned().collect());
                out.push(Signal {
                    id: short_id(&["correction", &e.seq.to_string(), "handback"]),
                    kind: SignalKind::Correction,
                    summary: format!("The user took over and changed the work: {}", clip(&text, 120)),
                    detail: SignalDetail::Correction {
                        correction: CorrectionKind::UserEdit,
                        path: (paths.len() == 1).then(|| paths[0].clone()),
                        tool: None,
                        text: Some(text),
                    },
                    evidence: vec![event_ev(e, sid.as_ref(), "hand-back after take-over")],
                    sessions,
                    paths,
                });
            }
            _ => {}
        }
    }
    out.extend(user_edit_signals(view, extras));
    out.extend(interrupted_redirects(view));
    out
}

fn user_edit_signals(view: &LogView<'_>, extras: &Extras) -> Vec<Signal> {
    let mut out = Vec::new();
    for u in &extras.user_edits {
        let sid = u.session_id.clone().or_else(|| {
            u.changeset_id
                .as_ref()
                .and_then(|c| view.changeset_session(c).cloned())
        });
        if !included(extras, sid.as_ref()) {
            continue;
        }
        let Some(path) = crate::fsutil::normalize_rel(&u.path).filter(|p| !p.is_empty()) else {
            continue;
        };
        let lines = match (u.start_line, u.end_line) {
            (Some(a), Some(b)) if b > a => format!(" lines {a}-{b}"),
            (Some(a), _) => format!(" line {a}"),
            _ => String::new(),
        };
        let note = format!("user rewrote {path}{lines} in review");
        let ev = match (u.seq, &sid) {
            (Some(seq), _) => Evidence {
                source: EvidenceSource::Event {
                    session_id: sid.clone(),
                    seq,
                },
                note: note.clone(),
            },
            (None, Some(s)) => Evidence {
                source: EvidenceSource::Session { session_id: s.clone() },
                note: note.clone(),
            },
            (None, None) => Evidence {
                source: EvidenceSource::File {
                    path: path.clone(),
                    line: u.start_line,
                },
                note: note.clone(),
            },
        };
        let (paths, sessions) = finish(vec![path.clone()], sid.iter().cloned().collect());
        out.push(Signal {
            id: short_id(&[
                "correction",
                "edit",
                sid.as_ref().map(|s| s.as_str()).unwrap_or(""),
                u.changeset_id.as_ref().map(|c| c.as_str()).unwrap_or(""),
                &path,
                &u.start_line.map(|l| l.to_string()).unwrap_or_default(),
                &u.seq.map(|l| l.to_string()).unwrap_or_default(),
            ]),
            kind: SignalKind::Correction,
            summary: format!("The user rewrote {path}{lines}"),
            detail: SignalDetail::Correction {
                correction: CorrectionKind::UserEdit,
                path: Some(path),
                tool: None,
                text: None,
            },
            evidence: vec![ev],
            sessions,
            paths,
        });
    }
    out
}

/// A turn ended `interrupted` and the user's next message redirected the agent.
fn interrupted_redirects(view: &LogView<'_>) -> Vec<Signal> {
    let mut out = Vec::new();
    for s in &view.sessions {
        let ws = s.workspace.as_deref();
        let mut edited: BTreeSet<String> = BTreeSet::new();
        let mut pending: Option<(&Event, Vec<String>)> = None;
        for e in view.session_events(s) {
            match &e.data {
                EventData::ToolCall { name, input, .. } if EDIT_TOOLS.contains(&name.as_str()) => {
                    if let Some(p) = tool_path(input).and_then(|p| rel_to_workspace(p, ws)) {
                        if edited.len() < MAX_PATHS {
                            edited.insert(p);
                        }
                    }
                }
                EventData::TurnEnded { outcome, .. } => {
                    if *outcome == TurnOutcome::Interrupted {
                        pending = Some((e, std::mem::take(&mut edited).into_iter().collect()));
                    } else {
                        pending = None;
                    }
                    edited.clear();
                }
                EventData::UserMessage {
                    text,
                    origin: MessageOrigin::User,
                    ..
                } => {
                    if let Some((int_ev, paths)) = pending.take() {
                        if text.trim().is_empty() {
                            continue;
                        }
                        let t = safe(text, CLIP_TEXT);
                        let (paths, sessions) = finish(paths, vec![s.id.clone()]);
                        out.push(Signal {
                            id: short_id(&["correction", &int_ev.seq.to_string(), "interrupt"]),
                            kind: SignalKind::Correction,
                            summary: format!("Interrupted and redirected: {}", clip(&t, 120)),
                            detail: SignalDetail::Correction {
                                correction: CorrectionKind::InterruptedRedirect,
                                path: (paths.len() == 1).then(|| paths[0].clone()),
                                tool: None,
                                text: Some(t),
                            },
                            evidence: vec![
                                event_ev(int_ev, Some(&s.id), "turn interrupted"),
                                event_ev(e, Some(&s.id), "new instruction"),
                            ],
                            sessions,
                            paths,
                        });
                    }
                }
                _ => {}
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// repetition

/// Normalised shell commands of a session with the seq of their tool call;
/// consecutive duplicates collapsed.
pub fn session_commands(view: &LogView<'_>, sid: &SessionId) -> Vec<(String, i64)> {
    let Some(s) = view.session(sid) else { return Vec::new() };
    let mut out: Vec<(String, i64)> = Vec::new();
    for e in view.session_events(s) {
        let EventData::ToolCall { name, input, .. } = &e.data else { continue };
        if !SHELL_TOOLS.contains(&name.as_str()) {
            continue;
        }
        let Some(cmd) = command_of_input(input) else { continue };
        for c in normalize_command(&cmd) {
            if out.last().map(|(l, _)| l == &c).unwrap_or(false) {
                continue;
            }
            out.push((c, e.seq));
        }
    }
    out
}

fn is_documented(set: Option<&InstructionSet>, pattern: &[String]) -> bool {
    let Some(set) = set else { return false };
    !pattern.is_empty()
        && pattern
            .iter()
            .all(|c| set.documented_in(command_head(c)).is_some())
}

fn contains_seq(hay: &[String], needle: &[String]) -> bool {
    needle.len() <= hay.len() && hay.windows(needle.len()).any(|w| w == needle)
}

/// The same sequence of normalised commands in at least
/// `settings.repetition_min_sessions` sessions.
pub fn command_repetitions(
    view: &LogView<'_>,
    settings: &AuditSettings,
    set: Option<&InstructionSet>,
) -> Vec<Signal> {
    let min_sessions = settings.repetition_min_sessions.max(2) as usize;
    // pattern → occurrences (session, seq of the first command)
    let mut grams: BTreeMap<Vec<String>, Vec<(SessionId, i64)>> = BTreeMap::new();
    for s in &view.sessions {
        let cmds = session_commands(view, &s.id);
        for n in MIN_NGRAM..=MAX_NGRAM {
            if cmds.len() < n {
                break;
            }
            for w in cmds.windows(n) {
                let pat: Vec<String> = w.iter().map(|(c, _)| c.clone()).collect();
                let distinct: BTreeSet<&String> = pat.iter().collect();
                if distinct.len() < 2 {
                    continue;
                }
                grams.entry(pat).or_default().push((s.id.clone(), w[0].1));
            }
        }
    }
    type Kept = (Vec<String>, Vec<(SessionId, i64)>, BTreeSet<SessionId>);
    let mut kept: Vec<Kept> = grams
        .into_iter()
        .filter_map(|(p, occ)| {
            let ss: BTreeSet<SessionId> = occ.iter().map(|(s, _)| s.clone()).collect();
            (ss.len() >= min_sessions).then_some((p, occ, ss))
        })
        .collect();
    // drop patterns contained in a longer pattern that occurs in the same sessions
    let snapshot: Vec<(Vec<String>, BTreeSet<SessionId>)> =
        kept.iter().map(|(p, _, s)| (p.clone(), s.clone())).collect();
    kept.retain(|(p, _, ss)| {
        !snapshot
            .iter()
            .any(|(q, qs)| q.len() > p.len() && qs == ss && contains_seq(q, p))
    });
    kept.sort_by(|a, b| {
        b.2.len()
            .cmp(&a.2.len())
            .then(b.0.len().cmp(&a.0.len()))
            .then(b.1.len().cmp(&a.1.len()))
            .then(a.0.cmp(&b.0))
    });
    kept.truncate(MAX_REPETITION_SIGNALS);
    let mut out = Vec::new();
    for (pattern, occ, ss) in kept {
        let mut evidence = Vec::new();
        let mut seen: BTreeSet<&SessionId> = BTreeSet::new();
        for (sid, seq) in &occ {
            if seen.insert(sid) && evidence.len() < MAX_EVIDENCE {
                evidence.push(Evidence {
                    source: EvidenceSource::Event {
                        session_id: Some(sid.clone()),
                        seq: *seq,
                    },
                    note: format!("ran {}", pattern.join(" → ")),
                });
            }
        }
        let documented = is_documented(set, &pattern);
        out.push(Signal {
            id: short_id(&["rep-cmd", &pattern.join("\n")]),
            kind: SignalKind::Repetition,
            summary: format!(
                "Command sequence run in {} sessions{}: {}",
                ss.len(),
                if documented { " (documented)" } else { "" },
                pattern.join(" → ")
            ),
            detail: SignalDetail::Repetition {
                repetition: RepetitionKind::Commands,
                pattern,
                sessions: ss.len() as u32,
                occurrences: occ.len() as u32,
                documented,
            },
            evidence,
            sessions: ss.into_iter().collect(),
            paths: Vec::new(),
        });
    }
    out
}

/// Content-word sets of the prose sentences of guidelines, skills and the manual.
fn documented_sentences(set: Option<&InstructionSet>) -> Vec<BTreeSet<String>> {
    let Some(set) = set else { return Vec::new() };
    let mut out = Vec::new();
    for d in &set.docs {
        if d.kind == InstructionKind::Check {
            continue;
        }
        for f in &d.files {
            if f.mode != TextMode::Prose {
                continue;
            }
            for s in similarity::sentences(&f.text) {
                let w = similarity::content_words(&s);
                if w.len() >= similarity::MIN_WORDS {
                    out.push(w);
                }
            }
        }
    }
    out
}

/// The user explained the same thing (similar rule-like sentences) in at least
/// `settings.repetition_min_sessions` sessions.
pub fn instruction_repetitions(
    view: &LogView<'_>,
    settings: &AuditSettings,
    set: Option<&InstructionSet>,
) -> Vec<Signal> {
    let min_sessions = settings.repetition_min_sessions.max(2) as usize;
    let mut items: Vec<KeyedSentence<SessionId, i64>> = Vec::new();
    for s in &view.sessions {
        for (e, text) in view.user_prompts(s) {
            if skills::slash_command(text).is_some() && text.trim().len() < 80 {
                continue;
            }
            for (sentence, words) in similarity::rule_sentences(text) {
                items.push(KeyedSentence {
                    group: s.id.clone(),
                    location: e.seq,
                    text: sentence,
                    words,
                });
            }
        }
    }
    if items.len() > MAX_PROMPT_SENTENCES {
        let cut = items.len() - MAX_PROMPT_SENTENCES;
        items.drain(..cut);
    }
    let docs = documented_sentences(set);
    let mut out = Vec::new();
    for r in similarity::repeated(&items, similarity::DEFAULT_THRESHOLD, min_sessions)
        .into_iter()
        .take(MAX_REPETITION_SIGNALS)
    {
        let rep = r.representative;
        let documented = docs
            .iter()
            .any(|d| similarity::jaccard(&rep.words, d) >= similarity::DEFAULT_THRESHOLD);
        let mut members = r.members.clone();
        members.sort_by_key(|m| m.location);
        let first = members.first().map(|m| m.location).unwrap_or(0);
        let evidence: Vec<Evidence> = members
            .iter()
            .take(MAX_EVIDENCE)
            .map(|m| Evidence {
                source: EvidenceSource::Event {
                    session_id: Some(m.group.clone()),
                    seq: m.location,
                },
                note: safe(&m.text, CLIP_NOTE),
            })
            .collect();
        let sessions: Vec<SessionId> = r.groups.iter().map(|g| (*g).clone()).collect();
        let text = safe(&rep.text, CLIP_TEXT);
        out.push(Signal {
            id: short_id(&["rep-instr", &first.to_string()]),
            kind: SignalKind::Repetition,
            summary: format!(
                "Explained again in {} sessions{}: {}",
                sessions.len(),
                if documented { " (already documented)" } else { "" },
                clip(&text, 120)
            ),
            detail: SignalDetail::Repetition {
                repetition: RepetitionKind::Instruction,
                pattern: vec![text],
                sessions: sessions.len() as u32,
                occurrences: members.len() as u32,
                documented,
            },
            evidence,
            sessions,
            paths: Vec::new(),
        });
    }
    out
}

// ---------------------------------------------------------------------------
// unused weight

/// Claude Code's form of an MCP server name inside tool names (`mcp__<name>__tool`).
pub fn mcp_tool_prefix(server: &str) -> String {
    let s: String = server
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    format!("mcp__{s}__")
}

/// Skills and MCP servers loaded in at least `settings.unused_signal_sessions`
/// sessions since their last use (or ever), and gateway tool definitions described
/// in at least `settings.repetition_min_sessions` sessions but never called.
pub fn unused_weight(
    view: &LogView<'_>,
    extras: &Extras,
    settings: &AuditSettings,
    set: Option<&InstructionSet>,
    estimator: &dyn TokenEstimator,
) -> Vec<Signal> {
    let threshold = settings.unused_signal_sessions.max(1) as usize;
    let mut out = Vec::new();

    // skills
    let invocations = skill_invocations(view);
    let mut names: BTreeSet<String> = BTreeSet::new();
    for v in extras.skills_available.values() {
        names.extend(v.iter().cloned());
    }
    if let Some(d) = &extras.default_skills {
        names.extend(d.iter().cloned());
    }
    for name in &names {
        let used_in: BTreeSet<&SessionId> = invocations
            .get(name)
            .map(|v| v.iter().map(|(s, _)| s).collect())
            .unwrap_or_default();
        let mut loaded_since: Vec<&SessionId> = Vec::new();
        for s in &view.sessions {
            if used_in.contains(&s.id) {
                loaded_since.clear();
                continue;
            }
            if skills_available_in(extras, &s.id).is_some_and(|l| l.iter().any(|x| x == name)) {
                loaded_since.push(&s.id);
            }
        }
        if loaded_since.len() < threshold {
            continue;
        }
        let desc = set
            .and_then(|st| {
                st.of_kind(InstructionKind::Skill)
                    .find(|d| &d.name == name)
                    .and_then(|d| d.description.clone())
            })
            .unwrap_or_default();
        let est = skills::standing_tokens(name, &desc, estimator);
        let ever = !used_in.is_empty();
        let mut evidence: Vec<Evidence> = loaded_since
            .iter()
            .rev()
            .take(MAX_EVIDENCE)
            .map(|s| Evidence {
                source: EvidenceSource::Session {
                    session_id: (*s).clone(),
                },
                note: format!("skill {name} loaded, not invoked"),
            })
            .collect();
        evidence.reverse();
        out.push(Signal {
            id: short_id(&["unused", "skill", name]),
            kind: SignalKind::UnusedWeight,
            summary: format!(
                "Skill {name} was loaded in {} sessions {} (~{est} tokens each)",
                loaded_since.len(),
                if ever { "since its last use" } else { "and never used" }
            ),
            detail: SignalDetail::UnusedWeight {
                weight: WeightKind::Skill,
                name: name.clone(),
                sessions_loaded: loaded_since.len() as u32,
                est_tokens: est,
            },
            evidence,
            sessions: loaded_since.iter().map(|s| (*s).clone()).collect(),
            paths: Vec::new(),
        });
    }

    // MCP servers
    struct Mcp<'a> {
        loaded_since: Vec<(&'a SessionId, i64)>,
        tools: u64,
        ever: bool,
    }
    let mut servers: BTreeMap<String, Mcp<'_>> = BTreeMap::new();
    for s in &view.sessions {
        let mut loaded: BTreeMap<String, (i64, u64)> = BTreeMap::new();
        let mut used: BTreeSet<String> = BTreeSet::new();
        for e in view.session_events(s) {
            match &e.data {
                EventData::BackendInit {
                    tools, mcp_servers, ..
                } => {
                    for m in mcp_servers {
                        if !m.status.eq_ignore_ascii_case("connected")
                            || GATEWAY_SERVERS.contains(&m.name.as_str())
                        {
                            continue;
                        }
                        let prefix = mcp_tool_prefix(&m.name);
                        let n = tools.iter().filter(|t| t.starts_with(&prefix)).count() as u64;
                        loaded.entry(m.name.clone()).or_insert((e.seq, n));
                    }
                }
                EventData::ToolCall { name, .. } if name.starts_with("mcp__") => {
                    used.insert(name.clone());
                }
                EventData::ToolUsage { source, .. } => {
                    if let Some(srv) = source.strip_prefix("mcp:") {
                        used.insert(format!("{}x", mcp_tool_prefix(srv)));
                    }
                }
                _ => {}
            }
        }
        for (name, (seq, n)) in loaded {
            let prefix = mcp_tool_prefix(&name);
            let is_used = used.iter().any(|u| u.starts_with(&prefix));
            let m = servers.entry(name).or_insert(Mcp {
                loaded_since: Vec::new(),
                tools: 0,
                ever: false,
            });
            m.tools = m.tools.max(n);
            if is_used {
                m.loaded_since.clear();
                m.ever = true;
            } else {
                m.loaded_since.push((&s.id, seq));
            }
        }
    }
    for (name, m) in servers {
        if m.loaded_since.len() < threshold {
            continue;
        }
        let est = m.tools.max(1) * MCP_TOOL_EST_TOKENS;
        let evidence: Vec<Evidence> = m
            .loaded_since
            .iter()
            .rev()
            .take(MAX_EVIDENCE)
            .rev()
            .map(|(s, seq)| Evidence {
                source: EvidenceSource::Event {
                    session_id: Some((*s).clone()),
                    seq: *seq,
                },
                note: format!("MCP server {name} connected, none of its tools called"),
            })
            .collect();
        out.push(Signal {
            id: short_id(&["unused", "mcp", &name]),
            kind: SignalKind::UnusedWeight,
            summary: format!(
                "MCP server {name} was connected in {} sessions {} (~{est} tokens each, rough)",
                m.loaded_since.len(),
                if m.ever { "since its last use" } else { "and never used" }
            ),
            detail: SignalDetail::UnusedWeight {
                weight: WeightKind::McpServer,
                name: name.clone(),
                sessions_loaded: m.loaded_since.len() as u32,
                est_tokens: est,
            },
            evidence,
            sessions: m.loaded_since.iter().map(|(s, _)| (*s).clone()).collect(),
            paths: Vec::new(),
        });
    }

    // gateway tools described but never called
    struct Described<'a> {
        sessions: BTreeMap<&'a SessionId, i64>,
        tokens: u64,
        count: u64,
        called: bool,
    }
    let mut described: BTreeMap<&str, Described<'_>> = BTreeMap::new();
    for s in &view.sessions {
        for e in view.session_events(s) {
            let EventData::ToolUsage {
                op,
                tool,
                est_output_tokens,
                ..
            } = &e.data
            else {
                continue;
            };
            let d = || Described {
                sessions: BTreeMap::new(),
                tokens: 0,
                count: 0,
                called: false,
            };
            match op {
                ToolOp::Describe => {
                    let x = described.entry(tool.as_str()).or_insert_with(d);
                    x.sessions.entry(&s.id).or_insert(e.seq);
                    x.tokens += *est_output_tokens as u64;
                    x.count += 1;
                }
                ToolOp::Call => described.entry(tool.as_str()).or_insert_with(d).called = true,
                _ => {}
            }
        }
    }
    let min_sessions = settings.repetition_min_sessions.max(1) as usize;
    for (tool, d) in described {
        if d.called || d.sessions.len() < min_sessions {
            continue;
        }
        let est = d.tokens / d.count.max(1);
        let mut evs: Vec<(&SessionId, i64)> = d.sessions.iter().map(|(s, q)| (*s, *q)).collect();
        evs.sort_by_key(|(_, q)| *q);
        out.push(Signal {
            id: short_id(&["unused", "tool", tool]),
            kind: SignalKind::UnusedWeight,
            summary: format!(
                "Tool {tool} was described in {} sessions but never called (~{est} tokens per description)",
                d.sessions.len()
            ),
            detail: SignalDetail::UnusedWeight {
                weight: WeightKind::Tool,
                name: tool.to_string(),
                sessions_loaded: d.sessions.len() as u32,
                est_tokens: est,
            },
            evidence: evs
                .iter()
                .take(MAX_EVIDENCE)
                .map(|(s, q)| Evidence {
                    source: EvidenceSource::Event {
                        session_id: Some((*s).clone()),
                        seq: *q,
                    },
                    note: format!("described {tool}"),
                })
                .collect(),
            sessions: evs.iter().map(|(s, _)| (*s).clone()).collect(),
            paths: Vec::new(),
        });
    }
    out
}

// ---------------------------------------------------------------------------
// dead references

/// One signal per dead reference.
pub fn dead_reference_signals(dead: &[DeadRef]) -> Vec<Signal> {
    dead.iter()
        .map(|d| {
            // `reason` is a clause of its own ("`x` not found", "only `X` exists ...")
            let mut summary = format!("{}:{} names {}: {}", d.file, d.line, d.reference, d.reason);
            if let Some(s) = &d.suggestion {
                summary.push_str(&format!(" (moved to {s}?)"));
            }
            Signal {
                id: d.id(),
                kind: SignalKind::DeadReference,
                summary,
                detail: SignalDetail::DeadReference {
                    file: d.file.clone(),
                    line: d.line,
                    reference: d.reference.clone(),
                    reference_kind: d.kind,
                    reason: d.reason.clone(),
                    suggestion: d.suggestion.clone(),
                },
                evidence: vec![Evidence {
                    source: EvidenceSource::File {
                        path: d.file.clone(),
                        line: Some(d.line),
                    },
                    note: format!("names {}", d.reference),
                }],
                sessions: Vec::new(),
                paths: vec![d.file.clone()],
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// friction

/// The key a permission approval is grouped by: the tool, plus the normalised
/// command or URL host (paths are not part of the key).
pub fn permission_key(tool: &str, summary: &str) -> String {
    let detail = match parse_permission_summary(tool, summary) {
        SummaryTarget::Command(c) => {
            let n = normalize_command(&c);
            if n.is_empty() {
                text::clip(&c, 80)
            } else {
                n.join(" && ")
            }
        }
        SummaryTarget::Url(u) => u
            .split("://")
            .nth(1)
            .and_then(|r| r.split('/').next())
            .unwrap_or("")
            .to_string(),
        SummaryTarget::Path(_) | SummaryTarget::None => String::new(),
    };
    if detail.is_empty() {
        tool.to_string()
    } else {
        format!("{tool}: {detail}")
    }
}

/// Checks failing at least `settings.friction_min_failures` times, and permission
/// prompts the user approved at least that many times.
pub fn friction(view: &LogView<'_>, extras: &Extras, settings: &AuditSettings) -> Vec<Signal> {
    let min = settings.friction_min_failures.max(1);
    let mut out = Vec::new();

    // checks
    let mut by_check: BTreeMap<(String, Option<String>), Vec<&crate::input::CheckRun>> = BTreeMap::new();
    for r in &extras.check_runs {
        let sid = r.session_id.clone().or_else(|| {
            r.changeset_id
                .as_ref()
                .and_then(|c| view.changeset_session(c).cloned())
        });
        if !included(extras, sid.as_ref()) {
            continue;
        }
        by_check
            .entry((r.check.clone(), r.rule.clone()))
            .or_default()
            .push(r);
    }
    for ((check, rule), runs) in by_check {
        let failing: Vec<&&crate::input::CheckRun> = runs
            .iter()
            .filter(|r| matches!(r.status, CheckStatus::Failed | CheckStatus::TimedOut))
            .collect();
        let ran = runs
            .iter()
            .filter(|r| !matches!(r.status, CheckStatus::Skipped))
            .count() as u32;
        if (failing.len() as u32) < min {
            continue;
        }
        let mut evidence = vec![Evidence {
            source: EvidenceSource::Check { check: check.clone() },
            note: rule.clone().unwrap_or_default(),
        }];
        let mut sessions = Vec::new();
        for r in &failing {
            let sid = r.session_id.clone().or_else(|| {
                r.changeset_id
                    .as_ref()
                    .and_then(|c| view.changeset_session(c).cloned())
            });
            if let Some(s) = &sid {
                sessions.push(s.clone());
            }
            if evidence.len() >= MAX_EVIDENCE {
                continue;
            }
            let note = format!("{check} failed: {}", safe(&r.message, CLIP_NOTE));
            let source = match (r.seq, &sid) {
                (Some(seq), _) => EvidenceSource::Event {
                    session_id: sid.clone(),
                    seq,
                },
                (None, Some(s)) => EvidenceSource::Session { session_id: s.clone() },
                (None, None) => continue,
            };
            evidence.push(Evidence { source, note });
        }
        let (_, sessions) = finish(Vec::new(), sessions);
        out.push(Signal {
            id: short_id(&["friction", "check", &check, rule.as_deref().unwrap_or("")]),
            kind: SignalKind::Friction,
            summary: format!(
                "Check {check}{} failed {} of {ran} runs",
                rule.as_deref().map(|r| format!(" ({r})")).unwrap_or_default(),
                failing.len()
            ),
            detail: SignalDetail::Friction {
                friction: FrictionKind::CheckFailing,
                name: check.clone(),
                rule,
                failures: failing.len() as u32,
                runs: ran,
            },
            evidence,
            sessions,
            paths: Vec::new(),
        });
    }

    // permission prompts the user keeps approving
    struct Prompt<'a> {
        allowed: Vec<(&'a Event, Option<SessionId>)>,
        decided: u32,
    }
    let mut prompts: BTreeMap<String, Prompt<'_>> = BTreeMap::new();
    for e in &view.events {
        let EventData::PermissionDecided {
            tool_name,
            summary,
            decision,
            ..
        } = &e.data
        else {
            continue;
        };
        if decision.decided_by != DecidedBy::User {
            continue;
        }
        let sid = view.session_of(e);
        if !included(extras, sid.as_ref()) {
            continue;
        }
        let p = prompts
            .entry(permission_key(tool_name, summary))
            .or_insert(Prompt {
                allowed: Vec::new(),
                decided: 0,
            });
        p.decided += 1;
        if decision.behavior == Behavior::Allow {
            p.allowed.push((e, sid));
        }
    }
    for (key, p) in prompts {
        if (p.allowed.len() as u32) < min {
            continue;
        }
        let evidence: Vec<Evidence> = p
            .allowed
            .iter()
            .take(MAX_EVIDENCE)
            .map(|(e, s)| {
                let summary = match &e.data {
                    EventData::PermissionDecided { summary, .. } => safe(summary, CLIP_NOTE),
                    _ => String::new(),
                };
                event_ev(e, s.as_ref(), &format!("approved {summary}"))
            })
            .collect();
        let sessions: Vec<SessionId> = p.allowed.iter().filter_map(|(_, s)| s.clone()).collect();
        let (_, sessions) = finish(Vec::new(), sessions);
        let key_safe = redacted(&key);
        out.push(Signal {
            id: short_id(&["friction", "permission", &key]),
            kind: SignalKind::Friction,
            summary: format!(
                "Approved {key_safe} {} times by hand (of {} prompts)",
                p.allowed.len(),
                p.decided
            ),
            detail: SignalDetail::Friction {
                friction: FrictionKind::PermissionPrompt,
                name: key_safe,
                rule: None,
                failures: p.allowed.len() as u32,
                runs: p.decided,
            },
            evidence,
            sessions,
            paths: Vec::new(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::testutil::Log;
    use crate::input::{CheckRun, UserEdit};
    use crate::text::CharEstimator;
    use serde_json::json;

    fn settings() -> AuditSettings {
        AuditSettings::default()
    }

    fn view_of(log: &Log) -> LogView<'_> {
        LogView::new(&log.events, &BTreeSet::new())
    }

    fn changeset(log: &mut Log, s: &str, cs: &str) {
        log.push(
            Some(s),
            json!({"type": "changeset_updated", "changeset_id": cs, "state": "queued", "revision": 1,
                   "head_commit": "abc", "stats": {"files": 1, "additions": 1, "deletions": 0},
                   "needs_update": false}),
        );
    }

    /// A discard is a correction only with a reason: without one the work may be
    /// settled, parked or done elsewhere, and there is nothing to learn from.
    #[test]
    fn discard_counts_only_with_a_reason() {
        let mut log = Log::new();
        log.start("s1", "C:/w/s1");
        log.tool("s1", "t1", "Edit", json!({"file_path": "C:/w/s1/research/a.py"}));
        log.turn("s1", "completed", 1000);
        changeset(&mut log, "s1", "cs-1");
        log.push(
            None,
            json!({"type": "review_recorded", "changeset_id": "cs-1",
                   "review": {"outcome": "discarded", "revision": 1, "at": "2026-11-01T00:00:00Z"}}),
        );
        log.start("s2", "C:/w/s2");
        log.tool("s2", "t2", "Edit", json!({"file_path": "C:/w/s2/research/b.py"}));
        log.turn("s2", "completed", 1000);
        changeset(&mut log, "s2", "cs-2");
        log.push(
            None,
            json!({"type": "review_recorded", "changeset_id": "cs-2",
                   "review": {"outcome": "discarded", "revision": 1, "at": "2026-11-01T00:00:00Z",
                              "summary": "Wrong approach: use the demo parser"}}),
        );
        let sigs = corrections(&view_of(&log), &Extras::default());
        assert_eq!(sigs.len(), 1, "{sigs:#?}");
        assert_eq!(sigs[0].sessions, [SessionId::from("s2")]);
        assert_eq!(sigs[0].paths, ["research/b.py"]);
        assert!(sigs[0].summary.contains("Wrong approach"), "{}", sigs[0].summary);
    }

    #[test]
    fn corrections_from_reviews_permissions_and_interrupts() {
        let mut log = Log::new();
        log.start("s1", "C:/w/s1");
        log.user("s1", "Add the parser");
        log.tool("s1", "t1", "Edit", json!({"file_path": "C:\\w\\s1\\src\\parser.rs"}));
        log.turn("s1", "completed", 1000);
        changeset(&mut log, "s1", "cs-1");
        let review = log.push(
            None,
            json!({"type": "review_recorded", "changeset_id": "cs-1",
                   "review": {"outcome": "changes_requested", "revision": 1, "at": "2026-11-01T00:00:00Z",
                              "comments": [
                                  {"path": "src/parser.rs", "line": 12, "body": "Use thiserror, not anyhow"},
                                  {"path": "src/parser.rs", "line": 40, "body": "No unwrap here"},
                                  {"path": "src/lib.rs", "body": "Export it"}]}}),
        );
        let deny = log.push(
            Some("s1"),
            json!({"type": "permission_decided", "request_id": "r1", "tool_name": "Write",
                   "summary": "Write migrations/001.sql",
                   "decision": {"behavior": "deny", "decided_by": "user", "message": "never touch migrations"}}),
        );
        // a rule denial is not a correction
        log.push(
            Some("s1"),
            json!({"type": "permission_decided", "request_id": "r2", "tool_name": "Bash",
                   "summary": "Bash: rm -rf /", "decision": {"behavior": "deny", "decided_by": "rule"}}),
        );
        log.tool("s1", "t2", "Write", json!({"file_path": "src/cli.rs"}));
        let int = log.turn("s1", "interrupted", 10);
        let redirect = log.user("s1", "Stop, keep the CLI in main.rs instead");
        log.push(Some("s1"), json!({"type": "handed_back", "summary": "Changed src/parser.rs and docs/usage.md."}));

        let v = view_of(&log);
        let extras = Extras::default();
        let sigs = corrections(&v, &extras);
        let kinds: Vec<CorrectionKind> = sigs
            .iter()
            .map(|s| match &s.detail {
                SignalDetail::Correction { correction, .. } => *correction,
                _ => panic!("not a correction"),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                CorrectionKind::ChangesRequested,
                CorrectionKind::ChangesRequested,
                CorrectionKind::PermissionDenied,
                CorrectionKind::UserEdit,
                CorrectionKind::InterruptedRedirect
            ]
        );
        // review comments grouped per path, session found through the changeset
        assert_eq!(sigs[0].paths, ["src/lib.rs"]);
        assert_eq!(sigs[1].paths, ["src/parser.rs"]);
        assert!(sigs[1].summary.contains("thiserror") && sigs[1].summary.contains("No unwrap"));
        assert_eq!(sigs[1].sessions, [SessionId::from("s1")]);
        assert_eq!(
            sigs[1].evidence[0].source,
            EvidenceSource::Event {
                session_id: Some(SessionId::from("s1")),
                seq: review
            }
        );
        // denial: path from the summary, message kept
        assert_eq!(sigs[2].paths, ["migrations/001.sql"]);
        match &sigs[2].detail {
            SignalDetail::Correction { tool, text, .. } => {
                assert_eq!(tool.as_deref(), Some("Write"));
                assert_eq!(text.as_deref(), Some("never touch migrations"));
            }
            _ => unreachable!(),
        }
        assert!(matches!(sigs[2].evidence[0].source, EvidenceSource::Event { seq, .. } if seq == deny));
        // hand-back: paths from the summary
        assert_eq!(sigs[3].paths, ["docs/usage.md", "src/parser.rs"]);
        // interruption: the files the interrupted turn edited
        assert_eq!(sigs[4].paths, ["src/cli.rs"]);
        let seqs: Vec<i64> = sigs[4]
            .evidence
            .iter()
            .map(|e| match e.source {
                EvidenceSource::Event { seq, .. } => seq,
                _ => 0,
            })
            .collect();
        assert_eq!(seqs, [int, redirect]);
        // ids are stable
        let again = corrections(&v, &extras);
        assert_eq!(
            sigs.iter().map(|s| &s.id).collect::<Vec<_>>(),
            again.iter().map(|s| &s.id).collect::<Vec<_>>()
        );
        let ids: BTreeSet<&String> = sigs.iter().map(|s| &s.id).collect();
        assert_eq!(ids.len(), sigs.len());
    }

    #[test]
    fn discarded_without_comments_uses_edited_files_and_user_edits() {
        let mut log = Log::new();
        log.start("s1", "/home/me/w1");
        log.tool("s1", "t1", "Write", json!({"file_path": "/home/me/w1/web/app.ts"}));
        changeset(&mut log, "s1", "cs-9");
        log.push(
            None,
            json!({"type": "review_recorded", "changeset_id": "cs-9",
                   "review": {"outcome": "discarded", "revision": 1, "at": "2026-11-01T00:00:00Z",
                              "summary": "Not like this"}}),
        );
        log.push(
            None,
            json!({"type": "review_recorded", "changeset_id": "cs-9",
                   "review": {"outcome": "approved", "revision": 2, "at": "2026-11-01T00:00:00Z"}}),
        );
        let v = view_of(&log);
        let extras = Extras {
            user_edits: vec![UserEdit {
                session_id: None,
                changeset_id: Some(driver_proto::ChangesetId::from("cs-9")),
                path: "web\\style.css".into(),
                start_line: Some(3),
                end_line: Some(9),
                seq: None,
                at: None,
            }],
            ..Default::default()
        };
        let sigs = corrections(&v, &extras);
        assert_eq!(sigs.len(), 2);
        assert_eq!(sigs[0].paths, ["web/app.ts"]);
        assert_eq!(sigs[1].paths, ["web/style.css"]);
        assert!(sigs[1].summary.contains("lines 3-9"));
        assert_eq!(
            sigs[1].evidence[0].source,
            EvidenceSource::Session {
                session_id: SessionId::from("s1")
            }
        );
        // excluded sessions are not mined
        let mut ex = Extras::default();
        ex.excluded_sessions.insert(SessionId::from("s1"));
        let v2 = LogView::new(&log.events, &ex.excluded_sessions);
        assert!(corrections(&v2, &ex).is_empty());
    }

    #[test]
    fn command_sequences_across_sessions() {
        let mut log = Log::new();
        for (i, s) in ["s1", "s2", "s3", "s4"].iter().enumerate() {
            log.start(s, &format!("C:/w/{s}"));
            log.bash(s, "git status");
            if i < 3 {
                log.bash(s, "cargo fmt --all && cargo clippy -p driver-core -- -D warnings");
                log.bash(s, "cargo clippy -p driver-core -- -D warnings");
                log.bash(s, &format!("cargo test -p driver-core parser_{i}"));
            }
            log.turn(s, "completed", 100);
        }
        let v = view_of(&log);
        let sigs = command_repetitions(&v, &settings(), None);
        assert!(!sigs.is_empty());
        let top = &sigs[0];
        match &top.detail {
            SignalDetail::Repetition {
                repetition,
                pattern,
                sessions,
                documented,
                ..
            } => {
                assert_eq!(*repetition, RepetitionKind::Commands);
                assert_eq!(*sessions, 3);
                assert!(!documented);
                // the longest pattern in those sessions; sub-patterns are dropped
                assert_eq!(
                    pattern,
                    &["git status", "cargo fmt --all", "cargo clippy -- -D -p", "cargo test -p"]
                );
            }
            _ => unreachable!(),
        }
        assert_eq!(top.evidence.len(), 3);
        assert!(sigs.iter().all(|s| match &s.detail {
            SignalDetail::Repetition { pattern, .. } =>
                !(pattern.len() < 4 && contains_seq(
                    &["git status".into(), "cargo fmt --all".into(), "cargo clippy -- -D -p".into(), "cargo test -p".into()],
                    pattern)),
            _ => true,
        }));
        // fewer sessions than the minimum: nothing
        let strict = AuditSettings {
            repetition_min_sessions: 4,
            ..settings()
        };
        assert!(command_repetitions(&v, &strict, None).is_empty());
    }

    #[test]
    fn re_explained_instructions() {
        let mut log = Log::new();
        let prompts = [
            "Fix the login bug. Always run the tests with cargo nextest, never plain cargo test.",
            "Please add pagination. Remember: always run tests with cargo nextest instead of cargo test!",
            "Refactor the store. And again, run the tests using cargo nextest, not cargo test.",
            "Write docs for the API.",
        ];
        for (i, p) in prompts.iter().enumerate() {
            let s = format!("s{i}");
            log.start(&s, "C:/w");
            log.user(&s, p);
        }
        let v = view_of(&log);
        let sigs = instruction_repetitions(&v, &settings(), None);
        assert_eq!(sigs.len(), 1, "{sigs:#?}");
        match &sigs[0].detail {
            SignalDetail::Repetition {
                repetition,
                sessions,
                occurrences,
                documented,
                pattern,
            } => {
                assert_eq!(*repetition, RepetitionKind::Instruction);
                assert_eq!((*sessions, *occurrences), (3, 3));
                assert!(!documented);
                assert!(pattern[0].contains("nextest"));
            }
            _ => unreachable!(),
        }
        assert_eq!(sigs[0].evidence.len(), 3);
    }

    #[test]
    fn unused_skills_mcp_servers_and_tools() {
        let mut log = Log::new();
        let mut extras = Extras {
            default_skills: Some(vec!["release".into(), "db-migrate".into()]),
            ..Default::default()
        };
        for i in 0..12 {
            let s = format!("s{i:02}");
            log.start(&s, "C:/w");
            log.push(
                Some(&s),
                json!({"type": "backend_init", "backend_session_id": format!("b{i}"),
                       "tools": ["Bash", "mcp__github__get_issue", "mcp__github__list_prs", "mcp__driver__driver"],
                       "mcp_servers": [{"name": "github", "status": "connected"},
                                        {"name": "driver", "status": "connected"},
                                        {"name": "broken", "status": "failed"}]}),
            );
            if i == 0 {
                log.tool(&s, "t", "Skill", json!({"skill": "db-migrate"}));
            }
            if i < 3 {
                log.push(
                    Some(&s),
                    json!({"type": "tool_usage", "op": "describe", "tool": "plugin.viewer.render",
                           "source": "plugin:viewer", "est_output_tokens": 300}),
                );
            }
        }
        // the last session lists only "release"
        extras
            .skills_available
            .insert(SessionId::from("s11"), vec!["release".into()]);
        let v = view_of(&log);
        let sigs = unused_weight(&v, &extras, &settings(), None, &CharEstimator);
        let names: Vec<(WeightKind, String, u32)> = sigs
            .iter()
            .map(|s| match &s.detail {
                SignalDetail::UnusedWeight {
                    weight,
                    name,
                    sessions_loaded,
                    ..
                } => (*weight, name.clone(), *sessions_loaded),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            names,
            [
                // db-migrate: used in s00, then loaded in s01..s10 (s11 does not list it)
                (WeightKind::Skill, "db-migrate".to_string(), 10),
                (WeightKind::Skill, "release".to_string(), 12),
                (WeightKind::McpServer, "github".to_string(), 12),
                (WeightKind::Tool, "plugin.viewer.render".to_string(), 3),
            ]
        );
        match &sigs[2].detail {
            SignalDetail::UnusedWeight { est_tokens, .. } => assert_eq!(*est_tokens, 2 * MCP_TOOL_EST_TOKENS),
            _ => unreachable!(),
        }
        // using the server resets its count
        log.tool("s11", "t9", "mcp__github__get_issue", json!({}));
        let v = view_of(&log);
        let sigs = unused_weight(&v, &extras, &settings(), None, &CharEstimator);
        assert!(sigs
            .iter()
            .all(|s| !matches!(&s.detail, SignalDetail::UnusedWeight { weight: WeightKind::McpServer, sessions_loaded, .. } if *sessions_loaded > 11)));
    }

    #[test]
    fn friction_from_checks_and_prompts() {
        let mut log = Log::new();
        log.start("s1", "C:/w");
        let mut seqs = Vec::new();
        for i in 0..4 {
            seqs.push(log.push(
                Some("s1"),
                json!({"type": "permission_decided", "request_id": format!("r{i}"), "tool_name": "Bash",
                       "summary": format!("Bash: cargo test -p core test_{i}"),
                       "decision": {"behavior": "allow", "decided_by": "user"}}),
            ));
        }
        log.push(
            Some("s1"),
            json!({"type": "permission_decided", "request_id": "r9", "tool_name": "Bash",
                   "summary": "Bash: cargo test -p core", "decision": {"behavior": "deny", "decided_by": "user"}}),
        );
        for i in 0..2 {
            log.push(
                Some("s1"),
                json!({"type": "permission_decided", "request_id": format!("w{i}"), "tool_name": "Write",
                       "summary": format!("Write src/f{i}.rs"),
                       "decision": {"behavior": "allow", "decided_by": "user"}}),
            );
        }
        let run = |status: CheckStatus, seq: Option<i64>| CheckRun {
            check: "no-todo.ps1".into(),
            rule: Some("no TODO comments".into()),
            status,
            session_id: Some(SessionId::from("s1")),
            changeset_id: None,
            seq,
            at: None,
            message: "src/a.rs:3: TODO found; token=sk-abcdefghijklmnopqrstuvwxyz123456".into(),
        };
        let extras = Extras {
            check_runs: vec![
                run(CheckStatus::Failed, Some(2)),
                run(CheckStatus::Passed, None),
                run(CheckStatus::Failed, None),
                run(CheckStatus::TimedOut, Some(3)),
                run(CheckStatus::Skipped, None),
            ],
            ..Default::default()
        };
        let v = view_of(&log);
        let sigs = friction(&v, &extras, &settings());
        assert_eq!(sigs.len(), 2, "{sigs:#?}");
        match &sigs[0].detail {
            SignalDetail::Friction {
                friction, failures, runs, ..
            } => {
                assert_eq!(*friction, FrictionKind::CheckFailing);
                assert_eq!((*failures, *runs), (3, 4));
            }
            _ => unreachable!(),
        }
        assert!(sigs[0].evidence.iter().all(|e| !e.note.contains("sk-abcdef")));
        match &sigs[1].detail {
            SignalDetail::Friction {
                friction,
                name,
                failures,
                runs,
                ..
            } => {
                assert_eq!(*friction, FrictionKind::PermissionPrompt);
                assert_eq!(name, "Bash: cargo test -p");
                assert_eq!((*failures, *runs), (4, 5));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn summaries_and_paths() {
        assert_eq!(
            parse_permission_summary("Bash", "Bash: npm run build"),
            SummaryTarget::Command("npm run build".into())
        );
        assert_eq!(
            parse_permission_summary("Edit", "Edit src/a b.rs"),
            SummaryTarget::Path("src/a b.rs".into())
        );
        assert_eq!(
            parse_permission_summary("WebFetch", "WebFetch https://docs.rs/x"),
            SummaryTarget::Url("https://docs.rs/x".into())
        );
        assert_eq!(parse_permission_summary("Task", "Task"), SummaryTarget::None);
        assert_eq!(permission_key("WebFetch", "WebFetch https://docs.rs/x/y"), "WebFetch: docs.rs");
        assert_eq!(permission_key("Edit", "Edit src/a.rs"), "Edit");
        assert_eq!(command_head("cargo test -p"), "cargo test");
        assert_eq!(command_head("npm run build"), "npm run build");
        assert_eq!(
            paths_in_text("I renamed `src/old.rs` to src/new.rs, e.g. see README.md. Then 3.5 tests."),
            ["README.md", "src/new.rs", "src/old.rs"]
        );
        assert_eq!(mcp_tool_prefix("my server.x"), "mcp__my_server_x__");
    }
}
