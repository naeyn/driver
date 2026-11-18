//! Proposals and plugin activation requests, as shown to the user: labels, the diff of a proposed
//! change, the context-cost line, and the capability diff of a re-approval. Pure; unit tested.

use driver_proto::audit::{ContextCost, Evidence, EvidenceSource, InstructionKind, ProposalAction, ProposalContent, ProposalTarget, TextEdit};
use driver_proto::gateway::PluginCapabilities;

/// "Skill windows-long-paths", "Guideline testing", "Check no-todo.ps1", ...
pub fn instruction_kind(k: InstructionKind) -> &'static str {
    match k {
        InstructionKind::Guideline => "guideline",
        InstructionKind::Skill => "skill",
        InstructionKind::Check => "check",
        InstructionKind::ManualGuide => "manual guide",
        InstructionKind::WorkingAgreement => "working agreement",
    }
}

pub fn target_label(t: &ProposalTarget) -> String {
    match t {
        ProposalTarget::Skill { name } => format!("Skill {name}"),
        ProposalTarget::Guideline { name } => format!("Guideline {name}"),
        ProposalTarget::Check { name } => format!("Check {name}"),
        ProposalTarget::ManualGuide => "Manual guide".into(),
        ProposalTarget::WorkingAgreement => "Working agreement".into(),
    }
}

pub fn action_label(a: ProposalAction) -> &'static str {
    match a {
        ProposalAction::Add => "Add",
        ProposalAction::Edit => "Edit",
        ProposalAction::Remove => "Remove",
    }
}

/// One line for lists: "Add · Skill windows-long-paths · +38 tokens (est.)".
pub fn subtitle(action: ProposalAction, target: &ProposalTarget, cost: &ContextCost) -> String {
    format!("{} · {} · {}", action_label(action), target_label(target), delta_label(cost.delta_tokens))
}

/// "+38 tokens (est.)", "−120 tokens (est.)", "no change".
pub fn delta_label(delta: i64) -> String {
    match delta {
        0 => "no context change".into(),
        d if d > 0 => format!("+{d} tokens (est.)"),
        d => format!("\u{2212}{} tokens (est.)", -d),
    }
}

/// The full cost sentence, always labelled as an estimate.
pub fn cost_line(cost: &ContextCost) -> String {
    format!(
        "Standing context per session: {} \u{2192} {} tokens ({}). Estimate: counted with a tokenizer approximation, not the model's.",
        cost.before_tokens,
        cost.after_tokens,
        match cost.delta_tokens {
            0 => "unchanged".to_string(),
            d if d > 0 => format!("+{d}"),
            d => format!("\u{2212}{}", -d),
        }
    )
}

/// Applies exact replacements in order. `Err(i)`: edit `i` did not match exactly once.
pub fn apply_edits(base: &str, edits: &[TextEdit]) -> Result<String, usize> {
    let mut text = base.to_string();
    for (i, e) in edits.iter().enumerate() {
        if e.old.is_empty() || text.matches(&e.old).count() != 1 {
            return Err(i);
        }
        text = text.replacen(&e.old, &e.new, 1);
    }
    Ok(text)
}

/// The text a proposal leaves behind, when it can be known: `None` for a patch whose base is not
/// known (or does not match), and for agreement proposals (rules, not text).
pub fn resulting_text(content: &ProposalContent, base: Option<&str>) -> Option<String> {
    match content {
        ProposalContent::None => Some(String::new()),
        ProposalContent::Full { text, .. } => Some(text.clone()),
        ProposalContent::Patch { edits } => base.and_then(|b| apply_edits(b, edits).ok()),
        ProposalContent::Agreement { .. } => None,
    }
}

/// Unified-style diff text for `diff_block` (lines prefixed with ' ', '+', '-', and "@@" hunk
/// separators), showing `context` unchanged lines around changes.
pub fn line_diff(old: &str, new: &str, context: usize) -> String {
    let a: Vec<&str> = if old.is_empty() { Vec::new() } else { old.lines().collect() };
    let b: Vec<&str> = if new.is_empty() { Vec::new() } else { new.lines().collect() };
    let ops = diff_ops(&a, &b);
    // Mark which ops are within `context` of a change.
    let changed: Vec<bool> = ops.iter().map(|o| !matches!(o, Op::Same(_))).collect();
    if !changed.iter().any(|c| *c) {
        return String::new();
    }
    let mut keep = vec![false; ops.len()];
    for (i, c) in changed.iter().enumerate() {
        if *c {
            let lo = i.saturating_sub(context);
            let hi = (i + context + 1).min(ops.len());
            for k in keep.iter_mut().take(hi).skip(lo) {
                *k = true;
            }
        }
    }
    let mut out = String::new();
    let (mut ai, mut bi) = (1usize, 1usize);
    let mut in_hunk = false;
    for (i, op) in ops.iter().enumerate() {
        if keep[i] {
            if !in_hunk {
                out.push_str(&format!("@@ -{ai} +{bi} @@\n"));
                in_hunk = true;
            }
            match op {
                Op::Same(l) => out.push_str(&format!(" {l}\n")),
                Op::Del(l) => out.push_str(&format!("-{l}\n")),
                Op::Add(l) => out.push_str(&format!("+{l}\n")),
            }
        } else {
            in_hunk = false;
        }
        match op {
            Op::Same(_) => {
                ai += 1;
                bi += 1;
            }
            Op::Del(_) => ai += 1,
            Op::Add(_) => bi += 1,
        }
    }
    out
}

enum Op<'a> {
    Same(&'a str),
    Del(&'a str),
    Add(&'a str),
}

/// LCS line diff; texts here are small (skills, guidelines, scripts), capped to stay cheap.
fn diff_ops<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<Op<'a>> {
    const CAP: usize = 4_000;
    if a.len() > CAP || b.len() > CAP {
        return a.iter().map(|l| Op::Del(l)).chain(b.iter().map(|l| Op::Add(l))).collect();
    }
    let (n, m) = (a.len(), b.len());
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if a[i] == b[j] { lcs[i + 1][j + 1] + 1 } else { lcs[i + 1][j].max(lcs[i][j + 1]) };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut ops = Vec::with_capacity(n + m);
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push(Op::Same(a[i]));
            i += 1;
            j += 1;
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            ops.push(Op::Del(a[i]));
            i += 1;
        } else {
            ops.push(Op::Add(b[j]));
            j += 1;
        }
    }
    ops.extend(a[i..].iter().map(|l| Op::Del(l)));
    ops.extend(b[j..].iter().map(|l| Op::Add(l)));
    ops
}

/// The diff a proposal shows. With the current text known, a real line diff; otherwise each
/// patch edit as its own hunk, a new file as all-added, a removal as all-removed.
pub fn proposal_diff(action: ProposalAction, content: &ProposalContent, base: Option<&str>) -> String {
    match (action, content, base) {
        (ProposalAction::Remove, _, Some(b)) => line_diff(b, "", 2),
        (ProposalAction::Remove, _, None) => String::new(),
        (_, ProposalContent::Full { text, .. }, Some(b)) => line_diff(b, text, 3),
        (_, ProposalContent::Full { text, .. }, None) => line_diff("", text, 0),
        (_, ProposalContent::Patch { edits }, Some(b)) => match apply_edits(b, edits) {
            Ok(after) => line_diff(b, &after, 3),
            Err(_) => edits_as_hunks(edits),
        },
        (_, ProposalContent::Patch { edits }, None) => edits_as_hunks(edits),
        (_, ProposalContent::None | ProposalContent::Agreement { .. }, _) => String::new(),
    }
}

fn edits_as_hunks(edits: &[TextEdit]) -> String {
    let mut out = String::new();
    for (i, e) in edits.iter().enumerate() {
        out.push_str(&format!("@@ edit {} of {} @@\n", i + 1, edits.len()));
        for l in e.old.lines() {
            out.push_str(&format!("-{l}\n"));
        }
        for l in e.new.lines() {
            out.push_str(&format!("+{l}\n"));
        }
    }
    out
}

/// Where a piece of evidence points, as the user reads it.
pub fn evidence_label(e: &Evidence) -> String {
    let what = match &e.source {
        EvidenceSource::Event { session_id: Some(s), seq } => format!("{s} · event {seq}"),
        EvidenceSource::Event { session_id: None, seq } => format!("event {seq}"),
        EvidenceSource::Session { session_id } => format!("session {session_id}"),
        EvidenceSource::CliSession { cli_session_id, line, .. } => match line {
            Some(l) => format!("CLI session {} · line {l}", short_id(cli_session_id)),
            None => format!("CLI session {}", short_id(cli_session_id)),
        },
        EvidenceSource::File { path, line } => match line {
            Some(l) => format!("{path}:{l}"),
            None => path.clone(),
        },
        EvidenceSource::ReferenceFile { repo, path, line } => match line {
            Some(l) => format!("{repo}: {path}:{l}"),
            None => format!("{repo}: {path}"),
        },
        EvidenceSource::Check { check } => format!("check {check}"),
    };
    if e.note.is_empty() { what } else { format!("{what} \u{2014} {}", e.note) }
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

// ---- plugin activation ------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapKind {
    Network,
    Paths,
    Env,
}

impl CapKind {
    pub fn label(self) -> &'static str {
        match self {
            CapKind::Network => "Network domains (panels)",
            CapKind::Paths => "Paths outside the project",
            CapKind::Env => "Environment variables",
        }
    }
    fn key(self) -> &'static str {
        match self {
            CapKind::Network => "network",
            CapKind::Paths => "paths",
            CapKind::Env => "env",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// Approved before and still requested (or a first approval: everything is `New`).
    Kept,
    /// Requested now, not in the approved set.
    New,
    /// In the approved set, no longer requested.
    Dropped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapLine {
    pub kind: CapKind,
    pub value: String,
    pub mark: Mark,
}

/// The capabilities of an activation request against the approved set. The protocol carries the
/// re-approval difference as `changes` lines ("network: + api.example.com", "env: - TOKEN");
/// a first activation (no lines) marks everything new. Lines that are not capability lines
/// (server command changes) are returned separately.
pub fn capability_diff(requested: &PluginCapabilities, changes: &[String]) -> (Vec<CapLine>, Vec<String>) {
    let first = changes.is_empty();
    let mut added: Vec<(CapKind, String)> = Vec::new();
    let mut dropped: Vec<(CapKind, String)> = Vec::new();
    let mut other = Vec::new();
    for line in changes {
        match parse_change(line) {
            Some((kind, true, v)) => added.push((kind, v)),
            Some((kind, false, v)) => dropped.push((kind, v)),
            None => other.push(line.clone()),
        }
    }
    let mut out = Vec::new();
    for (kind, values) in [(CapKind::Network, &requested.network), (CapKind::Paths, &requested.paths), (CapKind::Env, &requested.env)] {
        for v in values {
            let mark = if first || added.iter().any(|(k, a)| *k == kind && a == v) { Mark::New } else { Mark::Kept };
            out.push(CapLine { kind, value: v.clone(), mark });
        }
        for (k, v) in dropped.iter().filter(|(k, _)| *k == kind) {
            if !values.contains(v) {
                out.push(CapLine { kind: *k, value: v.clone(), mark: Mark::Dropped });
            }
        }
    }
    (out, other)
}

fn parse_change(line: &str) -> Option<(CapKind, bool, String)> {
    let (key, rest) = line.split_once(':')?;
    let kind = [CapKind::Network, CapKind::Paths, CapKind::Env].into_iter().find(|k| k.key() == key.trim())?;
    let rest = rest.trim_start();
    let (sign, value) = rest.split_at(rest.char_indices().nth(1).map(|(i, _)| i)?);
    let add = match sign {
        "+" => true,
        "-" => false,
        _ => return None,
    };
    let value = value.trim();
    (!value.is_empty()).then(|| (kind, add, value.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(n: &[&str], p: &[&str], e: &[&str]) -> PluginCapabilities {
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect();
        PluginCapabilities { network: v(n), paths: v(p), env: v(e) }
    }

    #[test]
    fn first_activation_marks_everything_new() {
        let (lines, other) = capability_diff(&caps(&["api.linear.app"], &[], &["LINEAR_API_KEY"]), &[]);
        assert!(other.is_empty());
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l.mark == Mark::New));
    }

    #[test]
    fn reapproval_diffs_against_the_change_lines() {
        let changes: Vec<String> = ["server args: + --readonly", "network: + db.internal.example", "env: + PGPASSWORD", r"paths: - C:\Users\x\.pgpass"].iter().map(|s| s.to_string()).collect();
        let (lines, other) = capability_diff(&caps(&["db.internal.example"], &[r"C:\ProgramData\pg\certs"], &["DATABASE_URL", "PGPASSWORD"]), &changes);
        assert_eq!(other, vec!["server args: + --readonly".to_string()]);
        let find = |v: &str| lines.iter().find(|l| l.value == v).map(|l| l.mark);
        assert_eq!(find("db.internal.example"), Some(Mark::New));
        assert_eq!(find("PGPASSWORD"), Some(Mark::New));
        assert_eq!(find("DATABASE_URL"), Some(Mark::Kept));
        assert_eq!(find(r"C:\ProgramData\pg\certs"), Some(Mark::Kept));
        assert_eq!(find(r"C:\Users\x\.pgpass"), Some(Mark::Dropped));
    }

    #[test]
    fn edits_apply_exactly_once_or_fail() {
        let e = |o: &str, n: &str| TextEdit { old: o.into(), new: n.into() };
        assert_eq!(apply_edits("a b c", &[e("b", "B"), e("c", "C")]), Ok("a B C".into()));
        assert_eq!(apply_edits("a a", &[e("a", "x")]), Err(0));
        assert_eq!(apply_edits("abc", &[e("b", "x"), e("q", "y")]), Err(1));
    }

    #[test]
    fn line_diff_marks_changes_with_context() {
        let d = line_diff("one\ntwo\nthree\nfour\nfive\nsix\n", "one\ntwo\nTHREE\nfour\nfive\nsix\n", 1);
        assert_eq!(d, "@@ -2 +2 @@\n two\n-three\n+THREE\n four\n");
        assert_eq!(line_diff("same\n", "same\n", 3), "");
        assert_eq!(line_diff("", "new\nfile\n", 0), "@@ -1 +1 @@\n+new\n+file\n");
    }

    #[test]
    fn proposal_diff_falls_back_to_edit_hunks_without_a_base() {
        let content = ProposalContent::Patch { edits: vec![TextEdit { old: "- old rule".into(), new: "- new rule".into() }] };
        assert_eq!(proposal_diff(ProposalAction::Edit, &content, None), "@@ edit 1 of 1 @@\n-- old rule\n+- new rule\n");
        let with_base = proposal_diff(ProposalAction::Edit, &content, Some("# G\n- old rule\n"));
        assert!(with_base.contains("-- old rule\n+- new rule"));
    }

    #[test]
    fn labels_say_estimate() {
        let c = ContextCost { before_tokens: 100, after_tokens: 140, delta_tokens: 40 };
        assert!(cost_line(&c).contains("Estimate"));
        assert_eq!(delta_label(40), "+40 tokens (est.)");
        assert_eq!(delta_label(-5), "\u{2212}5 tokens (est.)");
    }
}
