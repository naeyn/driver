//! Hints (inbox suggestions to run an audit) and the persisted audit state that
//! keeps them and proposals from repeating.
//!
//! Triggers:
//! * a **correction** on a path that a guideline, skill or check covers
//!   ([`Coverage`]: `applies_to` globs, else the paths its text mentions). The manual
//!   guide is left out: it is for people working by hand and never reaches an agent,
//!   so a correction of an agent says nothing about it;
//! * **dead references** in the instructions;
//! * a **session count**: every `hint_every_sessions` finished sessions since the last
//!   such hint or audit.
//!
//! A hint has a stable id per trigger and subject. It is raised only when it carries
//! evidence that no earlier hint with the same id showed ([`AuditState::shown`]).
//!
//! **Rejected proposals.** A rejected proposal is remembered by its fingerprint
//! (target and action) with the evidence it cited and the log position at rejection.
//! A later proposal with the same fingerprint is allowed only with *new evidence*:
//! an evidence item whose key ([`evidence_key`]) the rejected proposal did not cite,
//! and which, when it is a log event, comes after the rejection (`seq >
//! last_seq`). Re-citing old events in a different combination does not count.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use driver_proto::audit::{
    AuditSettings, Evidence, EvidenceSource, Hint, HintTrigger, InstructionKind, InstructionRef,
    Proposal, Signal, SignalKind,
};
use driver_proto::{SessionId, Timestamp};
use serde::{Deserialize, Serialize};

use crate::fsutil::atomic_write;
use crate::instructions::Coverage;
use crate::text::{clip, short_id};

/// Current [`AuditState`] format.
pub const STATE_VERSION: u32 = 1;
/// Evidence items kept per hint.
pub const MAX_HINT_EVIDENCE: usize = 50;
/// Evidence keys remembered per hint id (oldest dropped first by key order).
pub const MAX_SHOWN_KEYS: usize = 5_000;

fn state_version() -> u32 {
    STATE_VERSION
}

/// What a rejection remembers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedRecord {
    pub proposal_id: String,
    #[serde(default)]
    pub rejected_at: Timestamp,
    /// [`evidence_key`]s the rejected proposal(s) cited.
    #[serde(default)]
    pub evidence: BTreeSet<String>,
    /// Last event-log seq at the (latest) rejection.
    #[serde(default)]
    pub last_seq: i64,
    /// How many proposals with this fingerprint were rejected.
    #[serde(default)]
    pub count: u32,
}

/// Persisted per project as `<appdata>/projects/<id>/audit-state.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditState {
    #[serde(default = "state_version")]
    pub version: u32,
    /// Last event-log seq an audit ran at (0: never). Correction hints only count
    /// signals with log evidence after it.
    #[serde(default)]
    pub last_audit_seq: i64,
    /// Finished-session count at the last session-count hint or audit.
    #[serde(default)]
    pub sessions_at_last_count_hint: u64,
    /// Hint id → evidence keys already shown in a hint with that id.
    #[serde(default)]
    pub shown: BTreeMap<String, BTreeSet<String>>,
    /// Proposal fingerprint → rejection record.
    #[serde(default)]
    pub rejected: BTreeMap<String, RejectedRecord>,
}

impl Default for AuditState {
    fn default() -> Self {
        AuditState {
            version: STATE_VERSION,
            last_audit_seq: 0,
            sessions_at_last_count_hint: 0,
            shown: BTreeMap::new(),
            rejected: BTreeMap::new(),
        }
    }
}

/// A stable string for one evidence source (the note is not part of it).
pub fn evidence_key(s: &EvidenceSource) -> String {
    match s {
        EvidenceSource::Event { seq, .. } => format!("event:{seq}"),
        EvidenceSource::Session { session_id } => format!("session:{}", session_id.as_str()),
        EvidenceSource::CliSession {
            cli_session_id,
            line,
            uuid,
        } => format!(
            "cli:{cli_session_id}:{}:{}",
            line.map(|l| l.to_string()).unwrap_or_default(),
            uuid.as_deref().unwrap_or("")
        ),
        EvidenceSource::File { path, line } => {
            format!("file:{path}:{}", line.map(|l| l.to_string()).unwrap_or_default())
        }
        EvidenceSource::ReferenceFile { repo, path, line } => format!(
            "ref:{repo}:{path}:{}",
            line.map(|l| l.to_string()).unwrap_or_default()
        ),
        EvidenceSource::Check { check } => format!("check:{check}"),
        #[allow(unreachable_patterns)]
        _ => format!("other:{s:?}"),
    }
}

impl AuditState {
    /// Read the state; a missing file is the default state. A file that does not
    /// parse is an error (the caller decides whether to start over).
    pub fn load(path: &Path) -> io::Result<AuditState> {
        match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(AuditState::default()),
            Err(e) => Err(e),
        }
    }

    /// Write the state atomically (creating the parent folder).
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        atomic_write(path, &bytes)
    }

    /// Remember a rejected proposal: its fingerprint, cited evidence and the log
    /// position (`log_last_seq`) at rejection. Repeated rejections merge.
    pub fn record_rejection(&mut self, proposal: &Proposal, log_last_seq: i64) {
        let r = self.rejected.entry(proposal.fingerprint.clone()).or_default();
        r.proposal_id = proposal.id.clone();
        r.rejected_at = proposal.decided.clone().unwrap_or_else(|| r.rejected_at.clone());
        r.evidence
            .extend(proposal.evidence.iter().map(|e| evidence_key(&e.source)));
        r.last_seq = r.last_seq.max(log_last_seq);
        r.count += 1;
    }

    /// Evidence items that count as new against the rejection of `fingerprint`
    /// (all of them when nothing with that fingerprint was rejected).
    pub fn new_evidence<'e>(&self, fingerprint: &str, evidence: &'e [Evidence]) -> Vec<&'e Evidence> {
        let Some(r) = self.rejected.get(fingerprint) else {
            return evidence.iter().collect();
        };
        let mut seen = BTreeSet::new();
        evidence
            .iter()
            .filter(|e| {
                let k = evidence_key(&e.source);
                if r.evidence.contains(&k) || !seen.insert(k) {
                    return false;
                }
                match &e.source {
                    EvidenceSource::Event { seq, .. } => *seq > r.last_seq,
                    _ => true,
                }
            })
            .collect()
    }

    /// May a proposal with this fingerprint and evidence be raised?
    pub fn allows(&self, fingerprint: &str, evidence: &[Evidence]) -> bool {
        !self.new_evidence(fingerprint, evidence).is_empty()
    }

    /// Record that these hints were shown (their evidence is no longer new; a
    /// session-count hint restarts the count).
    pub fn mark_shown(&mut self, hints: &[Hint]) {
        for h in hints {
            if let HintTrigger::SessionCount { sessions } = &h.trigger {
                self.sessions_at_last_count_hint = self.sessions_at_last_count_hint.max(*sessions);
            }
            let set = self.shown.entry(h.id.clone()).or_default();
            set.extend(h.evidence.iter().map(|e| evidence_key(&e.source)));
            while set.len() > MAX_SHOWN_KEYS {
                let first = set.iter().next().cloned();
                match first {
                    Some(f) => set.remove(&f),
                    None => break,
                };
            }
        }
    }

    /// Record that an audit ran: the session count restarts, and corrections before
    /// `log_last_seq` no longer trigger hints.
    pub fn record_audit(&mut self, finished_sessions: u64, log_last_seq: i64) {
        self.sessions_at_last_count_hint = self.sessions_at_last_count_hint.max(finished_sessions);
        self.last_audit_seq = self.last_audit_seq.max(log_last_seq);
    }
}

/// Inputs of [`compute_hints`].
pub struct HintInput<'a> {
    pub signals: &'a [Signal],
    pub coverage: &'a Coverage,
    /// Finished work sessions (audit and init sessions excluded), oldest first.
    pub finished_sessions: &'a [SessionId],
    pub settings: &'a AuditSettings,
    pub now: Timestamp,
}

fn kind_label(k: InstructionKind) -> &'static str {
    match k {
        InstructionKind::Guideline => "guideline",
        InstructionKind::Skill => "skill",
        InstructionKind::Check => "check",
        InstructionKind::ManualGuide => "manual guide",
        InstructionKind::WorkingAgreement => "working agreement",
        #[allow(unreachable_patterns)]
        _ => "instruction",
    }
}

/// `guideline rust, skill release`.
pub fn describe_refs(refs: &[InstructionRef]) -> String {
    refs.iter()
        .map(|r| match r.kind {
            InstructionKind::ManualGuide => "the manual guide".to_string(),
            k => format!("{} {}", kind_label(k), r.name),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn dedupe_evidence(items: impl IntoIterator<Item = Evidence>) -> Vec<Evidence> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for e in items {
        if seen.insert(evidence_key(&e.source)) {
            out.push(e);
        }
    }
    out
}

fn count_new(state: &AuditState, id: &str, evidence: &[Evidence]) -> u32 {
    let shown = state.shown.get(id);
    evidence
        .iter()
        .filter(|e| !shown.is_some_and(|s| s.contains(&evidence_key(&e.source))))
        .count() as u32
}

/// Signal has log evidence after the last audit (or no log evidence at all).
fn after_audit(s: &Signal, last_audit_seq: i64) -> bool {
    let mut any_event = false;
    for e in &s.evidence {
        if let EvidenceSource::Event { seq, .. } = e.source {
            any_event = true;
            if seq > last_audit_seq {
                return true;
            }
        }
    }
    !any_event
}

/// Hints to raise now: those with evidence not shown before. Pure; call
/// [`AuditState::mark_shown`] with the hints actually posted.
pub fn compute_hints(input: &HintInput<'_>, state: &AuditState) -> Vec<Hint> {
    let mut out = Vec::new();

    // corrections on covered paths, grouped by the set of covering instructions; each
    // group keeps why its instructions cover the paths (the mentioning line)
    type Group<'s> = (Vec<&'s Signal>, BTreeSet<String>);
    let mut groups: BTreeMap<Vec<InstructionRef>, Group<'_>> = BTreeMap::new();
    for s in input.signals {
        if s.kind != SignalKind::Correction || !after_audit(s, state.last_audit_seq) {
            continue;
        }
        let mut refs: BTreeSet<InstructionRef> = BTreeSet::new();
        let mut why: BTreeSet<String> = BTreeSet::new();
        for p in &s.paths {
            for c in input.coverage.covering_why(p) {
                if c.instruction.kind == InstructionKind::ManualGuide {
                    continue;
                }
                refs.insert(c.instruction);
                why.insert(c.why);
            }
        }
        if refs.is_empty() {
            continue;
        }
        let g = groups.entry(refs.into_iter().collect()).or_default();
        g.0.push(s);
        g.1.extend(why);
    }
    for (refs, (sigs, why)) in groups {
        let key: Vec<String> = refs
            .iter()
            .map(|r| format!("{}:{}", kind_label(r.kind), r.name))
            .collect();
        let mut parts = vec!["hint", "correction"];
        parts.extend(key.iter().map(String::as_str));
        let id = short_id(&parts);
        let evidence: Vec<Evidence> = dedupe_evidence(sigs.iter().flat_map(|s| s.evidence.iter().cloned()))
            .into_iter()
            .take(MAX_HINT_EVIDENCE)
            .collect();
        let new = count_new(state, &id, &evidence);
        if new == 0 {
            continue;
        }
        let paths: BTreeSet<&String> = sigs.iter().flat_map(|s| s.paths.iter()).collect();
        let path_list: Vec<&str> = paths.iter().take(5).map(|p| p.as_str()).collect();
        let who = describe_refs(&refs);
        let (is, it) = if refs.len() == 1 { ("is", "it") } else { ("are", "they") };
        out.push(Hint {
            id,
            trigger: HintTrigger::Correction {
                covered_by: refs.clone(),
            },
            title: format!("Corrections on files {who} {is} about"),
            summary: format!(
                "{} correction{} ({new} new evidence) on {}{}. Latest: {}. {who} {is} about these files ({}{}), so {it} may need updating; an audit can check.",
                sigs.len(),
                if sigs.len() == 1 { "" } else { "s" },
                path_list.join(", "),
                if paths.len() > 5 { ", …" } else { "" },
                clip(sigs.last().map(|s| s.summary.as_str()).unwrap_or(""), 200),
                why.iter().take(3).cloned().collect::<Vec<_>>().join("; "),
                if why.len() > 3 { "; …" } else { "" },
            ),
            evidence,
            signal_ids: sigs.iter().map(|s| s.id.clone()).collect(),
            new_evidence: new,
            raised_at: input.now.clone(),
        });
    }

    // dead references, one grouped hint
    let dead: Vec<&Signal> = input
        .signals
        .iter()
        .filter(|s| s.kind == SignalKind::DeadReference)
        .collect();
    if !dead.is_empty() {
        let id = short_id(&["hint", "dead-reference"]);
        let evidence: Vec<Evidence> = dedupe_evidence(dead.iter().flat_map(|s| s.evidence.iter().cloned()))
            .into_iter()
            .take(MAX_HINT_EVIDENCE)
            .collect();
        let new = count_new(state, &id, &evidence);
        if new > 0 {
            let files: BTreeSet<&String> = dead.iter().flat_map(|s| s.paths.iter()).collect();
            out.push(Hint {
                id,
                trigger: HintTrigger::DeadReference,
                title: format!(
                    "{} dead reference{} in the instructions",
                    dead.len(),
                    if dead.len() == 1 { "" } else { "s" }
                ),
                summary: format!(
                    "{} name{} things that no longer exist ({new} new). First: {}",
                    files.iter().take(5).map(|f| f.as_str()).collect::<Vec<_>>().join(", "),
                    if files.len() == 1 { "s" } else { "" },
                    clip(&dead[0].summary, 200)
                ),
                evidence,
                signal_ids: dead.iter().map(|s| s.id.clone()).collect(),
                new_evidence: new,
                raised_at: input.now.clone(),
            });
        }
    }

    // session count
    let every = input.settings.hint_every_sessions as u64;
    let total = input.finished_sessions.len() as u64;
    if every > 0 && total >= state.sessions_at_last_count_hint + every {
        let since = (total - state.sessions_at_last_count_hint) as usize;
        let recent = &input.finished_sessions[input.finished_sessions.len() - since..];
        let evidence: Vec<Evidence> = recent
            .iter()
            .rev()
            .take(MAX_HINT_EVIDENCE)
            .rev()
            .map(|s| Evidence {
                source: EvidenceSource::Session { session_id: s.clone() },
                note: "finished session".into(),
            })
            .collect();
        let mut by_kind: BTreeMap<SignalKind, usize> = BTreeMap::new();
        for s in input.signals {
            *by_kind.entry(s.kind).or_default() += 1;
        }
        let counts: Vec<String> = by_kind
            .iter()
            .map(|(k, n)| {
                let label = match k {
                    SignalKind::Correction => "corrections",
                    SignalKind::Repetition => "repetitions",
                    SignalKind::UnusedWeight => "unused items",
                    SignalKind::DeadReference => "dead references",
                    SignalKind::Friction => "friction points",
                    #[allow(unreachable_patterns)]
                    _ => "other signals",
                };
                format!("{n} {label}")
            })
            .collect();
        // the id names the count so each milestone is its own hint
        let id = short_id(&["hint", "sessions", &total.to_string()]);
        out.push(Hint {
            id,
            trigger: HintTrigger::SessionCount { sessions: total },
            title: format!("{since} sessions since the last audit"),
            summary: if counts.is_empty() {
                format!("{since} sessions finished since the last audit. Run an audit to review the instructions.")
            } else {
                format!(
                    "{since} sessions finished since the last audit; signals so far: {}.",
                    counts.join(", ")
                )
            },
            new_evidence: evidence.len() as u32,
            evidence,
            signal_ids: input.signals.iter().take(100).map(|s| s.id.clone()).collect(),
            raised_at: input.now.clone(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instructions::{DocFile, InstructionDoc, InstructionSet};
    use crate::deadref::TextMode;
    use driver_proto::audit::{
        ContextCost, CorrectionKind, ProposalAction, ProposalContent, ProposalOrigin, ProposalState,
        ProposalTarget, ReferenceKind, SignalDetail,
    };

    fn ev(seq: i64) -> Evidence {
        Evidence {
            source: EvidenceSource::Event {
                session_id: Some(SessionId::from("s1")),
                seq,
            },
            note: String::new(),
        }
    }

    fn correction(id: &str, path: &str, seq: i64) -> Signal {
        Signal {
            id: id.into(),
            kind: SignalKind::Correction,
            summary: format!("Review requested changes on {path}"),
            detail: SignalDetail::Correction {
                correction: CorrectionKind::ChangesRequested,
                path: Some(path.into()),
                tool: None,
                text: None,
            },
            evidence: vec![ev(seq)],
            sessions: vec![SessionId::from("s1")],
            paths: vec![path.into()],
        }
    }

    fn dead(file: &str, reference: &str) -> Signal {
        Signal {
            id: short_id(&["dead", file, reference]),
            kind: SignalKind::DeadReference,
            summary: format!("{file}:3 names {reference}"),
            detail: SignalDetail::DeadReference {
                file: file.into(),
                line: 3,
                reference: reference.into(),
                reference_kind: ReferenceKind::Path,
                reason: "does not exist".into(),
                suggestion: None,
            },
            evidence: vec![Evidence {
                source: EvidenceSource::File {
                    path: file.into(),
                    line: Some(3),
                },
                note: String::new(),
            }],
            sessions: vec![],
            paths: vec![file.into()],
        }
    }

    fn coverage() -> Coverage {
        let set = InstructionSet {
            docs: vec![
                InstructionDoc {
                    kind: InstructionKind::Guideline,
                    name: "rust".into(),
                    files: vec![],
                    applies_to: vec!["crates/**/*.rs".into()],
                    description: None,
                    rule: None,
                    problems: vec![],
                },
                InstructionDoc {
                    kind: InstructionKind::Guideline,
                    name: "web".into(),
                    files: vec![DocFile {
                        path: ".driver/guidelines/web.md".into(),
                        base_dir: ".driver/guidelines".into(),
                        text: "Components live in `web/src/components/`.".into(),
                        mode: TextMode::Prose,
                    }],
                    applies_to: vec![],
                    description: None,
                    rule: None,
                    problems: vec![],
                },
            ],
            checks_toml: None,
        };
        Coverage::build(&set, None)
    }

    fn sessions(n: usize) -> Vec<SessionId> {
        (0..n).map(|i| SessionId::from(format!("s{i}").as_str())).collect()
    }

    /// The manual guide never reaches an agent, so corrections on files it mentions
    /// raise no hint; a guideline that mentions them does, saying which line matched.
    #[test]
    fn correction_hint_skips_the_manual_guide_and_says_why() {
        let set = InstructionSet {
            docs: vec![
                InstructionDoc {
                    kind: InstructionKind::ManualGuide,
                    name: "manual".into(),
                    files: vec![DocFile {
                        path: ".driver/manual.md".into(),
                        base_dir: ".driver".into(),
                        text: "# Layout\n\n- `research/`: experiments\n- `web/src/components/`: UI\n".into(),
                        mode: TextMode::Prose,
                    }],
                    applies_to: vec![],
                    description: None,
                    rule: None,
                    problems: vec![],
                },
                InstructionDoc {
                    kind: InstructionKind::Guideline,
                    name: "web".into(),
                    files: vec![DocFile {
                        path: ".driver/guidelines/web.md".into(),
                        base_dir: ".driver/guidelines".into(),
                        text: "Intro.\n\nComponents live in `web/src/components/`.".into(),
                        mode: TextMode::Prose,
                    }],
                    applies_to: vec![],
                    description: None,
                    rule: None,
                    problems: vec![],
                },
            ],
            checks_toml: None,
        };
        let cov = Coverage::build(&set, None);
        let settings = AuditSettings::default();
        let signals = vec![
            correction("c1", "research/a.py", 5),
            correction("c2", "web/src/components/B.tsx", 6),
        ];
        let input = HintInput {
            signals: &signals,
            coverage: &cov,
            finished_sessions: &sessions(2),
            settings: &settings,
            now: "2026-11-23T00:00:00Z".into(),
        };
        let hints = compute_hints(&input, &AuditState::default());
        assert_eq!(hints.len(), 1, "{hints:#?}");
        let h = &hints[0];
        assert_eq!(h.signal_ids, ["c2"]);
        match &h.trigger {
            HintTrigger::Correction { covered_by } => {
                assert_eq!(covered_by.len(), 1);
                assert_eq!(covered_by[0].kind, InstructionKind::Guideline);
            }
            t => panic!("{t:?}"),
        }
        assert_eq!(h.title, "Corrections on files guideline web is about");
        assert!(
            h.summary.contains("`.driver/guidelines/web.md` line 3 mentions `web/src/components/`"),
            "{}",
            h.summary
        );
        assert!(h.summary.contains("may need updating"), "{}", h.summary);
    }

    #[test]
    fn correction_hint_needs_coverage_and_new_evidence() {
        let cov = coverage();
        let settings = AuditSettings::default();
        let signals = vec![
            correction("c1", "crates/core/src/a.rs", 5),
            correction("c2", "web/src/components/B.tsx", 6),
            correction("c3", "README.md", 7),
            correction("c4", "crates/core/src/b.rs", 8),
        ];
        let mut state = AuditState::default();
        let input = HintInput {
            signals: &signals,
            coverage: &cov,
            finished_sessions: &sessions(3),
            settings: &settings,
            now: "2026-11-17T00:00:00Z".into(),
        };
        let hints = compute_hints(&input, &state);
        assert_eq!(hints.len(), 2, "{hints:#?}");
        let rust = hints
            .iter()
            .find(|h| matches!(&h.trigger, HintTrigger::Correction { covered_by } if covered_by[0].name == "rust"))
            .unwrap();
        assert_eq!(rust.signal_ids, ["c1", "c4"]);
        assert_eq!(rust.new_evidence, 2);
        assert!(rust.title.contains("guideline rust"));
        let web = hints.iter().find(|h| h.id != rust.id).unwrap();
        assert_eq!(web.signal_ids, ["c2"]);

        // shown once: not raised again without new evidence
        state.mark_shown(&hints);
        assert!(compute_hints(&input, &state).is_empty());

        // a new correction raises the rust hint again, counting only the new item
        let mut more = signals.clone();
        more.push(correction("c5", "crates/x/src/c.rs", 9));
        let input2 = HintInput {
            signals: &more,
            ..input
        };
        let hints2 = compute_hints(&input2, &state);
        assert_eq!(hints2.len(), 1);
        assert_eq!(hints2[0].id, rust.id);
        assert_eq!(hints2[0].new_evidence, 1);
        assert_eq!(hints2[0].evidence.len(), 3);

        // after an audit, older corrections no longer count
        state.record_audit(3, 9);
        assert!(compute_hints(&input2, &state).is_empty());
    }

    #[test]
    fn session_count_hint_every_n_sessions() {
        let cov = Coverage::default();
        let settings = AuditSettings::default();
        let mut state = AuditState::default();
        let nine = sessions(9);
        let input = HintInput {
            signals: &[],
            coverage: &cov,
            finished_sessions: &nine,
            settings: &settings,
            now: "t".into(),
        };
        assert!(compute_hints(&input, &state).is_empty());
        let ten = sessions(10);
        let input = HintInput {
            finished_sessions: &ten,
            ..input
        };
        let hints = compute_hints(&input, &state);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].trigger, HintTrigger::SessionCount { sessions: 10 });
        assert_eq!(hints[0].evidence.len(), 10);
        assert!(hints[0].title.starts_with("10 sessions"));
        state.mark_shown(&hints);
        assert_eq!(state.sessions_at_last_count_hint, 10);
        assert!(compute_hints(&input, &state).is_empty());
        let nineteen = sessions(19);
        assert!(compute_hints(
            &HintInput {
                finished_sessions: &nineteen,
                ..input
            },
            &state
        )
        .is_empty());
        let twenty = sessions(20);
        let h = compute_hints(
            &HintInput {
                finished_sessions: &twenty,
                signals: &[],
                coverage: &cov,
                settings: &settings,
                now: "t".into(),
            },
            &state,
        );
        assert_eq!(h.len(), 1);
        assert_ne!(h[0].id, hints[0].id);
        // 0 disables
        let off = AuditSettings {
            hint_every_sessions: 0,
            ..AuditSettings::default()
        };
        let input = HintInput {
            signals: &[],
            coverage: &cov,
            finished_sessions: &twenty,
            settings: &off,
            now: "t".into(),
        };
        assert!(compute_hints(&input, &AuditState::default()).is_empty());
    }

    #[test]
    fn dead_reference_hint_grouped_and_deduped() {
        let cov = Coverage::default();
        let settings = AuditSettings::default();
        let mut state = AuditState::default();
        let signals = vec![
            dead(".driver/guidelines/web.md", "web/src/old.ts"),
            dead(".driver/manual.md", "docs/gone.md"),
        ];
        let input = HintInput {
            signals: &signals,
            coverage: &cov,
            finished_sessions: &[],
            settings: &settings,
            now: "t".into(),
        };
        let hints = compute_hints(&input, &state);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].trigger, HintTrigger::DeadReference);
        assert_eq!(hints[0].evidence.len(), 2);
        assert!(hints[0].title.starts_with("2 dead references"));
        state.mark_shown(&hints);
        assert!(compute_hints(&input, &state).is_empty());
        let more = vec![signals[0].clone(), dead("CLAUDE.md", "x/y.rs")];
        let h = compute_hints(
            &HintInput {
                signals: &more,
                ..input
            },
            &state,
        );
        assert_eq!(h[0].new_evidence, 1);
    }

    fn proposal(evidence: Vec<Evidence>) -> Proposal {
        Proposal {
            id: "p-1".into(),
            created: "t".into(),
            title: "Add rule".into(),
            rationale: String::new(),
            target: ProposalTarget::Guideline { name: "rust".into() },
            action: ProposalAction::Edit,
            content: ProposalContent::None,
            evidence,
            cost: ContextCost::default(),
            origin: ProposalOrigin::Automatic { reason: "t".into() },
            state: ProposalState::Rejected,
            base_hash: None,
            fingerprint: "guideline:rust:edit".into(),
            edited_content: None,
            decided: Some("2026-11-17T00:00:00Z".into()),
            decision_note: None,
            applied: None,
        }
    }

    #[test]
    fn rejected_proposals_need_new_evidence() {
        let mut state = AuditState::default();
        assert!(state.allows("guideline:rust:edit", &[ev(1)]));
        state.record_rejection(&proposal(vec![ev(3), ev(5)]), 10);
        let fp = "guideline:rust:edit";
        // same evidence, or other events from before the rejection: refused
        assert!(!state.allows(fp, &[ev(3), ev(5)]));
        assert!(!state.allows(fp, &[ev(3), ev(7)]));
        assert!(!state.allows(fp, &[]));
        // an event after the rejection: allowed
        assert!(state.allows(fp, &[ev(3), ev(11)]));
        assert_eq!(state.new_evidence(fp, &[ev(3), ev(11), ev(11)]).len(), 1);
        // a new file location counts; a cited one does not
        let file = |line| Evidence {
            source: EvidenceSource::File {
                path: "a.md".into(),
                line: Some(line),
            },
            note: "x".into(),
        };
        assert!(state.allows(fp, &[file(1)]));
        state.record_rejection(&proposal(vec![file(1)]), 12);
        assert!(!state.allows(fp, &[file(1), ev(11)]));
        assert_eq!(state.rejected[fp].count, 2);
        // other fingerprints are unaffected
        assert!(state.allows("guideline:rust:remove", &[ev(3)]));
    }

    #[test]
    fn state_roundtrip_and_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projects/p1/audit-state.json");
        assert_eq!(AuditState::load(&path).unwrap(), AuditState::default());
        let mut s = AuditState::default();
        s.record_rejection(&proposal(vec![ev(1)]), 4);
        s.record_audit(10, 20);
        s.save(&path).unwrap();
        assert_eq!(AuditState::load(&path).unwrap(), s);
        // older/partial files load with defaults
        std::fs::write(&path, br#"{"rejected": {}}"#).unwrap();
        assert_eq!(AuditState::load(&path).unwrap().version, STATE_VERSION);
        std::fs::write(&path, b"not json").unwrap();
        assert!(AuditState::load(&path).is_err());
        assert_eq!(
            evidence_key(&EvidenceSource::CliSession {
                cli_session_id: "abc".into(),
                line: Some(4),
                uuid: None
            }),
            "cli:abc:4:"
        );
        assert_eq!(
            evidence_key(&EvidenceSource::Check { check: "x.ps1".into() }),
            "check:x.ps1"
        );
    }
}
