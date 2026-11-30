//! Proposals: validation, the standing-cost estimate, storage (one JSON file per
//! proposal), decisions and [`apply`]; plus the proposals computed without a model
//! (a skill unused for N sessions, prose rules a check already enforces).
//!
//! Safety of [`apply`]:
//! * every name and path a proposal carries is validated ([`validate_target_name`],
//!   [`fsutil::validate_rel_path`]); paths are built from validated components below
//!   fixed prefixes (`.driver/skills`, `.driver/guidelines`, `.driver/checks`,
//!   `.driver/manual.md`), so `..`, absolute paths, drive prefixes, alternate data
//!   streams and device names cannot be expressed;
//! * nothing is written or deleted through a symlink or junction
//!   ([`fsutil::ensure_no_links`], checked before and after creating directories; a
//!   skill folder containing a link is not removed);
//! * every file is written atomically (temporary file, then rename); existing line
//!   endings and a UTF-8 BOM are kept; no executable bit is ever set;
//! * nothing is executed. A check is a script that runs with the user's rights once
//!   it is accepted, so a check proposal always carries the complete script text;
//! * the proposal is validated again when it is applied, and refused as stale when a
//!   whole-text replacement or a removal no longer matches the content it was made
//!   against (a patch is re-applied to the current text instead);
//! * working-agreement proposals are never written: [`apply`] returns their rules for
//!   the core to confirm with the user.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use driver_proto::audit::{
    AgreementChange, ApplyOutcome, AuditSettings, ContextCost, Evidence, EvidenceSource,
    FileChange, FileChangeKind, InstructionKind, Proposal, ProposalAction, ProposalContent,
    ProposalDraft, ProposalFile, ProposalOrigin, ProposalState, ProposalTarget, TextEdit,
};
use driver_proto::{Event, SessionId};

use crate::checks::{self, CHECKS_CONFIG, CHECKS_DIR, REFUSED_EXTENSIONS};
use crate::fsutil;
use crate::guidelines::{self, GUIDELINES_DIR};
use crate::hints::AuditState;
use crate::input::{Extras, LogView, SessionView};
use crate::instructions::{InstructionSet, MANUAL_FILE, MAX_DOC_FILE_BYTES};
use crate::similarity;
use crate::skills::{self, SkillEntry, SKILLS_DIR, SKILL_FILE};
use crate::text::{self, CharEstimator, TokenEstimator};

const BOM: &[u8] = b"\xEF\xBB\xBF";
/// Jaccard index from which a guideline sentence counts as the rule a check enforces.
pub const ENFORCED_THRESHOLD: f64 = 0.5;
/// Proposal files larger than this are not read.
pub const MAX_PROPOSAL_FILE_BYTES: u64 = 8 * 1024 * 1024;

// ---------------------------------------------------------------------------
// errors, limits, context

#[derive(Debug, thiserror::Error)]
pub enum ProposalError {
    #[error("invalid proposal: {}", .0.join("; "))]
    Invalid(Vec<String>),
    #[error("proposal {0:?} not found")]
    NotFound(String),
    #[error("the target changed since the proposal was made: {0}")]
    Stale(String),
    #[error("{0}")]
    State(String),
    #[error("refused: {0}")]
    Refused(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Size limits of a proposal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub title_chars: usize,
    pub rationale_chars: usize,
    pub note_chars: usize,
    /// Per text (main text, each extra file, each edit side, the patched result).
    pub text_bytes: usize,
    /// Main text and extra files together.
    pub total_bytes: usize,
    pub files: usize,
    pub edits: usize,
    pub evidence: usize,
    pub rules: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            title_chars: 200,
            rationale_chars: 8_000,
            note_chars: 1_000,
            text_bytes: MAX_DOC_FILE_BYTES as usize,
            total_bytes: 1024 * 1024,
            files: 20,
            edits: 50,
            evidence: 100,
            rules: 50,
        }
    }
}

/// Checks one piece of evidence against what exists (the event log, the repository, a
/// transcript). `Err` carries the reason shown to the agent.
pub type EvidenceCheck<'a> = &'a dyn Fn(&Evidence) -> Result<(), String>;

/// What validation needs besides the draft.
pub struct ValidateContext<'a> {
    pub project_root: &'a Path,
    pub limits: Limits,
    /// Evidence callback; `None` skips it (re-validation at decision and apply time).
    pub evidence_ok: Option<EvidenceCheck<'a>>,
    pub estimator: &'a dyn TokenEstimator,
}

impl<'a> ValidateContext<'a> {
    pub fn new(project_root: &'a Path) -> ValidateContext<'a> {
        ValidateContext {
            project_root,
            limits: Limits::default(),
            evidence_ok: None,
            estimator: &CharEstimator,
        }
    }

    pub fn with_evidence_check(mut self, check: EvidenceCheck<'a>) -> ValidateContext<'a> {
        self.evidence_ok = Some(check);
        self
    }
}

// ---------------------------------------------------------------------------
// targets

fn prefix(dir: &str) -> Vec<String> {
    dir.split('/').map(str::to_string).collect()
}

fn ext_lower(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

pub fn action_str(a: ProposalAction) -> &'static str {
    match a {
        ProposalAction::Add => "add",
        ProposalAction::Edit => "edit",
        ProposalAction::Remove => "remove",
    }
}

pub fn state_str(s: ProposalState) -> &'static str {
    match s {
        ProposalState::Pending => "pending",
        ProposalState::Accepted => "accepted",
        ProposalState::EditedAccepted => "edited and accepted",
        ProposalState::Rejected => "rejected",
    }
}

/// Validate the name a target carries (skill folder, guideline stem, check file).
pub fn validate_target_name(target: &ProposalTarget) -> Result<(), String> {
    match target {
        ProposalTarget::Skill { name } => skills::validate_skill_name(name),
        ProposalTarget::Guideline { name } => {
            fsutil::validate_component(name)?;
            if name.to_ascii_lowercase().ends_with(".md") {
                return Err(format!(
                    "guideline name {name:?}: give the file stem, without .md"
                ));
            }
            Ok(())
        }
        ProposalTarget::Check { name } => checks::validate_check_name(name).map(|_| ()),
        ProposalTarget::ManualGuide | ProposalTarget::WorkingAgreement => Ok(()),
    }
}

/// Components of a target's main file below the project root. Only call with
/// validated names.
fn main_parts(target: &ProposalTarget) -> Option<Vec<String>> {
    let p = match target {
        ProposalTarget::Skill { name } => {
            let mut p = prefix(SKILLS_DIR);
            p.push(name.clone());
            p.push(SKILL_FILE.to_string());
            p
        }
        ProposalTarget::Guideline { name } => {
            let mut p = prefix(GUIDELINES_DIR);
            p.push(format!("{name}.md"));
            p
        }
        ProposalTarget::Check { name } => {
            let mut p = prefix(CHECKS_DIR);
            p.push(name.clone());
            p
        }
        ProposalTarget::ManualGuide => prefix(MANUAL_FILE),
        ProposalTarget::WorkingAgreement => return None,
    };
    Some(p)
}

fn skill_dir_parts(name: &str) -> Vec<String> {
    let mut p = prefix(SKILLS_DIR);
    p.push(name.to_string());
    p
}

fn checks_config_parts() -> Vec<String> {
    let mut p = prefix(CHECKS_DIR);
    p.push(CHECKS_CONFIG.to_string());
    p
}

/// Repository-relative path of a target's main file; `None` for the working
/// agreement and for invalid names.
pub fn target_path(target: &ProposalTarget) -> Option<String> {
    validate_target_name(target).ok()?;
    main_parts(target).map(|p| p.join("/"))
}

/// Identity for "rejected, do not raise again without new evidence": target and
/// action (`guideline:rust:edit`, `skill:deploy:remove`, `manual:edit`); agreement
/// proposals add a hash of their rules (`agreement:add:<hash>`).
pub fn fingerprint(
    target: &ProposalTarget,
    action: ProposalAction,
    content: &ProposalContent,
) -> String {
    let a = action_str(action);
    match target {
        ProposalTarget::Skill { name } => format!("skill:{name}:{a}"),
        ProposalTarget::Guideline { name } => format!("guideline:{name}:{a}"),
        ProposalTarget::Check { name } => format!("check:{name}:{a}"),
        ProposalTarget::ManualGuide => format!("manual:{a}"),
        ProposalTarget::WorkingAgreement => {
            let mut keys: Vec<String> = match content {
                ProposalContent::Agreement { preset, rules, .. } => {
                    let mut k: Vec<String> = rules
                        .iter()
                        .map(|r| {
                            format!(
                                "{:?}|{}|{}",
                                r.action,
                                r.tool.trim(),
                                r.pattern.as_deref().unwrap_or("").trim()
                            )
                        })
                        .collect();
                    if let Some(p) = preset {
                        k.push(format!("preset|{}", p.as_str()));
                    }
                    k
                }
                _ => Vec::new(),
            };
            keys.sort();
            keys.dedup();
            let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            format!("agreement:{a}:{}", &text::short_id(&refs)[..8])
        }
    }
}

/// A new proposal id: `p-` and 12 hex digits.
pub fn new_id() -> String {
    let u = uuid::Uuid::new_v4().simple().to_string();
    format!("p-{}", &u[..12])
}

// ---------------------------------------------------------------------------
// validation

fn check_text(what: &str, t: &str, max: usize, errs: &mut Vec<String>) {
    if t.contains('\0') {
        errs.push(format!("{what} contains NUL bytes"));
    }
    if t.len() > max {
        errs.push(format!("{what} is larger than {max} bytes"));
    }
}

fn header_errors(title: &str, rationale: &str, limits: &Limits, errs: &mut Vec<String>) {
    if title.trim().is_empty() {
        errs.push("the title is empty".into());
    }
    if title.chars().count() > limits.title_chars {
        errs.push(format!("the title is longer than {} characters", limits.title_chars));
    }
    if title.contains(['\n', '\r']) {
        errs.push("the title must be a single line".into());
    }
    if rationale.chars().count() > limits.rationale_chars {
        errs.push(format!(
            "the rationale is longer than {} characters",
            limits.rationale_chars
        ));
    }
    if title.contains('\0') || rationale.contains('\0') {
        errs.push("title or rationale contains NUL bytes".into());
    }
}

fn skill_file_errors(files: &[ProposalFile], main_len: usize, limits: &Limits, errs: &mut Vec<String>) {
    if files.len() > limits.files {
        errs.push(format!("more than {} extra files", limits.files));
    }
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut total = main_len;
    for f in files {
        match fsutil::validate_rel_path(&f.path) {
            Err(e) => errs.push(format!("skill file: {e}")),
            Ok(parts) => {
                let rel = parts.join("/");
                if rel.eq_ignore_ascii_case(SKILL_FILE) {
                    errs.push("SKILL.md is the proposal's main text, not an extra file".into());
                }
                let ext = ext_lower(&rel);
                if REFUSED_EXTENSIONS.contains(&ext.as_str()) {
                    errs.push(format!("{rel}: .{ext} files are not allowed in a skill"));
                }
                if !seen.insert(rel.to_ascii_lowercase()) {
                    errs.push(format!("{rel} is listed twice"));
                }
            }
        }
        check_text(&format!("skill file {:?}", f.path), &f.text, limits.text_bytes, errs);
        total += f.text.len();
    }
    // a file may not be a folder another file needs
    for s in &seen {
        let mut acc = String::new();
        for part in s.split('/') {
            if !acc.is_empty() && seen.contains(&acc) {
                errs.push(format!("{acc} is both a file and a folder"));
            }
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(part);
        }
    }
    if total > limits.total_bytes {
        errs.push(format!(
            "the skill is larger than {} bytes in total",
            limits.total_bytes
        ));
    }
}

fn check_fragment_errors(name: &str, files: &[ProposalFile], errs: &mut Vec<String>) {
    if files.len() != 1 || files[0].path != CHECKS_CONFIG {
        errs.push(format!(
            "a check proposal may carry one extra file: its {CHECKS_CONFIG} entry (path {CHECKS_CONFIG:?})"
        ));
        return;
    }
    let frag = files[0].text.replace("\r\n", "\n");
    check_text("the checks.toml entry", &frag, 16 * 1024, errs);
    let headers: Vec<&str> = frag
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('['))
        .collect();
    let first = frag
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'));
    if headers != ["[[check]]"] || first != Some("[[check]]") {
        errs.push("the checks.toml entry must be exactly one [[check]] table".into());
        return;
    }
    let cfg = checks::parse_checks_toml(&frag);
    errs.extend(cfg.problems);
    match cfg.entries.as_slice() {
        [e] if e.file == name => {}
        _ => errs.push(format!("the checks.toml entry must have file = {name:?}")),
    }
}

/// Errors in the shape of target, action and content (no file-system access).
pub fn shape_errors(
    target: &ProposalTarget,
    action: ProposalAction,
    content: &ProposalContent,
    limits: &Limits,
) -> Vec<String> {
    let mut errs = Vec::new();
    if let Err(e) = validate_target_name(target) {
        errs.push(e);
        return errs;
    }
    let agreement_target = matches!(target, ProposalTarget::WorkingAgreement);
    match content {
        ProposalContent::Agreement {
            preset,
            rules,
            instruction,
        } => {
            if !agreement_target {
                errs.push("only working-agreement proposals carry agreement content".into());
                return errs;
            }
            if rules.is_empty() && preset.is_none() {
                errs.push("an agreement proposal needs rules or a preset".into());
            }
            if action == ProposalAction::Remove && rules.is_empty() {
                errs.push("removing from the agreement needs the rules to remove".into());
            }
            if rules.len() > limits.rules {
                errs.push(format!("more than {} rules", limits.rules));
            }
            for (i, r) in rules.iter().enumerate() {
                let n = i + 1;
                let tool = r.tool.trim();
                if tool.is_empty() || tool.len() > 200 || tool.chars().any(char::is_control) {
                    errs.push(format!("rule {n}: tool name {:?} is invalid", r.tool));
                }
                if let Some(p) = &r.pattern {
                    check_text(&format!("rule {n} pattern"), p, 2_000, &mut errs);
                    if p.contains(['\n', '\r']) {
                        errs.push(format!("rule {n}: the pattern must be a single line"));
                    }
                }
                if let Some(x) = &r.reason {
                    check_text(&format!("rule {n} reason"), x, 2_000, &mut errs);
                }
            }
            if let Some(s) = instruction {
                check_text("the instruction", s, 4_000, &mut errs);
            }
            return errs;
        }
        _ if agreement_target => {
            errs.push("a working-agreement proposal carries agreement content (rules)".into());
            return errs;
        }
        _ => {}
    }
    match (action, content) {
        (ProposalAction::Remove, ProposalContent::None) => {}
        (ProposalAction::Remove, _) => errs.push("a removal carries no content".into()),
        (_, ProposalContent::None) => {
            errs.push(format!("{} needs content", action_str(action)));
        }
        (ProposalAction::Add, ProposalContent::Patch { .. }) => {
            errs.push("an addition carries the full text, not a patch".into());
        }
        (ProposalAction::Edit, ProposalContent::Patch { .. })
            if matches!(target, ProposalTarget::Check { .. }) =>
        {
            errs.push(
                "a check proposal always carries the full script text, so it can be read as a whole before it is accepted"
                    .into(),
            );
        }
        _ => {}
    }
    match content {
        ProposalContent::Full { text, files } => {
            check_text("the text", text, limits.text_bytes, &mut errs);
            if text.trim().is_empty() {
                errs.push("the text is empty".into());
            }
            if !files.is_empty() {
                match target {
                    ProposalTarget::Skill { .. } => {
                        skill_file_errors(files, text.len(), limits, &mut errs)
                    }
                    ProposalTarget::Check { name } => check_fragment_errors(name, files, &mut errs),
                    _ => errs.push(
                        "only skill proposals (and a check's checks.toml entry) carry extra files"
                            .into(),
                    ),
                }
            }
        }
        ProposalContent::Patch { edits } => {
            if edits.is_empty() {
                errs.push("a patch needs at least one edit".into());
            }
            if edits.len() > limits.edits {
                errs.push(format!("more than {} edits", limits.edits));
            }
            for (i, e) in edits.iter().enumerate() {
                if e.old.is_empty() {
                    errs.push(format!("edit {}: the text to replace is empty", i + 1));
                }
                check_text(&format!("edit {} old", i + 1), &e.old, limits.text_bytes, &mut errs);
                check_text(&format!("edit {} new", i + 1), &e.new, limits.text_bytes, &mut errs);
            }
        }
        _ => {}
    }
    errs
}

/// A repository-relative path given as evidence: `/` or `\` separators, no absolute
/// path, drive prefix, stream name or `..` (dot folders such as `.driver` are fine).
/// Returns the normalised path.
pub fn check_lax_rel_path(p: &str) -> Result<String, String> {
    if p.is_empty() || p.len() > 1024 {
        return Err(format!("path {p:?} is empty or too long"));
    }
    if p.starts_with('/') || p.starts_with('\\') || p.contains(':') || p.contains('\0') {
        return Err(format!("path {p:?} must be repository-relative"));
    }
    if p.split(['/', '\\']).any(|s| s == "..") {
        return Err(format!("path {p:?} contains '..'"));
    }
    fsutil::normalize_rel(p)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("path {p:?} is empty"))
}

fn check_plain_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 200
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(format!("id {id:?} is invalid"));
    }
    Ok(())
}

fn evidence_errors(evidence: &[Evidence], ctx: &ValidateContext<'_>, errs: &mut Vec<String>) {
    if evidence.is_empty() {
        errs.push(
            "a proposal needs evidence (the events, sessions, files or checks it is based on)"
                .into(),
        );
        return;
    }
    if evidence.len() > ctx.limits.evidence {
        errs.push(format!("more than {} pieces of evidence", ctx.limits.evidence));
    }
    for (i, e) in evidence.iter().enumerate() {
        let n = i + 1;
        if e.note.chars().count() > ctx.limits.note_chars || e.note.contains('\0') {
            errs.push(format!("evidence {n}: the note is too long or contains NUL bytes"));
        }
        let shape = match &e.source {
            EvidenceSource::Event { seq, .. } if *seq < 0 => Err("a negative seq".to_string()),
            EvidenceSource::Session { session_id } if session_id.as_str().trim().is_empty() => {
                Err("an empty session id".to_string())
            }
            EvidenceSource::CliSession { cli_session_id, .. } => check_plain_id(cli_session_id),
            EvidenceSource::File { path, .. } => check_lax_rel_path(path).map(|_| ()),
            EvidenceSource::ReferenceFile { repo, path, .. } => {
                if repo.trim().is_empty() {
                    Err("an empty repository label".to_string())
                } else {
                    check_lax_rel_path(path).map(|_| ())
                }
            }
            EvidenceSource::Check { check } => checks::validate_check_name(check).map(|_| ()),
            _ => Ok(()),
        };
        if let Err(m) = shape {
            errs.push(format!("evidence {n}: {m}"));
            continue;
        }
        if let Some(f) = ctx.evidence_ok {
            if let Err(m) = f(e) {
                errs.push(format!("evidence {n}: {m}"));
            }
        }
    }
}

/// Apply exact replacements in order; each `old` must occur exactly once in the text
/// as it stands at that point. Line endings are normalised to LF.
pub fn apply_edits(current: &str, edits: &[TextEdit]) -> Result<String, String> {
    let mut cur = current.replace("\r\n", "\n");
    for (i, e) in edits.iter().enumerate() {
        let old = e.old.replace("\r\n", "\n");
        let new = e.new.replace("\r\n", "\n");
        if old.is_empty() {
            return Err(format!("edit {}: the text to replace is empty", i + 1));
        }
        match cur.matches(old.as_str()).count() {
            0 => {
                return Err(format!(
                    "edit {}: the text to replace is not in the current file: {:?}",
                    i + 1,
                    text::truncate_chars(&old, 80)
                ))
            }
            1 => cur = cur.replacen(old.as_str(), &new, 1),
            n => {
                return Err(format!(
                    "edit {}: the text to replace occurs {n} times; it must be unique",
                    i + 1
                ))
            }
        }
    }
    Ok(cur)
}

enum Problem {
    Invalid(Vec<String>),
    Stale(String),
    Refused(String),
}

impl Problem {
    fn messages(self) -> Vec<String> {
        match self {
            Problem::Invalid(v) => v,
            Problem::Stale(s) | Problem::Refused(s) => vec![s],
        }
    }
}

impl From<Problem> for ProposalError {
    fn from(p: Problem) -> Self {
        match p {
            Problem::Invalid(v) => ProposalError::Invalid(v),
            Problem::Stale(s) => ProposalError::Stale(s),
            Problem::Refused(s) => ProposalError::Refused(s),
        }
    }
}

/// Text of a file below the root (LF, BOM removed); `None` when missing.
fn read_rel(root: &Path, parts: &[String]) -> Result<Option<String>, Problem> {
    let rel = parts.join("/");
    fsutil::ensure_no_links(root, parts).map_err(Problem::Refused)?;
    let path = fsutil::join_parts(root, parts);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Problem::Refused(format!("{rel}: {e}"))),
    };
    if fsutil::is_link(&meta) || !meta.is_file() {
        return Err(Problem::Refused(format!("{rel} is not a regular file")));
    }
    if meta.len() > MAX_DOC_FILE_BYTES {
        return Err(Problem::Refused(format!(
            "{rel} is larger than {MAX_DOC_FILE_BYTES} bytes"
        )));
    }
    let bytes = std::fs::read(&path).map_err(|e| Problem::Refused(format!("{rel}: {e}")))?;
    let bytes = bytes.strip_prefix(BOM).unwrap_or(&bytes);
    let s = std::str::from_utf8(bytes)
        .map_err(|_| Problem::Refused(format!("{rel} is not UTF-8 text")))?;
    Ok(Some(s.replace("\r\n", "\n")))
}

fn target_exists(root: &Path, target: &ProposalTarget) -> Result<bool, Problem> {
    let parts = match target {
        ProposalTarget::Skill { name } => skill_dir_parts(name),
        _ => match main_parts(target) {
            Some(p) => p,
            None => return Ok(true),
        },
    };
    fsutil::ensure_no_links(root, &parts).map_err(Problem::Refused)?;
    Ok(std::fs::symlink_metadata(fsutil::join_parts(root, &parts)).is_ok())
}

fn result_errors(target: &ProposalTarget, t: &str, limits: &Limits) -> Vec<String> {
    let mut errs = Vec::new();
    if t.len() > limits.text_bytes {
        errs.push(format!("the resulting text is larger than {} bytes", limits.text_bytes));
    }
    match target {
        ProposalTarget::Skill { name } => errs.extend(
            skills::parse_skill_md(name, t)
                .problems
                .into_iter()
                .map(|p| format!("SKILL.md: {p}")),
        ),
        ProposalTarget::Guideline { name } => errs.extend(
            guidelines::parse_guideline(&format!("{name}.md"), t)
                .problems
                .into_iter()
                .map(|p| format!("guideline: {p}")),
        ),
        ProposalTarget::Check { .. } | ProposalTarget::ManualGuide => {
            if t.trim().is_empty() {
                errs.push("the resulting text is empty".into());
            }
        }
        ProposalTarget::WorkingAgreement => {}
    }
    errs
}

/// The target's main file before and after the proposal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resolved {
    /// Current text (LF, BOM removed); `None` when the file does not exist.
    pub current: Option<String>,
    /// Text after the change (LF); `None` for removals and agreement proposals.
    pub new_text: Option<String>,
}

fn resolve(
    target: &ProposalTarget,
    action: ProposalAction,
    content: &ProposalContent,
    root: &Path,
    limits: &Limits,
) -> Result<Resolved, Problem> {
    if matches!(target, ProposalTarget::WorkingAgreement) {
        return Ok(Resolved::default());
    }
    let shown = target_path(target).unwrap_or_default();
    let exists = target_exists(root, target)?;
    match action {
        ProposalAction::Add if exists => {
            return Err(Problem::Stale(format!("{shown} already exists")));
        }
        ProposalAction::Edit | ProposalAction::Remove if !exists => {
            return Err(Problem::Stale(format!("{shown} does not exist")));
        }
        _ => {}
    }
    let current = match main_parts(target) {
        Some(parts) => read_rel(root, &parts)?,
        None => None,
    };
    let new_text = match content {
        ProposalContent::Full { text, .. } => Some(text.replace("\r\n", "\n")),
        ProposalContent::Patch { edits } => {
            let cur = current
                .as_deref()
                .ok_or_else(|| Problem::Stale(format!("{shown} does not exist")))?;
            Some(apply_edits(cur, edits).map_err(Problem::Stale)?)
        }
        _ => None,
    };
    if let Some(t) = &new_text {
        let mut errs = result_errors(target, t, limits);
        let no_files = match content {
            ProposalContent::Full { files, .. } => files.is_empty(),
            _ => true,
        };
        if no_files && current.as_deref().map(str::trim_end) == Some(t.trim_end()) {
            errs.push("the proposal changes nothing".into());
        }
        if !errs.is_empty() {
            return Err(Problem::Invalid(errs));
        }
    }
    Ok(Resolved { current, new_text })
}

/// Validate a draft: title and rationale, target name, action and content, size
/// limits, the resulting text (SKILL.md and guideline format), the target's
/// existence, and every piece of evidence (shape, then `ctx.evidence_ok`).
pub fn validate_draft(draft: &ProposalDraft, ctx: &ValidateContext<'_>) -> Result<Resolved, Vec<String>> {
    let mut errs = Vec::new();
    header_errors(&draft.title, &draft.rationale, &ctx.limits, &mut errs);
    errs.extend(shape_errors(&draft.target, draft.action, &draft.content, &ctx.limits));
    evidence_errors(&draft.evidence, ctx, &mut errs);
    if !errs.is_empty() {
        return Err(errs);
    }
    resolve(
        &draft.target,
        draft.action,
        &draft.content,
        ctx.project_root,
        &ctx.limits,
    )
    .map_err(Problem::messages)
}

/// Standing context cost before and after: the rendered guideline block for
/// guidelines, the skill-listing line for skills, 0 otherwise (the manual guide is
/// for people working by hand; checks and the agreement are not in the context).
pub fn context_cost(
    target: &ProposalTarget,
    current: Option<&str>,
    new_text: Option<&str>,
    project_root: &Path,
    estimator: &dyn TokenEstimator,
) -> ContextCost {
    let (before, after) = match target {
        ProposalTarget::Guideline { name } => {
            let gs = guidelines::load_guidelines(project_root).unwrap_or_default();
            let before = guidelines::guidelines_cost(&gs, estimator);
            let mut next: Vec<guidelines::Guideline> = gs
                .into_iter()
                .filter(|g| !g.name.eq_ignore_ascii_case(name))
                .collect();
            if let Some(t) = new_text {
                next.push(guidelines::parse_guideline(&format!("{name}.md"), t));
            }
            (before, guidelines::guidelines_cost(&next, estimator))
        }
        ProposalTarget::Skill { name } => {
            let cost = |t: &str| {
                let d = skills::parse_skill_md(name, t);
                skills::standing_tokens(name, &d.description, estimator)
            };
            (current.map(cost).unwrap_or(0), new_text.map(cost).unwrap_or(0))
        }
        _ => (0, 0),
    };
    ContextCost {
        before_tokens: before,
        after_tokens: after,
        delta_tokens: after as i64 - before as i64,
    }
}

/// Validate a draft and turn it into a pending proposal (new id, cost, base hash,
/// fingerprint, de-duplicated evidence). Errors are meant for the agent that wrote
/// the draft.
pub fn new_proposal(
    draft: ProposalDraft,
    origin: ProposalOrigin,
    ctx: &ValidateContext<'_>,
    now: &str,
) -> Result<Proposal, Vec<String>> {
    let r = validate_draft(&draft, ctx)?;
    let cost = context_cost(
        &draft.target,
        r.current.as_deref(),
        r.new_text.as_deref(),
        ctx.project_root,
        ctx.estimator,
    );
    let fingerprint = fingerprint(&draft.target, draft.action, &draft.content);
    let mut evidence: Vec<Evidence> = Vec::new();
    for e in draft.evidence {
        if !evidence.contains(&e) {
            evidence.push(e);
        }
    }
    Ok(Proposal {
        id: new_id(),
        created: now.to_string(),
        title: text::one_line(&draft.title),
        rationale: draft.rationale.trim().to_string(),
        target: draft.target,
        action: draft.action,
        content: draft.content,
        evidence,
        cost,
        origin,
        state: ProposalState::Pending,
        base_hash: r.current.as_deref().map(text::content_hash),
        fingerprint,
        edited_content: None,
        decided: None,
        decision_note: None,
        applied: None,
    })
}

/// Should a freshly computed proposal be shown? Not when a pending proposal has the
/// same fingerprint, and not when one was rejected and nothing new supports it.
pub fn should_raise(state: &AuditState, open_fingerprints: &BTreeSet<String>, p: &Proposal) -> bool {
    !open_fingerprints.contains(&p.fingerprint) && state.allows(&p.fingerprint, &p.evidence)
}

// ---------------------------------------------------------------------------
// evidence against the event log and the repository

/// Does a repository-relative path exist below `root` (not through a link), and is
/// `line` within the file?
pub fn file_evidence_ok(root: &Path, path: &str, line: Option<u32>) -> Result<(), String> {
    let rel = check_lax_rel_path(path)?;
    let parts: Vec<String> = rel.split('/').map(str::to_string).collect();
    fsutil::ensure_no_links(root, &parts)?;
    let full = fsutil::join_parts(root, &parts);
    let meta = std::fs::metadata(&full).map_err(|_| format!("{rel} does not exist"))?;
    if let Some(l) = line {
        if l == 0 {
            return Err(format!("{rel}: line numbers start at 1"));
        }
        if meta.is_dir() {
            return Err(format!("{rel} is a folder; a line number needs a file"));
        }
        if meta.len() <= 8 * 1024 * 1024 {
            let bytes = std::fs::read(&full).map_err(|e| format!("{rel}: {e}"))?;
            let mut n = bytes.iter().filter(|b| **b == b'\n').count();
            if !bytes.is_empty() && !bytes.ends_with(b"\n") {
                n += 1;
            }
            if l as usize > n {
                return Err(format!("{rel} has {n} lines, not {l}"));
            }
        }
    }
    Ok(())
}

/// Evidence check for audit proposals: events and sessions must be in the log, files
/// and checks must exist in the project. CLI-history and reference-repository
/// evidence is refused here (init and extraction compose their own checks).
pub fn log_evidence_checker<'a>(
    events: &[Event],
    project_root: &'a Path,
) -> impl Fn(&Evidence) -> Result<(), String> + 'a {
    let seqs: BTreeMap<i64, Option<String>> = events
        .iter()
        .map(|e| (e.seq, e.session_id.as_ref().map(|s| s.as_str().to_string())))
        .collect();
    let sessions: BTreeSet<String> = events
        .iter()
        .filter_map(|e| e.session_id.as_ref().map(|s| s.as_str().to_string()))
        .collect();
    move |ev: &Evidence| match &ev.source {
        EvidenceSource::Event { session_id, seq } => match seqs.get(seq) {
            None => Err(format!("event #{seq} is not in the project's event log")),
            Some(actual) => match session_id {
                Some(s) if actual.as_deref() != Some(s.as_str()) => {
                    Err(format!("event #{seq} does not belong to session {s}"))
                }
                _ => Ok(()),
            },
        },
        EvidenceSource::Session { session_id } => {
            if sessions.contains(session_id.as_str()) {
                Ok(())
            } else {
                Err(format!("session {session_id} is not in the project's event log"))
            }
        }
        EvidenceSource::File { path, line } => file_evidence_ok(project_root, path, *line),
        EvidenceSource::Check { check } => {
            file_evidence_ok(project_root, &format!("{CHECKS_DIR}/{check}"), None)
        }
        EvidenceSource::CliSession { .. } => {
            Err("CLI-history evidence belongs to init proposals".into())
        }
        EvidenceSource::ReferenceFile { .. } => {
            Err("reference-repository evidence belongs to extraction proposals".into())
        }
    }
}

/// Evidence check for a work session's own proposal (`instructions.propose`): it may
/// cite itself (the session, or events of it), files and checks. A file line counts
/// when it exists in the session's workspace (an implementer's worktree) or in the
/// project. Other sessions, CLI history and reference repositories are refused: a
/// work session has not read them.
pub fn work_session_evidence_checker<'a>(
    events: &[Event],
    project_root: &'a Path,
    workspace: Option<&'a Path>,
    session: &'a SessionId,
) -> impl Fn(&Evidence) -> Result<(), String> + 'a {
    let own: BTreeSet<i64> = events
        .iter()
        .filter(|e| e.session_id.as_ref() == Some(session))
        .map(|e| e.seq)
        .collect();
    move |ev: &Evidence| match &ev.source {
        EvidenceSource::Event { session_id, seq } => {
            if session_id.as_ref().is_some_and(|s| s != session) || !own.contains(seq) {
                Err(format!(
                    "event #{seq} is not an event of this session (cite files, or leave the evidence to the session itself)"
                ))
            } else {
                Ok(())
            }
        }
        EvidenceSource::Session { session_id } if session_id == session => Ok(()),
        EvidenceSource::Session { session_id } => Err(format!(
            "session {session_id} is not this session; a work session cites only itself"
        )),
        EvidenceSource::File { path, line } => match workspace {
            Some(ws) if ws != project_root => file_evidence_ok(ws, path, *line)
                .or_else(|_| file_evidence_ok(project_root, path, *line)),
            _ => file_evidence_ok(project_root, path, *line),
        },
        EvidenceSource::Check { check } => {
            file_evidence_ok(project_root, &format!("{CHECKS_DIR}/{check}"), None)
        }
        EvidenceSource::CliSession { .. } => {
            Err("CLI-history evidence belongs to init proposals".into())
        }
        EvidenceSource::ReferenceFile { .. } => {
            Err("reference-repository evidence belongs to extraction proposals".into())
        }
    }
}

// ---------------------------------------------------------------------------
// decisions

/// The user's decision on a pending proposal.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Accept,
    /// Accept the user's edited version (validated again).
    AcceptEdited(ProposalContent),
    Reject { note: Option<String> },
}

/// Record a decision. Only pending proposals can be decided. After a rejection the
/// caller records it with [`AuditState::record_rejection`] so it is not raised again
/// without new evidence.
pub fn decide(
    p: &mut Proposal,
    decision: Decision,
    ctx: &ValidateContext<'_>,
    now: &str,
) -> Result<(), ProposalError> {
    if p.state != ProposalState::Pending {
        return Err(ProposalError::State(format!(
            "proposal {} is already {}",
            p.id,
            state_str(p.state)
        )));
    }
    match decision {
        Decision::Accept => p.state = ProposalState::Accepted,
        Decision::AcceptEdited(content) => {
            let errs = shape_errors(&p.target, p.action, &content, &ctx.limits);
            if !errs.is_empty() {
                return Err(ProposalError::Invalid(errs));
            }
            let r = resolve(&p.target, p.action, &content, ctx.project_root, &ctx.limits)
                .map_err(|e| ProposalError::Invalid(e.messages()))?;
            p.cost = context_cost(
                &p.target,
                r.current.as_deref(),
                r.new_text.as_deref(),
                ctx.project_root,
                ctx.estimator,
            );
            p.edited_content = Some(content);
            p.state = ProposalState::EditedAccepted;
        }
        Decision::Reject { note } => {
            p.state = ProposalState::Rejected;
            p.decision_note = note
                .map(|n| text::truncate_chars(n.trim(), 2_000))
                .filter(|n| !n.is_empty());
        }
    }
    p.decided = Some(now.to_string());
    Ok(())
}

// ---------------------------------------------------------------------------
// storage

/// One JSON file per proposal: `<dir>/<id>.json` (pretty-printed, written atomically).
/// For a project: `<appdata>/projects/<project id>/proposals/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalStore {
    dir: PathBuf,
}

impl ProposalStore {
    pub fn new(dir: impl Into<PathBuf>) -> ProposalStore {
        ProposalStore { dir: dir.into() }
    }

    /// `<appdata>/projects/<project_id>/proposals/` (the id is validated).
    pub fn for_project(appdata: &Path, project_id: &str) -> Result<ProposalStore, ProposalError> {
        crate::proposals_dir(appdata, project_id)
            .map(ProposalStore::new)
            .map_err(|e| ProposalError::Invalid(vec![e]))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// File of a proposal id (validated, so an id cannot point elsewhere).
    pub fn path_of(&self, id: &str) -> Result<PathBuf, ProposalError> {
        fsutil::validate_component(id).map_err(|e| ProposalError::Invalid(vec![e]))?;
        Ok(self.dir.join(format!("{id}.json")))
    }

    /// Where `apply_with` keeps copies of files it overwrote or deleted.
    pub fn backup_dir(&self, id: &str) -> Result<PathBuf, ProposalError> {
        fsutil::validate_component(id).map_err(|e| ProposalError::Invalid(vec![e]))?;
        Ok(self.dir.join("backups").join(id))
    }

    pub fn save(&self, p: &Proposal) -> Result<PathBuf, ProposalError> {
        let path = self.path_of(&p.id)?;
        std::fs::create_dir_all(&self.dir)?;
        let mut json = serde_json::to_vec_pretty(p)?;
        json.push(b'\n');
        fsutil::atomic_write(&path, &json)?;
        Ok(path)
    }

    pub fn load(&self, id: &str) -> Result<Proposal, ProposalError> {
        let path = self.path_of(id)?;
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ProposalError::NotFound(id.to_string()))
            }
            Err(e) => return Err(e.into()),
        };
        let p: Proposal = serde_json::from_slice(&bytes)?;
        if p.id != id {
            return Err(ProposalError::Invalid(vec![format!(
                "{} holds proposal {:?}",
                path.display(),
                p.id
            )]));
        }
        Ok(p)
    }

    /// All proposals, oldest first, and a problem line per unreadable file.
    pub fn list(&self) -> Result<(Vec<Proposal>, Vec<String>), ProposalError> {
        let rd = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Vec::new(), Vec::new()))
            }
            Err(e) => return Err(e.into()),
        };
        let mut out = Vec::new();
        let mut problems = Vec::new();
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Some(id) = name.strip_suffix(".json") else { continue };
            let Ok(meta) = std::fs::symlink_metadata(e.path()) else { continue };
            if !meta.is_file() || fsutil::is_link(&meta) {
                continue;
            }
            if meta.len() > MAX_PROPOSAL_FILE_BYTES {
                problems.push(format!("{name}: larger than {MAX_PROPOSAL_FILE_BYTES} bytes"));
                continue;
            }
            match self.load(id) {
                Ok(p) => out.push(p),
                Err(err) => problems.push(format!("{name}: {err}")),
            }
        }
        out.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
        Ok((out, problems))
    }

    pub fn pending(&self) -> Result<Vec<Proposal>, ProposalError> {
        Ok(self
            .list()?
            .0
            .into_iter()
            .filter(|p| p.state == ProposalState::Pending)
            .collect())
    }

    /// Fingerprints of pending proposals (to avoid raising duplicates).
    pub fn open_fingerprints(&self) -> Result<BTreeSet<String>, ProposalError> {
        Ok(self.pending()?.into_iter().map(|p| p.fingerprint).collect())
    }

    /// Load, [`decide`], save.
    pub fn decide(
        &self,
        id: &str,
        decision: Decision,
        ctx: &ValidateContext<'_>,
        now: &str,
    ) -> Result<Proposal, ProposalError> {
        let mut p = self.load(id)?;
        decide(&mut p, decision, ctx, now)?;
        self.save(&p)?;
        Ok(p)
    }

    /// Record that `apply` wrote the proposal.
    pub fn mark_applied(&self, id: &str, now: &str) -> Result<Proposal, ProposalError> {
        let mut p = self.load(id)?;
        p.applied = Some(now.to_string());
        self.save(&p)?;
        Ok(p)
    }

    /// Remove a proposal file. `false` when there was none.
    pub fn delete(&self, id: &str) -> Result<bool, ProposalError> {
        let path = self.path_of(id)?;
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

// ---------------------------------------------------------------------------
// checks.toml entries

struct Block {
    start: usize,
    end: usize,
    file: Option<String>,
}

fn is_header(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with('[') && !t.starts_with("[\"") && t.contains(']')
}

fn file_of_line(line: &str) -> Option<String> {
    let t = line.trim();
    if !t.starts_with("file") {
        return None;
    }
    let table: toml::Table = toml::from_str(t).ok()?;
    table.get("file")?.as_str().map(str::to_string)
}

fn check_blocks(lines: &[&str]) -> Vec<Block> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim();
        let is_check = t == "[[check]]" || (t.starts_with("[[check]]") && t[9..].trim_start().starts_with('#'));
        if !is_check {
            i += 1;
            continue;
        }
        let start = i;
        let mut j = i + 1;
        while j < lines.len() && !is_header(lines[j]) {
            j += 1;
        }
        // comment lines directly above the next table belong to it
        let mut end = j;
        if j < lines.len() {
            while end > start + 1 && lines[end - 1].trim_start().starts_with('#') {
                end -= 1;
            }
        }
        let file = lines[start + 1..end].iter().find_map(|l| file_of_line(l));
        out.push(Block { start, end, file });
        i = j;
    }
    out
}

fn join_lines(lines: &[&str]) -> String {
    // no runs of more than one blank line, no leading or trailing blank lines
    let mut out: Vec<&str> = Vec::new();
    for l in lines {
        if l.trim().is_empty() && out.last().is_none_or(|p: &&str| p.trim().is_empty()) {
            continue;
        }
        out.push(l);
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    let mut s = out.join("\n");
    if !s.is_empty() {
        s.push('\n');
    }
    s
}

fn verify_config(text: &str, file: &str, present: bool) -> Result<(), String> {
    if let Err(e) = text.parse::<toml::Table>() {
        return Err(format!(
            "checks.toml would not parse after the change: {}",
            text::one_line(&e.to_string())
        ));
    }
    let cfg = checks::parse_checks_toml(text);
    let has = cfg.entries.iter().any(|e| e.file == file);
    if has != present {
        return Err("checks.toml could not be updated safely; edit it by hand".into());
    }
    Ok(())
}

/// Replace the `[[check]]` table whose `file` is `file` with `fragment`, or append
/// the fragment. Other text (comments, other tables) is kept. LF in, LF out.
pub fn upsert_check_entry(existing: &str, file: &str, fragment: &str) -> Result<String, String> {
    let existing = existing.replace("\r\n", "\n");
    let fragment = fragment.replace("\r\n", "\n");
    let frag_lines: Vec<&str> = fragment.trim_matches('\n').lines().collect();
    let lines: Vec<&str> = existing.lines().collect();
    let blocks = check_blocks(&lines);
    let matching: Vec<&Block> = blocks
        .iter()
        .filter(|b| b.file.as_deref() == Some(file))
        .collect();
    let mut out: Vec<&str> = Vec::new();
    match matching.as_slice() {
        [] => {
            out.extend(lines.iter().copied());
            out.push("");
            out.extend(frag_lines.iter().copied());
        }
        [b] => {
            out.extend(lines[..b.start].iter().copied());
            out.extend(frag_lines.iter().copied());
            if b.end < lines.len() {
                out.push("");
            }
            out.extend(lines[b.end..].iter().copied());
        }
        _ => return Err(format!("checks.toml lists {file:?} more than once")),
    }
    let s = join_lines(&out);
    verify_config(&s, file, true)?;
    Ok(s)
}

/// Remove the `[[check]]` table whose `file` is `file`. `None`: there was none.
pub fn remove_check_entry(existing: &str, file: &str) -> Result<Option<String>, String> {
    let existing = existing.replace("\r\n", "\n");
    let lines: Vec<&str> = existing.lines().collect();
    let blocks = check_blocks(&lines);
    let matching: Vec<&Block> = blocks
        .iter()
        .filter(|b| b.file.as_deref() == Some(file))
        .collect();
    let b = match matching.as_slice() {
        [] => return Ok(None),
        [b] => b,
        _ => return Err(format!("checks.toml lists {file:?} more than once")),
    };
    let mut out: Vec<&str> = lines[..b.start].to_vec();
    out.extend(lines[b.end..].iter().copied());
    let s = join_lines(&out);
    verify_config(&s, file, false)?;
    Ok(Some(s))
}

// ---------------------------------------------------------------------------
// apply

/// Options of [`apply_with`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyOptions {
    /// Copy every file that is overwritten or deleted here first (same relative
    /// path), e.g. [`ProposalStore::backup_dir`]. The first copy is kept.
    pub backup_dir: Option<PathBuf>,
}

struct Writer<'a> {
    root: &'a Path,
    backup: Option<PathBuf>,
    changes: Vec<FileChange>,
}

fn default_eol(rel: &str) -> &'static str {
    match ext_lower(rel).as_str() {
        "cmd" | "bat" => "\r\n",
        _ => "\n",
    }
}

impl Writer<'_> {
    fn backup(&self, parts: &[String], bytes: &[u8]) -> Result<(), ProposalError> {
        let Some(dir) = &self.backup else { return Ok(()) };
        let path = fsutil::join_parts(dir, parts);
        if path.exists() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        fsutil::atomic_write(&path, bytes)?;
        Ok(())
    }

    fn write(&mut self, parts: &[String], text_lf: &str) -> Result<(), ProposalError> {
        let rel = parts.join("/");
        fsutil::ensure_no_links(self.root, parts).map_err(ProposalError::Refused)?;
        let path = fsutil::join_parts(self.root, parts);
        let existing = match std::fs::symlink_metadata(&path) {
            Ok(m) if fsutil::is_link(&m) || !m.is_file() => {
                return Err(ProposalError::Refused(format!(
                    "{rel} exists and is not a regular file"
                )))
            }
            Ok(_) => Some(std::fs::read(&path)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let (bom, eol) = match &existing {
            Some(b) => (b.starts_with(BOM), text::detect_eol(&String::from_utf8_lossy(b))),
            None => (false, default_eol(&rel)),
        };
        let mut t = text_lf.replace("\r\n", "\n");
        if !t.is_empty() && !t.ends_with('\n') {
            t.push('\n');
        }
        let mut bytes = Vec::with_capacity(t.len() + 3);
        if bom {
            bytes.extend_from_slice(BOM);
        }
        bytes.extend_from_slice(text::with_eol(&t, eol).as_bytes());
        if existing.as_deref() == Some(bytes.as_slice()) {
            return Ok(());
        }
        if let Some(old) = &existing {
            self.backup(parts, old)?;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // a link created between the first check and now must not redirect the write
        fsutil::ensure_no_links(self.root, parts).map_err(ProposalError::Refused)?;
        fsutil::atomic_write(&path, &bytes)?;
        self.changes.push(FileChange {
            path: rel,
            kind: if existing.is_some() {
                FileChangeKind::Modified
            } else {
                FileChangeKind::Created
            },
            bytes: bytes.len() as u64,
        });
        Ok(())
    }

    fn delete(&mut self, parts: &[String]) -> Result<(), ProposalError> {
        let rel = parts.join("/");
        fsutil::ensure_no_links(self.root, parts).map_err(ProposalError::Refused)?;
        let path = fsutil::join_parts(self.root, parts);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if fsutil::is_link(&m) || !m.is_file() => Err(ProposalError::Refused(format!(
                "{rel} is not a regular file"
            ))),
            Ok(_) => {
                let old = std::fs::read(&path)?;
                self.backup(parts, &old)?;
                std::fs::remove_file(&path)?;
                self.changes.push(FileChange {
                    path: rel,
                    kind: FileChangeKind::Deleted,
                    bytes: 0,
                });
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Remove a folder and everything in it; refused (nothing deleted) when anything
    /// inside is a link.
    fn remove_dir(&mut self, parts: &[String]) -> Result<(), ProposalError> {
        let rel = parts.join("/");
        fsutil::ensure_no_links(self.root, parts).map_err(ProposalError::Refused)?;
        let dir = fsutil::join_parts(self.root, parts);
        let meta = match std::fs::symlink_metadata(&dir) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if fsutil::is_link(&meta) || !meta.is_dir() {
            return Err(ProposalError::Refused(format!("{rel} is not a folder")));
        }
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        collect_tree(&dir, &[], 0, &mut files, &mut dirs)
            .map_err(|e| ProposalError::Refused(format!("{rel}: {e}")))?;
        for f in &files {
            let mut p = parts.to_vec();
            p.extend(f.iter().cloned());
            let path = fsutil::join_parts(self.root, &p);
            let old = std::fs::read(&path)?;
            self.backup(&p, &old)?;
            std::fs::remove_file(&path)?;
            self.changes.push(FileChange {
                path: p.join("/"),
                kind: FileChangeKind::Deleted,
                bytes: 0,
            });
        }
        for d in dirs.iter().rev() {
            std::fs::remove_dir(fsutil::join_parts(&dir, d))?;
        }
        std::fs::remove_dir(&dir)?;
        Ok(())
    }
}

fn collect_tree(
    dir: &Path,
    rel: &[String],
    depth: usize,
    files: &mut Vec<Vec<String>>,
    dirs: &mut Vec<Vec<String>>,
) -> Result<(), String> {
    if depth > 16 {
        return Err("nested too deeply".into());
    }
    let rd = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let mut r = rel.to_vec();
        r.push(e.file_name().to_string_lossy().into_owned());
        let m = std::fs::symlink_metadata(e.path()).map_err(|e| e.to_string())?;
        if fsutil::is_link(&m) {
            return Err(format!("{} is a link; remove the folder by hand", r.join("/")));
        }
        if m.is_dir() {
            dirs.push(r.clone());
            collect_tree(&e.path(), &r, depth + 1, files, dirs)?;
        } else {
            files.push(r);
        }
    }
    Ok(())
}

/// Apply an accepted proposal to the project (see the module docs for the
/// guarantees). Returns the files written or deleted; working-agreement proposals
/// write nothing and return their rules. The caller then marks it applied
/// ([`ProposalStore::mark_applied`]), re-renders guidelines and re-places skills.
pub fn apply(p: &Proposal, project_root: &Path) -> Result<ApplyOutcome, ProposalError> {
    apply_with(p, project_root, &ApplyOptions::default())
}

/// [`apply`] with options.
pub fn apply_with(
    p: &Proposal,
    project_root: &Path,
    opts: &ApplyOptions,
) -> Result<ApplyOutcome, ProposalError> {
    match p.state {
        ProposalState::Accepted | ProposalState::EditedAccepted => {}
        s => {
            return Err(ProposalError::State(format!(
                "proposal {} is {}; only accepted proposals are applied",
                p.id,
                state_str(s)
            )))
        }
    }
    if p.applied.is_some() {
        return Err(ProposalError::State(format!(
            "proposal {} was already applied",
            p.id
        )));
    }
    let content = match (p.state, &p.edited_content) {
        (ProposalState::EditedAccepted, Some(c)) => c,
        _ => &p.content,
    };
    let limits = Limits::default();
    let errs = shape_errors(&p.target, p.action, content, &limits);
    if !errs.is_empty() {
        return Err(ProposalError::Invalid(errs));
    }
    if let ProposalContent::Agreement {
        preset,
        rules,
        instruction,
    } = content
    {
        return Ok(ApplyOutcome {
            proposal_id: p.id.clone(),
            changes: Vec::new(),
            agreement: Some(AgreementChange {
                preset: *preset,
                rules: rules.clone(),
                instruction: instruction.clone(),
            }),
        });
    }
    let r = resolve(&p.target, p.action, content, project_root, &limits)?;
    let whole = matches!(
        content,
        ProposalContent::Full { .. } | ProposalContent::None
    );
    if whole && p.action != ProposalAction::Add {
        let now_hash = r.current.as_deref().map(text::content_hash);
        if now_hash != p.base_hash {
            return Err(ProposalError::Stale(format!(
                "{} changed since the proposal was made",
                target_path(&p.target).unwrap_or_default()
            )));
        }
    }
    let mut w = Writer {
        root: project_root,
        backup: opts.backup_dir.clone(),
        changes: Vec::new(),
    };
    let new_text = r.new_text.as_deref().unwrap_or("");
    let main = main_parts(&p.target).unwrap_or_default();
    match &p.target {
        ProposalTarget::Guideline { .. } | ProposalTarget::ManualGuide => match p.action {
            ProposalAction::Remove => w.delete(&main)?,
            _ => w.write(&main, new_text)?,
        },
        ProposalTarget::Check { name } => {
            let cfg = checks_config_parts();
            match p.action {
                ProposalAction::Remove => {
                    let update = match read_rel(project_root, &cfg)? {
                        Some(cur) => remove_check_entry(&cur, name).map_err(ProposalError::Refused)?,
                        None => None,
                    };
                    w.delete(&main)?;
                    if let Some(t) = update {
                        w.write(&cfg, &t)?;
                    }
                }
                _ => {
                    // compute the checks.toml update before writing anything
                    let update = match content {
                        ProposalContent::Full { files, .. } if !files.is_empty() => {
                            let cur = read_rel(project_root, &cfg)?.unwrap_or_default();
                            Some(
                                upsert_check_entry(&cur, name, &files[0].text)
                                    .map_err(ProposalError::Refused)?,
                            )
                        }
                        _ => None,
                    };
                    w.write(&main, new_text)?;
                    if let Some(t) = update {
                        w.write(&cfg, &t)?;
                    }
                }
            }
        }
        ProposalTarget::Skill { name } => match p.action {
            ProposalAction::Remove => w.remove_dir(&skill_dir_parts(name))?,
            _ => {
                if let ProposalContent::Full { files, .. } = content {
                    for f in files {
                        let rel = fsutil::validate_rel_path(&f.path)
                            .map_err(|e| ProposalError::Invalid(vec![e]))?;
                        let mut parts = skill_dir_parts(name);
                        parts.extend(rel);
                        w.write(&parts, &f.text)?;
                    }
                }
                w.write(&main, new_text)?;
            }
        },
        ProposalTarget::WorkingAgreement => {}
    }
    Ok(ApplyOutcome {
        proposal_id: p.id.clone(),
        changes: w.changes,
        agreement: None,
    })
}

// ---------------------------------------------------------------------------
// proposals computed without a model

/// A draft computed by the app, with its origin.
#[derive(Clone, Debug, PartialEq)]
pub struct AutoDraft {
    pub draft: ProposalDraft,
    pub origin: ProposalOrigin,
}

fn started_ms(s: &SessionView) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(&s.started_at)
        .ok()
        .map(|t| t.timestamp_millis())
}

/// Removal drafts for skills not used in `settings.skill_unused_sessions` sessions.
///
/// Counted: sessions that started after the session of the last use (all sessions
/// when never used), after the skill folder was last modified (a new or edited skill
/// starts fresh), and in which the skill was available (when the log or `extras`
/// says which skills were). After a rejection (`state`), a skill is proposed again
/// only once another full window of sessions has passed.
pub fn unused_skill_removals(
    view: &LogView<'_>,
    extras: &Extras,
    skills_on_disk: &[SkillEntry],
    settings: &AuditSettings,
    state: &AuditState,
) -> Vec<AutoDraft> {
    let window = settings.skill_unused_sessions;
    if window == 0 {
        return Vec::new();
    }
    let inv = skills::skill_invocations(view);
    let mut out = Vec::new();
    for s in skills_on_disk {
        if skills::validate_skill_name(&s.name).is_err() {
            continue;
        }
        let fp = format!("skill:{}:remove", s.name);
        if let Some(rec) = state.rejected.get(&fp) {
            if (view.sessions_after(rec.last_seq) as u32) < window {
                continue;
            }
        }
        let uses = inv.get(&s.name).map(Vec::as_slice).unwrap_or(&[]);
        let last = uses.iter().max_by_key(|(_, e)| e.seq);
        let after_seq = last
            .and_then(|(sid, _)| view.session(sid))
            .map(|v| v.first_seq);
        let modified_ms = s
            .modified
            .map(|m| chrono::DateTime::<chrono::Utc>::from(m).timestamp_millis());
        let counted: Vec<&SessionView> = view
            .sessions
            .iter()
            .filter(|v| after_seq.is_none_or(|f| v.first_seq > f))
            .filter(|v| match (modified_ms, started_ms(v)) {
                (Some(m), Some(t)) => t >= m,
                _ => true,
            })
            .filter(|v| match skills::skills_available_in(extras, &v.id) {
                Some(list) => list.iter().any(|x| x == &s.name),
                None => true,
            })
            .collect();
        let n = counted.len() as u32;
        if n < window {
            continue;
        }
        let tokens = s
            .doc
            .as_ref()
            .map(|d| skills::standing_tokens(&s.name, &d.description, &CharEstimator))
            .unwrap_or(0);
        let mut evidence = Vec::new();
        let skill_path = if s.doc.is_some() {
            format!("{SKILLS_DIR}/{}/{SKILL_FILE}", s.name)
        } else {
            format!("{SKILLS_DIR}/{}", s.name)
        };
        evidence.push(Evidence {
            source: EvidenceSource::File {
                path: skill_path,
                line: None,
            },
            note: format!("the skill (about {tokens} tokens per session)"),
        });
        if let Some((sid, e)) = last {
            evidence.push(Evidence {
                source: EvidenceSource::Event {
                    session_id: Some(sid.clone()),
                    seq: e.seq,
                },
                note: "last use".into(),
            });
        }
        let skip = counted.len().saturating_sub(20);
        for v in &counted[skip..] {
            evidence.push(Evidence {
                source: EvidenceSource::Session {
                    session_id: v.id.clone(),
                },
                note: "available, not used".into(),
            });
        }
        let used = match last {
            Some((_, e)) => format!("last used {}", e.at),
            None => "never used".to_string(),
        };
        out.push(AutoDraft {
            draft: ProposalDraft {
                title: format!("Remove the unused skill \"{}\"", s.name),
                rationale: format!(
                    "The skill \"{}\" was not used in the last {n} sessions ({used}). Every session pays about {tokens} tokens for its description in the skill listing. Removing it deletes .driver/skills/{}/; it can be restored from version control or the personal library.",
                    s.name, s.name
                ),
                target: ProposalTarget::Skill {
                    name: s.name.clone(),
                },
                action: ProposalAction::Remove,
                content: ProposalContent::None,
                evidence,
            },
            origin: ProposalOrigin::Automatic {
                reason: format!("skill unused for {n} sessions"),
            },
        });
    }
    out
}

fn strip_bullet(t: &str) -> &str {
    let t = t.trim_start();
    for b in ["- [ ] ", "- [x] ", "- ", "* ", "+ ", "• "] {
        if let Some(r) = t.strip_prefix(b) {
            return r.trim_start();
        }
    }
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && digits < 4 {
        let rest = &t[digits..];
        if let Some(r) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return r.trim_start();
        }
    }
    t
}

/// Sentences of one line as sub-slices of it.
fn sentence_spans(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let b = line.as_bytes();
    for (i, c) in line.char_indices() {
        if matches!(c, '.' | '!' | '?' | ';') {
            let next = b.get(i + 1).copied();
            if next.is_none() || next.is_some_and(|n| n == b' ' || n == b'\t') {
                let s = line[start..=i].trim();
                if !s.is_empty() {
                    out.push(s);
                }
                start = i + 1;
            }
        }
    }
    let s = line[start..].trim();
    if !s.is_empty() {
        out.push(s);
    }
    out
}

fn offset_in(outer: &str, inner: &str) -> usize {
    inner.as_ptr() as usize - outer.as_ptr() as usize
}

struct CheckRule {
    file: String,
    rule: String,
    words: BTreeSet<String>,
}

fn best_rule<'r>(sentence: &str, rules: &'r [CheckRule]) -> Option<&'r CheckRule> {
    let words = similarity::content_words(sentence);
    if words.len() < similarity::MIN_WORDS || words.len() > similarity::MAX_WORDS {
        return None;
    }
    rules
        .iter()
        .filter(|r| r.words.intersection(&words).count() >= similarity::MIN_WORDS)
        .map(|r| (r, similarity::jaccard(&r.words, &words)))
        .filter(|(_, j)| *j >= ENFORCED_THRESHOLD)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(r, _)| r)
}

/// Drafts removing guideline sentences that say what a check already enforces: a
/// check's `rule` (else its `description`) from `checks.toml` is compared with every
/// sentence of every guideline (code blocks, headings and tables skipped). A whole
/// bullet or line goes when all its sentences match, else the matching sentences.
/// When nothing is left of a guideline, the draft removes the guideline.
pub fn enforced_rule_removals(set: &InstructionSet) -> Vec<AutoDraft> {
    let rules: Vec<CheckRule> = set
        .of_kind(InstructionKind::Check)
        .filter_map(|d| {
            let rule = d.rule.clone().or_else(|| d.description.clone())?;
            let words = similarity::content_words(&rule);
            (words.len() >= similarity::MIN_WORDS).then(|| CheckRule {
                file: d.name.clone(),
                rule,
                words,
            })
        })
        .collect();
    if rules.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for g in set.of_kind(InstructionKind::Guideline) {
        let full = g.main_text();
        let text = full.strip_prefix('\u{feff}').unwrap_or(full);
        let body_start = match text::split_front_matter(text) {
            Ok((_, body)) if text.ends_with(body) => text.len() - body.len(),
            _ => continue,
        };
        let mut edits: Vec<TextEdit> = Vec::new();
        let mut found: Vec<(u32, String, &CheckRule)> = Vec::new();
        let mut offset = body_start;
        let mut in_fence = false;
        for raw in text[body_start..].split_inclusive('\n') {
            let line_start = offset;
            offset += raw.len();
            let line = raw.trim_end_matches('\n');
            let t = line.trim();
            if t.starts_with("```") || t.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence
                || t.is_empty()
                || t.starts_with('#')
                || t.starts_with('|')
                || t.starts_with('<')
                || t.starts_with('>')
            {
                continue;
            }
            let content = strip_bullet(t);
            let spans = sentence_spans(content);
            let matched: Vec<(&str, &CheckRule)> = spans
                .iter()
                .filter_map(|s| best_rule(s, &rules).map(|r| (*s, r)))
                .collect();
            if matched.is_empty() {
                continue;
            }
            let line_no = text::line_of(text, line_start);
            let mut line_edits = Vec::new();
            if matched.len() == spans.len() {
                line_edits.push(raw.to_string());
            } else {
                for (s, _) in &matched {
                    let start = offset_in(line, s);
                    let mut end = start + s.len();
                    let mut st = start;
                    while line[end..].starts_with(' ') {
                        end += 1;
                    }
                    if end == line.len() {
                        // last sentence: take the space before it instead
                        end = start + s.len();
                        while st > 0 && line[..st].ends_with(' ') {
                            st -= 1;
                        }
                    }
                    line_edits.push(line[st..end].to_string());
                }
            }
            if line_edits.iter().all(|o| text.matches(o.as_str()).count() == 1) {
                edits.extend(line_edits.into_iter().map(|old| TextEdit {
                    old,
                    new: String::new(),
                }));
                found.extend(
                    matched
                        .iter()
                        .map(|(s, r)| (line_no, (*s).to_string(), *r)),
                );
            }
        }
        if edits.is_empty() {
            continue;
        }
        let Ok(result) = apply_edits(text, &edits) else { continue };
        let remaining = guidelines::parse_guideline(&format!("{}.md", g.name), &result);
        let remove_all = remaining.body.trim().is_empty();
        let path = g.main_path();
        let mut evidence: Vec<Evidence> = Vec::new();
        let mut rationale = String::from(
            "These sentences state rules that a check already enforces. Prose rules cost tokens in every session; the check enforces them whether or not the agent reads them.\n",
        );
        for (line, sentence, r) in &found {
            let check = Evidence {
                source: EvidenceSource::Check {
                    check: r.file.clone(),
                },
                note: format!("enforces: {}", text::clip(&r.rule, 160)),
            };
            if !evidence.contains(&check) {
                evidence.push(check);
            }
            evidence.push(Evidence {
                source: EvidenceSource::File {
                    path: path.clone(),
                    line: Some(*line),
                },
                note: text::clip(sentence, 160),
            });
            rationale.push_str(&format!(
                "- \"{}\" (line {line}) is enforced by the check {} (\"{}\")\n",
                text::clip(sentence, 160),
                r.file,
                text::clip(&r.rule, 160)
            ));
        }
        let (title, action, content) = if remove_all {
            (
                format!(
                    "Remove the guideline \"{}\": checks enforce all its rules",
                    g.name
                ),
                ProposalAction::Remove,
                ProposalContent::None,
            )
        } else {
            (
                format!(
                    "Drop rules from the guideline \"{}\" that checks already enforce",
                    g.name
                ),
                ProposalAction::Edit,
                ProposalContent::Patch { edits },
            )
        };
        out.push(AutoDraft {
            draft: ProposalDraft {
                title,
                rationale: rationale.trim_end().to_string(),
                target: ProposalTarget::Guideline {
                    name: g.name.clone(),
                },
                action,
                content,
                evidence,
            },
            origin: ProposalOrigin::Automatic {
                reason: "prose rule already enforced by a check".into(),
            },
        });
    }
    out
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::testutil::Log;
    use driver_proto::agreement::{PermissionRule, RuleAction};
    use driver_proto::SessionId;
    use serde_json::json;

    const NOW: &str = "2026-11-17T10:00:00.000Z";

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn read(root: &Path, rel: &str) -> String {
        std::fs::read_to_string(root.join(rel)).unwrap()
    }

    const RUST_MD: &str = "---\ntitle: Rust\napplies_to: [\"**/*.rs\"]\n---\n\n- Run `cargo fmt --all` before committing.\n- Never leave TODO comments in Rust code.\n- Prefer `thiserror` for error types.\n";

    fn project() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, ".driver/guidelines/rust.md", RUST_MD);
        write(
            r,
            ".driver/skills/deploy/SKILL.md",
            "---\nname: deploy\ndescription: Deploy the service to staging with the release script.\n---\n\nRun `scripts/deploy.ps1 -Env staging`.\n",
        );
        write(r, ".driver/skills/deploy/.driver-library", "base: fnv64:0\n");
        write(r, ".driver/checks/no-todo.ps1", "if (Select-String -Path *.rs -Pattern TODO) { exit 1 }\n");
        write(
            r,
            ".driver/checks/checks.toml",
            "# checks of this project\n[[check]]\nfile = \"no-todo.ps1\"\nrule = \"Rust code must not contain TODO comments\"\n",
        );
        write(r, ".driver/manual.md", "# Working on this project by hand\n\nRun `cargo test`.\n");
        write(r, "src/main.rs", "fn main() {}\n");
        d
    }

    fn file_ev(path: &str) -> Vec<Evidence> {
        vec![Evidence {
            source: EvidenceSource::File {
                path: path.into(),
                line: None,
            },
            note: String::new(),
        }]
    }

    fn draft(target: ProposalTarget, action: ProposalAction, content: ProposalContent) -> ProposalDraft {
        ProposalDraft {
            title: "A change".into(),
            rationale: "because".into(),
            target,
            action,
            content,
            evidence: file_ev("src/main.rs"),
        }
    }

    fn full(t: &str) -> ProposalContent {
        ProposalContent::Full {
            text: t.into(),
            files: Vec::new(),
        }
    }

    fn origin() -> ProposalOrigin {
        ProposalOrigin::Audit { session_id: None }
    }

    fn accepted(p: Proposal) -> Proposal {
        Proposal {
            state: ProposalState::Accepted,
            ..p
        }
    }

    const GUIDE: &str = "---\ntitle: Tests\n---\n\nWrite a test for every bug fix.\n";
    const SKILL: &str = "---\nname: release-notes\ndescription: Write release notes from the merged changesets.\n---\n\nRead the changesets, then run scripts/gen.py.\n";

    #[test]
    fn hostile_names_and_paths_are_rejected() {
        let d = project();
        let ctx = ValidateContext::new(d.path());
        let targets = [
            ProposalTarget::Guideline { name: "../evil".into() },
            ProposalTarget::Guideline { name: "..\\evil".into() },
            ProposalTarget::Guideline { name: "C:evil".into() },
            ProposalTarget::Guideline { name: "/abs".into() },
            ProposalTarget::Guideline { name: "CON".into() },
            ProposalTarget::Guideline { name: "nul.txt".into() },
            ProposalTarget::Guideline { name: ".hidden".into() },
            ProposalTarget::Guideline { name: "a/b".into() },
            ProposalTarget::Guideline { name: "rust.md".into() },
            ProposalTarget::Guideline { name: "x:stream".into() },
            ProposalTarget::Guideline { name: "trailing.".into() },
            ProposalTarget::Skill { name: "../x".into() },
            ProposalTarget::Skill { name: "Deploy".into() },
            ProposalTarget::Skill { name: "claude-helper".into() },
            ProposalTarget::Check { name: "x.exe".into() },
            ProposalTarget::Check { name: "x.ps1.txt".into() },
            ProposalTarget::Check { name: "x.txt.ps1".into() },
            ProposalTarget::Check { name: "../x.ps1".into() },
            ProposalTarget::Check { name: "noext".into() },
        ];
        for t in targets {
            let r = validate_draft(&draft(t.clone(), ProposalAction::Add, full("text\n")), &ctx);
            assert!(r.is_err(), "{t:?} accepted");
        }
        // hostile extra-file paths in a skill
        for path in [
            "../../evil.txt",
            "C:/evil.txt",
            "/abs.txt",
            "\\\\server\\share\\x",
            ".git/config",
            "sub/../../x",
            "SKILL.md",
            "a.exe",
            "a\\..\\..\\b",
            "aux/x.md",
            "x.md:stream",
        ] {
            let c = ProposalContent::Full {
                text: SKILL.into(),
                files: vec![ProposalFile {
                    path: path.into(),
                    text: "x".into(),
                }],
            };
            let r = validate_draft(
                &draft(
                    ProposalTarget::Skill { name: "release-notes".into() },
                    ProposalAction::Add,
                    c,
                ),
                &ctx,
            );
            assert!(r.is_err(), "{path:?} accepted");
        }
        // a hand-crafted accepted proposal is re-validated by apply
        let mut p = new_proposal(
            draft(
                ProposalTarget::Guideline { name: "tests".into() },
                ProposalAction::Add,
                full(GUIDE),
            ),
            origin(),
            &ctx,
            NOW,
        )
        .unwrap();
        p.target = ProposalTarget::Guideline { name: "../../evil".into() };
        let p = accepted(p);
        assert!(matches!(apply(&p, d.path()), Err(ProposalError::Invalid(_))));
        assert!(!d.path().join("evil.md").exists());
        assert!(!d.path().parent().unwrap().join("evil.md").exists());
    }

    #[test]
    fn add_guideline_cost_store_decide_apply() {
        let d = project();
        let store_dir = tempfile::tempdir().unwrap();
        let store = ProposalStore::new(store_dir.path().join("proposals"));
        let ctx = ValidateContext::new(d.path());
        let p = new_proposal(
            draft(
                ProposalTarget::Guideline { name: "tests".into() },
                ProposalAction::Add,
                full(GUIDE),
            ),
            origin(),
            &ctx,
            NOW,
        )
        .unwrap();
        assert!(p.id.starts_with("p-") && p.id.len() == 14);
        assert_eq!(p.fingerprint, "guideline:tests:add");
        assert_eq!(p.base_hash, None);
        assert!(p.cost.delta_tokens > 0, "{:?}", p.cost);
        assert_eq!(p.cost.after_tokens as i64 - p.cost.before_tokens as i64, p.cost.delta_tokens);
        store.save(&p).unwrap();
        let (all, problems) = store.list().unwrap();
        assert_eq!(all, vec![p.clone()]);
        assert!(problems.is_empty());
        assert_eq!(store.open_fingerprints().unwrap().len(), 1);

        // not applied before acceptance
        assert!(matches!(apply(&p, d.path()), Err(ProposalError::State(_))));
        let p = store.decide(&p.id, Decision::Accept, &ctx, NOW).unwrap();
        assert_eq!(p.state, ProposalState::Accepted);
        assert!(matches!(
            store.decide(&p.id, Decision::Accept, &ctx, NOW),
            Err(ProposalError::State(_))
        ));
        let out = apply(&p, d.path()).unwrap();
        assert_eq!(
            out.changes,
            vec![FileChange {
                path: ".driver/guidelines/tests.md".into(),
                kind: FileChangeKind::Created,
                bytes: GUIDE.len() as u64,
            }]
        );
        assert_eq!(read(d.path(), ".driver/guidelines/tests.md"), GUIDE);
        let p = store.mark_applied(&p.id, NOW).unwrap();
        assert!(matches!(apply(&p, d.path()), Err(ProposalError::State(_))));
        // adding it again is refused: it exists now
        let again = validate_draft(
            &draft(
                ProposalTarget::Guideline { name: "tests".into() },
                ProposalAction::Add,
                full(GUIDE),
            ),
            &ctx,
        );
        assert!(again.unwrap_err()[0].contains("already exists"));
        assert!(store.delete(&p.id).unwrap());
        assert!(matches!(store.load(&p.id), Err(ProposalError::NotFound(_))));
        assert!(store.path_of("../x").is_err());
    }

    #[test]
    fn patch_keeps_crlf_and_detects_staleness() {
        let d = project();
        let crlf = RUST_MD.replace('\n', "\r\n");
        write(d.path(), ".driver/guidelines/rust.md", &crlf);
        let ctx = ValidateContext::new(d.path());
        let patch = ProposalContent::Patch {
            edits: vec![TextEdit {
                old: "- Prefer `thiserror` for error types.\n".into(),
                new: "- Prefer `thiserror` for error types in libraries, `anyhow` in binaries.\n".into(),
            }],
        };
        let target = ProposalTarget::Guideline { name: "rust".into() };
        let p = new_proposal(draft(target.clone(), ProposalAction::Edit, patch.clone()), origin(), &ctx, NOW).unwrap();
        assert!(p.base_hash.is_some());
        let out = apply(&accepted(p), d.path()).unwrap();
        assert_eq!(out.changes[0].kind, FileChangeKind::Modified);
        let now = read(d.path(), ".driver/guidelines/rust.md");
        assert!(now.contains("`anyhow` in binaries.\r\n"));
        assert!(!now.replace("\r\n", "").contains('\n'), "line endings stay CRLF");

        // the patch no longer applies: stale
        let p2 = new_proposal(
            draft(
                target.clone(),
                ProposalAction::Edit,
                ProposalContent::Patch {
                    edits: vec![TextEdit {
                        old: "Never leave TODO comments".into(),
                        new: "Do not leave TODO comments".into(),
                    }],
                },
            ),
            origin(),
            &ctx,
            NOW,
        )
        .unwrap();
        write(d.path(), ".driver/guidelines/rust.md", RUST_MD.replace("Never leave", "Avoid").as_str());
        assert!(matches!(apply(&accepted(p2), d.path()), Err(ProposalError::Stale(_))));

        // a full replacement made against older content: stale
        let p3 = new_proposal(
            draft(target.clone(), ProposalAction::Edit, full("---\ntitle: Rust\n---\n\nShort.\n")),
            origin(),
            &ctx,
            NOW,
        )
        .unwrap();
        write(d.path(), ".driver/guidelines/rust.md", "---\ntitle: Rust\n---\n\nChanged by the user.\n");
        assert!(matches!(apply(&accepted(p3), d.path()), Err(ProposalError::Stale(_))));

        // an ambiguous or missing patch is invalid at creation
        let bad = validate_draft(
            &draft(
                target,
                ProposalAction::Edit,
                ProposalContent::Patch {
                    edits: vec![TextEdit {
                        old: "not there".into(),
                        new: String::new(),
                    }],
                },
            ),
            &ctx,
        );
        assert!(bad.is_err());
    }

    #[test]
    fn format_and_shape_rules() {
        let d = project();
        let ctx = ValidateContext::new(d.path());
        // SKILL.md without description
        let r = validate_draft(
            &draft(
                ProposalTarget::Skill { name: "x-y".into() },
                ProposalAction::Add,
                full("---\nname: x-y\n---\n\nBody.\n"),
            ),
            &ctx,
        );
        assert!(r.unwrap_err().iter().any(|e| e.contains("description")));
        // guideline with unknown front matter
        let r = validate_draft(
            &draft(
                ProposalTarget::Guideline { name: "g".into() },
                ProposalAction::Add,
                full("---\nmodel: x\n---\n\nText.\n"),
            ),
            &ctx,
        );
        assert!(r.is_err());
        // check edits must carry the full script
        let r = validate_draft(
            &draft(
                ProposalTarget::Check { name: "no-todo.ps1".into() },
                ProposalAction::Edit,
                ProposalContent::Patch {
                    edits: vec![TextEdit {
                        old: "exit 1".into(),
                        new: "exit 2".into(),
                    }],
                },
            ),
            &ctx,
        );
        assert!(r.unwrap_err().iter().any(|e| e.contains("full script")));
        // removal with content, addition with a patch, edit without change
        assert!(validate_draft(
            &draft(ProposalTarget::ManualGuide, ProposalAction::Remove, full("x")),
            &ctx
        )
        .is_err());
        assert!(validate_draft(
            &draft(
                ProposalTarget::Guideline { name: "new".into() },
                ProposalAction::Add,
                ProposalContent::Patch { edits: vec![] }
            ),
            &ctx
        )
        .is_err());
        let same = validate_draft(
            &draft(ProposalTarget::Guideline { name: "rust".into() }, ProposalAction::Edit, full(RUST_MD)),
            &ctx,
        );
        assert!(same.unwrap_err().iter().any(|e| e.contains("changes nothing")));
        // edit of something missing
        assert!(validate_draft(
            &draft(ProposalTarget::Guideline { name: "missing".into() }, ProposalAction::Edit, full(GUIDE)),
            &ctx
        )
        .is_err());
        // multi-line title, no evidence, NUL bytes, oversize
        let mut dr = draft(ProposalTarget::Guideline { name: "t2".into() }, ProposalAction::Add, full(GUIDE));
        dr.title = "a\nb".into();
        dr.evidence.clear();
        let errs = validate_draft(&dr, &ctx).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("single line")));
        assert!(errs.iter().any(|e| e.contains("evidence")));
        let dr = draft(
            ProposalTarget::Guideline { name: "t3".into() },
            ProposalAction::Add,
            full(&format!("{GUIDE}{}", "x".repeat(300 * 1024))),
        );
        assert!(validate_draft(&dr, &ctx).is_err());
        let dr = draft(ProposalTarget::Guideline { name: "t4".into() }, ProposalAction::Add, full("---\n---\nA\0B\n"));
        assert!(validate_draft(&dr, &ctx).is_err());
        // agreement content only for the working agreement and vice versa
        let agreement = ProposalContent::Agreement {
            preset: None,
            rules: vec![PermissionRule {
                action: RuleAction::Allow,
                tool: "Bash".into(),
                pattern: Some("cargo test*".into()),
                reason: None,
                source: Default::default(),
            }],
            instruction: Some("you may always run the tests".into()),
        };
        assert!(validate_draft(&draft(ProposalTarget::ManualGuide, ProposalAction::Edit, agreement.clone()), &ctx).is_err());
        assert!(validate_draft(&draft(ProposalTarget::WorkingAgreement, ProposalAction::Add, full("x")), &ctx).is_err());
        assert!(validate_draft(&draft(ProposalTarget::WorkingAgreement, ProposalAction::Add, agreement), &ctx).is_ok());
    }

    #[test]
    fn working_agreement_returns_rules_and_writes_nothing() {
        let d = project();
        let ctx = ValidateContext::new(d.path());
        let rules = vec![PermissionRule {
            action: RuleAction::Allow,
            tool: "Bash".into(),
            pattern: Some("cargo test*".into()),
            reason: Some("the user approves this every time".into()),
            source: Default::default(),
        }];
        let p = new_proposal(
            draft(
                ProposalTarget::WorkingAgreement,
                ProposalAction::Add,
                ProposalContent::Agreement {
                    preset: None,
                    rules: rules.clone(),
                    instruction: None,
                },
            ),
            origin(),
            &ctx,
            NOW,
        )
        .unwrap();
        assert!(p.fingerprint.starts_with("agreement:add:"));
        assert_eq!(p.cost, ContextCost::default());
        let before = RepoSnapshot::take(d.path());
        let out = apply(&accepted(p), d.path()).unwrap();
        assert!(out.changes.is_empty());
        assert_eq!(out.agreement.unwrap().rules, rules);
        assert_eq!(RepoSnapshot::take(d.path()), before);
    }

    /// All files and their contents below a root.
    #[derive(Debug, PartialEq)]
    struct RepoSnapshot(Vec<(String, Vec<u8>)>);

    impl RepoSnapshot {
        fn take(root: &Path) -> RepoSnapshot {
            let mut files = Vec::new();
            let mut dirs = Vec::new();
            collect_tree(root, &[], 0, &mut files, &mut dirs).unwrap();
            RepoSnapshot(
                files
                    .into_iter()
                    .map(|f| {
                        let bytes = std::fs::read(fsutil::join_parts(root, &f)).unwrap();
                        (f.join("/"), bytes)
                    })
                    .collect(),
            )
        }
    }

    #[test]
    fn check_add_edit_remove_with_checks_toml() {
        let d = project();
        let ctx = ValidateContext::new(d.path());
        let script = "cargo fmt --all -- --check\r\nexit $LASTEXITCODE\r\n";
        let frag = "[[check]]\nfile = \"fmt.ps1\"\nrule = \"Rust code is formatted with rustfmt\"\napplies_to = [\"**/*.rs\"]\n";
        let c = ProposalContent::Full {
            text: script.into(),
            files: vec![ProposalFile {
                path: "checks.toml".into(),
                text: frag.into(),
            }],
        };
        let p = new_proposal(
            draft(ProposalTarget::Check { name: "fmt.ps1".into() }, ProposalAction::Add, c),
            origin(),
            &ctx,
            NOW,
        )
        .unwrap();
        // the full script is in the proposal for the user to read
        assert!(matches!(&p.content, ProposalContent::Full { text, .. } if text.contains("cargo fmt")));
        let out = apply(&accepted(p), d.path()).unwrap();
        let paths: Vec<&str> = out.changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, [".driver/checks/fmt.ps1", ".driver/checks/checks.toml"]);
        assert_eq!(read(d.path(), ".driver/checks/fmt.ps1"), "cargo fmt --all -- --check\nexit $LASTEXITCODE\n");
        let cfg_text = read(d.path(), ".driver/checks/checks.toml");
        let cfg = checks::parse_checks_toml(&cfg_text);
        assert!(cfg.problems.is_empty(), "{:?}", cfg.problems);
        assert_eq!(cfg.entries.len(), 2);
        assert!(cfg_text.starts_with("# checks of this project\n"));
        let disc = checks::discover_checks(d.path(), 120);
        assert!(disc.problems.is_empty(), "{:?}", disc.problems);

        // a bad fragment is refused
        let bad = ProposalContent::Full {
            text: "exit 0\n".into(),
            files: vec![ProposalFile {
                path: "checks.toml".into(),
                text: "[[check]]\nfile = \"other.ps1\"\n".into(),
            }],
        };
        assert!(validate_draft(&draft(ProposalTarget::Check { name: "x.ps1".into() }, ProposalAction::Add, bad), &ctx).is_err());

        // remove: the script and its checks.toml entry go, the other entry stays
        let p = new_proposal(
            draft(ProposalTarget::Check { name: "no-todo.ps1".into() }, ProposalAction::Remove, ProposalContent::None),
            origin(),
            &ctx,
            NOW,
        )
        .unwrap();
        let out = apply(&accepted(p), d.path()).unwrap();
        assert_eq!(out.changes[0].kind, FileChangeKind::Deleted);
        assert!(!d.path().join(".driver/checks/no-todo.ps1").exists());
        let cfg = checks::parse_checks_toml(&read(d.path(), ".driver/checks/checks.toml"));
        assert!(cfg.problems.is_empty());
        assert_eq!(cfg.entries.len(), 1);
        assert_eq!(cfg.entries[0].file, "fmt.ps1");
    }

    #[test]
    fn checks_toml_line_editing() {
        let t = "# header comment\n\n[[check]]\nfile = \"a.ps1\" # the a check\nrule = \"A\"\n\n# about b\n[[check]]\nfile = \"b.sh\"\napplies_to = [\n  \"src/**\",\n]\n";
        let up = upsert_check_entry(t, "a.ps1", "[[check]]\nfile = \"a.ps1\"\nrule = \"A2\"\n").unwrap();
        assert!(up.contains("rule = \"A2\"") && !up.contains("rule = \"A\"\n"));
        assert!(up.contains("# about b\n[[check]]\nfile = \"b.sh\""));
        assert!(up.starts_with("# header comment\n"));
        let rm = remove_check_entry(&up, "b.sh").unwrap().unwrap();
        assert!(!rm.contains("b.sh"));
        assert!(rm.contains("# about b"), "comments are kept: {rm}");
        assert_eq!(checks::parse_checks_toml(&rm).entries.len(), 1);
        assert_eq!(remove_check_entry(&rm, "zzz.ps1").unwrap(), None);
        let added = upsert_check_entry("", "c.py", "[[check]]\nfile = \"c.py\"\n").unwrap();
        assert_eq!(added, "[[check]]\nfile = \"c.py\"\n");
        // inline-array configurations cannot be edited safely
        assert!(upsert_check_entry("check = [{ file = \"a.ps1\" }]\n", "c.py", "[[check]]\nfile = \"c.py\"\n").is_err());
    }

    #[test]
    fn skill_add_with_files_then_remove_with_backup() {
        let d = project();
        let ctx = ValidateContext::new(d.path());
        let c = ProposalContent::Full {
            text: SKILL.into(),
            files: vec![
                ProposalFile {
                    path: "scripts/gen.py".into(),
                    text: "print('notes')\n".into(),
                },
                ProposalFile {
                    path: "reference/format.md".into(),
                    text: "# Format\n".into(),
                },
            ],
        };
        let p = new_proposal(
            draft(ProposalTarget::Skill { name: "release-notes".into() }, ProposalAction::Add, c),
            origin(),
            &ctx,
            NOW,
        )
        .unwrap();
        assert!(p.cost.delta_tokens > 0);
        let out = apply(&accepted(p), d.path()).unwrap();
        let paths: Vec<&str> = out.changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                ".driver/skills/release-notes/scripts/gen.py",
                ".driver/skills/release-notes/reference/format.md",
                ".driver/skills/release-notes/SKILL.md"
            ]
        );
        assert_eq!(read(d.path(), ".driver/skills/release-notes/scripts/gen.py"), "print('notes')\n");

        // remove the deploy skill (with its dotfile) and keep a backup
        let p = new_proposal(
            draft(ProposalTarget::Skill { name: "deploy".into() }, ProposalAction::Remove, ProposalContent::None),
            origin(),
            &ctx,
            NOW,
        )
        .unwrap();
        assert!(p.cost.delta_tokens < 0);
        let backup = tempfile::tempdir().unwrap();
        let out = apply_with(
            &accepted(p),
            d.path(),
            &ApplyOptions {
                backup_dir: Some(backup.path().to_path_buf()),
            },
        )
        .unwrap();
        assert_eq!(out.changes.len(), 2);
        assert!(out.changes.iter().all(|c| c.kind == FileChangeKind::Deleted));
        assert!(!d.path().join(".driver/skills/deploy").exists());
        assert!(backup.path().join(".driver/skills/deploy/SKILL.md").is_file());
        assert!(d.path().join(".driver/skills/release-notes").is_dir());
    }

    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) -> bool {
        std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[cfg(windows)]
    #[test]
    fn writes_through_junctions_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("repo");
        let outside = d.path().join("outside");
        std::fs::create_dir_all(root.join(".driver")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        write(&root, "src/main.rs", "fn main() {}\n");
        if !junction(&root.join(".driver").join("guidelines"), &outside) {
            return; // mklink unavailable
        }
        let ctx = ValidateContext::new(&root);
        let dr = draft(ProposalTarget::Guideline { name: "tests".into() }, ProposalAction::Add, full(GUIDE));
        assert!(validate_draft(&dr, &ctx).is_err());
        // even a proposal that was validated before the junction appeared
        let p = Proposal {
            id: "p-000000000001".into(),
            created: NOW.into(),
            title: "t".into(),
            rationale: String::new(),
            target: dr.target.clone(),
            action: dr.action,
            content: dr.content.clone(),
            evidence: dr.evidence.clone(),
            cost: ContextCost::default(),
            origin: origin(),
            state: ProposalState::Accepted,
            base_hash: None,
            fingerprint: "guideline:tests:add".into(),
            edited_content: None,
            decided: None,
            decision_note: None,
            applied: None,
        };
        assert!(matches!(apply(&p, &root), Err(ProposalError::Refused(_))));
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

        // a skill folder containing a junction is not removed
        std::fs::create_dir_all(root.join(".driver/skills/s1")).unwrap();
        write(&root, ".driver/skills/s1/SKILL.md", "---\nname: s1\ndescription: d\n---\n\nx\n");
        write(&outside, "keep.txt", "precious");
        if junction(&root.join(".driver/skills/s1/data"), &outside) {
            let mut p2 = p.clone();
            p2.target = ProposalTarget::Skill { name: "s1".into() };
            p2.action = ProposalAction::Remove;
            p2.content = ProposalContent::None;
            p2.base_hash = Some(text::content_hash("---\nname: s1\ndescription: d\n---\n\nx\n"));
            assert!(matches!(apply(&p2, &root), Err(ProposalError::Refused(_))));
            assert!(outside.join("keep.txt").exists());
            assert!(root.join(".driver/skills/s1/SKILL.md").exists());
        }
    }

    #[test]
    fn decisions_and_edited_acceptance() {
        let d = project();
        let ctx = ValidateContext::new(d.path());
        let mut p = new_proposal(
            draft(ProposalTarget::ManualGuide, ProposalAction::Edit, full("# Manual\n\nRun `cargo test --all`.\n")),
            origin(),
            &ctx,
            NOW,
        )
        .unwrap();
        assert_eq!(p.cost, ContextCost::default(), "the manual is not in the context");
        let mut p_bad = p.clone();
        assert!(matches!(
            decide(&mut p_bad, Decision::AcceptEdited(ProposalContent::None), &ctx, NOW),
            Err(ProposalError::Invalid(_))
        ));
        assert_eq!(p_bad.state, ProposalState::Pending);
        decide(
            &mut p,
            Decision::AcceptEdited(full("# Manual\n\nRun `cargo test --workspace`.\n")),
            &ctx,
            NOW,
        )
        .unwrap();
        assert_eq!(p.state, ProposalState::EditedAccepted);
        apply(&p, d.path()).unwrap();
        assert!(read(d.path(), ".driver/manual.md").contains("--workspace"));

        let mut r = new_proposal(
            draft(ProposalTarget::Guideline { name: "rust".into() }, ProposalAction::Remove, ProposalContent::None),
            origin(),
            &ctx,
            NOW,
        )
        .unwrap();
        decide(&mut r, Decision::Reject { note: Some("  keep it  ".into()) }, &ctx, NOW).unwrap();
        assert_eq!(r.decision_note.as_deref(), Some("keep it"));
        assert!(matches!(apply(&r, d.path()), Err(ProposalError::State(_))));
        let mut state = AuditState::default();
        state.record_rejection(&r, 10);
        assert!(!should_raise(&state, &BTreeSet::new(), &r));
        let mut again = r.clone();
        again.evidence.push(Evidence {
            source: EvidenceSource::Event { session_id: None, seq: 11 },
            note: String::new(),
        });
        assert!(should_raise(&state, &BTreeSet::new(), &again));
        let open: BTreeSet<String> = [again.fingerprint.clone()].into();
        assert!(!should_raise(&state, &open, &again));
    }

    #[test]
    fn evidence_checks() {
        let d = project();
        let mut log = Log::new();
        log.start("s1", "C:/w/s1");
        let seq = log.user("s1", "hello");
        let checker = log_evidence_checker(&log.events, d.path());
        let ctx = ValidateContext::new(d.path()).with_evidence_check(&checker);
        let ev = |source: EvidenceSource| Evidence {
            source,
            note: String::new(),
        };
        let good = [
            ev(EvidenceSource::Event { session_id: Some(SessionId("s1".into())), seq }),
            ev(EvidenceSource::Session { session_id: SessionId("s1".into()) }),
            ev(EvidenceSource::File { path: ".driver/guidelines/rust.md".into(), line: Some(7) }),
            ev(EvidenceSource::File { path: "src\\main.rs".into(), line: None }),
            ev(EvidenceSource::Check { check: "no-todo.ps1".into() }),
        ];
        for e in good {
            let mut dr = draft(ProposalTarget::Guideline { name: "tests".into() }, ProposalAction::Add, full(GUIDE));
            dr.evidence = vec![e.clone()];
            assert!(validate_draft(&dr, &ctx).is_ok(), "{e:?}");
        }
        let bad = [
            ev(EvidenceSource::Event { session_id: None, seq: 999 }),
            ev(EvidenceSource::Event { session_id: Some(SessionId("s2".into())), seq }),
            ev(EvidenceSource::Session { session_id: SessionId("nope".into()) }),
            ev(EvidenceSource::File { path: "../outside.txt".into(), line: None }),
            ev(EvidenceSource::File { path: "C:/Windows/win.ini".into(), line: None }),
            ev(EvidenceSource::File { path: "src/missing.rs".into(), line: None }),
            ev(EvidenceSource::File { path: "src/main.rs".into(), line: Some(50) }),
            ev(EvidenceSource::Check { check: "missing.ps1".into() }),
            ev(EvidenceSource::CliSession { cli_session_id: "abc".into(), line: Some(1), uuid: None }),
            ev(EvidenceSource::ReferenceFile { repo: "r".into(), path: "CLAUDE.md".into(), line: None }),
        ];
        for e in bad {
            let mut dr = draft(ProposalTarget::Guideline { name: "tests".into() }, ProposalAction::Add, full(GUIDE));
            dr.evidence = vec![e.clone()];
            assert!(validate_draft(&dr, &ctx).is_err(), "{e:?}");
        }
    }

    /// A work session cites itself, its own events, files (in its worktree or the
    /// project) and checks; never another session, CLI history or a reference repo.
    #[test]
    fn work_session_evidence_checks() {
        let d = project();
        let ws = tempfile::tempdir().unwrap();
        write(ws.path(), "src/new.rs", "fn a() {}\nfn b() {}\n");
        let mut log = Log::new();
        log.start("s1", "C:/w/s1");
        let mine = log.user("s1", "hello");
        log.start("s2", "C:/w/s2");
        let theirs = log.user("s2", "hi");
        let me = SessionId("s1".into());
        let checker = work_session_evidence_checker(&log.events, d.path(), Some(ws.path()), &me);
        let ctx = ValidateContext::new(d.path()).with_evidence_check(&checker);
        let ev = |source: EvidenceSource| Evidence {
            source,
            note: String::new(),
        };
        let good = [
            ev(EvidenceSource::Event { session_id: None, seq: mine }),
            ev(EvidenceSource::Event { session_id: Some(me.clone()), seq: mine }),
            ev(EvidenceSource::Session { session_id: me.clone() }),
            ev(EvidenceSource::File { path: "src/new.rs".into(), line: Some(2) }),
            ev(EvidenceSource::File { path: "src/main.rs".into(), line: Some(1) }),
            ev(EvidenceSource::Check { check: "no-todo.ps1".into() }),
        ];
        for e in good {
            let mut dr = draft(ProposalTarget::Guideline { name: "tests".into() }, ProposalAction::Add, full(GUIDE));
            dr.evidence = vec![e.clone()];
            assert!(validate_draft(&dr, &ctx).is_ok(), "{e:?}");
        }
        let bad = [
            ev(EvidenceSource::Event { session_id: None, seq: theirs }),
            ev(EvidenceSource::Event { session_id: Some(SessionId("s2".into())), seq: theirs }),
            ev(EvidenceSource::Event { session_id: None, seq: 999 }),
            ev(EvidenceSource::Session { session_id: SessionId("s2".into()) }),
            ev(EvidenceSource::File { path: "src/new.rs".into(), line: Some(3) }),
            ev(EvidenceSource::File { path: "src/missing.rs".into(), line: None }),
            ev(EvidenceSource::CliSession { cli_session_id: "abc".into(), line: Some(1), uuid: None }),
            ev(EvidenceSource::ReferenceFile { repo: "r".into(), path: "CLAUDE.md".into(), line: None }),
        ];
        for e in bad {
            let mut dr = draft(ProposalTarget::Guideline { name: "tests".into() }, ProposalAction::Add, full(GUIDE));
            dr.evidence = vec![e.clone()];
            assert!(validate_draft(&dr, &ctx).is_err(), "{e:?}");
        }
    }

    /// The work-session origin has its own tag; stored proposals of the older
    /// origins still read.
    #[test]
    fn work_session_origin_serializes() {
        let o = ProposalOrigin::WorkSession { session_id: SessionId("s1".into()) };
        let v = serde_json::to_value(&o).unwrap();
        assert_eq!(v, serde_json::json!({"type": "work_session", "session_id": "s1"}));
        assert_eq!(serde_json::from_value::<ProposalOrigin>(v).unwrap(), o);
        let old: ProposalOrigin = serde_json::from_str(r#"{"type":"audit"}"#).unwrap();
        assert_eq!(old, ProposalOrigin::Audit { session_id: None });
    }

    #[test]
    fn proposal_json_roundtrip() {
        let d = project();
        let ctx = ValidateContext::new(d.path());
        let mut dr = draft(ProposalTarget::Guideline { name: "tests".into() }, ProposalAction::Add, full(GUIDE));
        dr.evidence.push(Evidence {
            source: EvidenceSource::Event {
                session_id: Some(SessionId("s1".into())),
                seq: 4,
            },
            note: "review asked for tests".into(),
        });
        dr.evidence.push(dr.evidence[0].clone());
        let p = new_proposal(dr, origin(), &ctx, NOW).unwrap();
        assert_eq!(p.evidence.len(), 2, "duplicates removed");
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["target"], json!({"kind": "guideline", "name": "tests"}));
        assert_eq!(v["evidence"][1], json!({"source": "event", "session_id": "s1", "seq": 4, "note": "review asked for tests"}));
        assert_eq!(v["content"]["type"], "full");
        assert_eq!(v["state"], "pending");
        let back: Proposal = serde_json::from_value(v).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn unused_skills_are_proposed_for_removal() {
        let d = project();
        let mut entries = skills::list_skills(&d.path().join(SKILLS_DIR));
        assert_eq!(entries.len(), 1);
        entries[0].modified = None;
        let settings = AuditSettings {
            skill_unused_sessions: 5,
            ..AuditSettings::default()
        };
        let mut log = Log::new();
        for i in 1..=7 {
            let s = format!("s{i}");
            log.start(&s, "C:/w");
            if i == 2 {
                log.tool(&s, "t-skill", "Skill", json!({"skill": "deploy"}));
            }
            log.turn(&s, "completed", 10);
        }
        let excluded = BTreeSet::new();
        let view = LogView::new(&log.events, &excluded);
        let state = AuditState::default();
        // used in s2: s3..s7 = 5 sessions since
        let out = unused_skill_removals(&view, &Extras::default(), &entries, &settings, &state);
        assert_eq!(out.len(), 1);
        let a = &out[0];
        assert_eq!(a.draft.action, ProposalAction::Remove);
        assert_eq!(a.draft.evidence.iter().filter(|e| matches!(e.source, EvidenceSource::Session { .. })).count(), 5);
        assert!(a.draft.evidence.iter().any(|e| e.note == "last use"));
        // it validates against the log and the repository
        let checker = log_evidence_checker(&log.events, d.path());
        let ctx = ValidateContext::new(d.path()).with_evidence_check(&checker);
        let p = new_proposal(a.draft.clone(), a.origin.clone(), &ctx, NOW).unwrap();
        assert_eq!(p.fingerprint, "skill:deploy:remove");

        // only 4 sessions where it was available: no proposal
        let mut extras = Extras::default();
        extras.skills_available.insert(SessionId("s7".into()), vec!["other".into()]);
        assert!(unused_skill_removals(&view, &extras, &entries, &settings, &state).is_empty());
        // edited after the sessions started: counting starts again
        entries[0].modified = Some(std::time::SystemTime::now());
        assert!(unused_skill_removals(&view, &Extras::default(), &entries, &settings, &state).is_empty());
        entries[0].modified = None;
        // rejected: not again until another window passed
        let mut state = AuditState::default();
        state.record_rejection(&p, view.last_seq());
        assert!(unused_skill_removals(&view, &Extras::default(), &entries, &settings, &state).is_empty());
    }

    #[test]
    fn rules_enforced_by_checks_are_proposed_for_removal() {
        let d = project();
        write(
            d.path(),
            ".driver/guidelines/style.md",
            "---\ntitle: Style\n---\n\nKeep functions short. Never leave TODO comments in Rust code. Name things clearly.\n\n```text\nNever leave TODO comments in Rust code.\n```\n",
        );
        let set = InstructionSet::load(d.path());
        let out = enforced_rule_removals(&set);
        assert_eq!(out.len(), 2, "{out:#?}");
        let rust = out
            .iter()
            .find(|a| a.draft.target == ProposalTarget::Guideline { name: "rust".into() })
            .unwrap();
        let ProposalContent::Patch { edits } = &rust.draft.content else { panic!() };
        assert_eq!(edits, &[TextEdit { old: "- Never leave TODO comments in Rust code.\n".into(), new: String::new() }]);
        assert!(rust.draft.evidence.iter().any(|e| e.source == EvidenceSource::Check { check: "no-todo.ps1".into() }));
        assert!(rust.draft.evidence.iter().any(|e| e.source == EvidenceSource::File { path: ".driver/guidelines/rust.md".into(), line: Some(7) }));
        let style = out
            .iter()
            .find(|a| a.draft.target == ProposalTarget::Guideline { name: "style".into() })
            .unwrap();
        let ProposalContent::Patch { edits } = &style.draft.content else { panic!() };
        assert_eq!(edits.len(), 1);
        let cur = read(d.path(), ".driver/guidelines/style.md");
        let after = apply_edits(&cur, edits).unwrap();
        assert!(after.contains("Keep functions short. Name things clearly.\n"), "{after}");
        assert!(after.contains("```text\nNever leave TODO"), "code blocks are untouched");
        // the drafts validate and apply
        let ctx = ValidateContext::new(d.path());
        let p = new_proposal(rust.draft.clone(), rust.origin.clone(), &ctx, NOW).unwrap();
        assert!(p.cost.delta_tokens < 0);
        apply(&accepted(p), d.path()).unwrap();
        assert!(!read(d.path(), ".driver/guidelines/rust.md").contains("TODO"));

        // a guideline that only states the enforced rule is removed as a whole
        write(d.path(), ".driver/guidelines/todo.md", "# TODOs\n\nNever leave TODO comments in Rust code.\n");
        let set = InstructionSet::load(d.path());
        let out = enforced_rule_removals(&set);
        let todo = out
            .iter()
            .find(|a| a.draft.target == ProposalTarget::Guideline { name: "todo".into() })
            .unwrap();
        assert_eq!(todo.draft.action, ProposalAction::Remove);
        // unrelated prose is not matched
        assert!(out.iter().all(|a| !matches!(&a.draft.content, ProposalContent::Patch { edits } if edits.iter().any(|e| e.old.contains("thiserror")))));
    }

    #[test]
    fn layout_helpers() {
        let app = Path::new("C:/app");
        let s = ProposalStore::for_project(app, "p-1").unwrap();
        assert_eq!(s.dir(), Path::new("C:/app").join("projects").join("p-1").join("proposals"));
        assert!(ProposalStore::for_project(app, "../x").is_err());
        assert_eq!(target_path(&ProposalTarget::Skill { name: "a-b".into() }).as_deref(), Some(".driver/skills/a-b/SKILL.md"));
        assert_eq!(target_path(&ProposalTarget::WorkingAgreement), None);
        assert_eq!(target_path(&ProposalTarget::Guideline { name: "../x".into() }), None);
    }
}
