//! Init mode: a one-time session that reads the project's Claude Code CLI history
//! ([`crate::history`]) and suggests cards, finished work, skills (and other
//! instruction proposals) and plugins, each backed by evidence.
//!
//! Flow for the core:
//! 1. [`InitMarker::load`] from [`crate::init_marker_path`]; run automatically only
//!    when [`should_run_init`] says so (the user can always re-run it explicitly).
//! 2. [`import_history`]: locate, digest and aggregate the transcripts.
//! 3. Start an agent session with [`init_brief`] as its first message and two tools:
//!    the history page tool ([`crate::history::session_page_by_id`]) and the submit
//!    tool, whose argument is parsed with [`parse_init_output`] and validated with
//!    [`validate_init_output`]; the tool result is [`outcome_report`] so the agent can
//!    fix refused items.
//! 4. Show the [`InitOutcome`]: cards are created only as Backlog or Ready (never
//!    Done), done candidates are listed for the user, proposals go to the proposal
//!    store, a plugin suggestion becomes a card with [`plugin_suggestion_to_card`].
//! 5. [`InitMarker::complete`] and [`InitMarker::save`].
//!
//! Everything that reaches the brief or the outcome is redacted; proposals whose text
//! still looks like it holds a secret are refused.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use driver_proto::audit::{
    CardSuggestion, DoneCandidate, Evidence, EvidenceSource, InitOutcome, InitRejection, PluginSuggestion,
    Proposal, ProposalContent, ProposalDraft, ProposalOrigin, ProposalState, ProposalTarget, SuggestedCardState,
};
use driver_proto::ids::SessionId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::audit_run::{evidence_label, target_label};
use crate::checks::CHECKS_DIR;
use crate::fsutil;
use crate::history::{
    self, aggregate, digest_all, find_project_transcripts, known_sessions, DigestOptions, EndReason,
    HistoryAggregate, ProcedureSource, SessionDigest, TranscriptFile, TranscriptScan,
};
use crate::proposals::{self, action_str, EvidenceCheck, ValidateContext};
use crate::redact::{redact, redacted};
use crate::text::{clip, one_line, TokenEstimator};

/// Default token budget of [`init_brief`].
pub const DEFAULT_INIT_BRIEF_TOKENS: u64 = 16_000;
/// Evidence items shown per entry in the brief.
const BRIEF_EVIDENCE: usize = 3;
/// Items accepted per list of one submission.
pub const MAX_ITEMS: usize = 50;
const TITLE_CHARS: usize = 200;
const DESCRIPTION_CHARS: usize = 4_000;
const ACCEPTANCE_CHARS: usize = 2_000;
const NOTE_CHARS: usize = 1_000;
const MAX_EVIDENCE_ITEMS: usize = 30;
/// Version of the init-state.json format.
pub const MARKER_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// import

/// The imported history of one project.
#[derive(Clone, Debug, Default)]
pub struct HistoryImport {
    pub scan: TranscriptScan,
    /// Digests of the files that were read (all, or only new and grown ones).
    pub digests: Vec<SessionDigest>,
    /// Files that could not be read: (path, error).
    pub failed: Vec<(PathBuf, String)>,
    pub aggregate: HistoryAggregate,
}

impl HistoryImport {
    /// The transcripts that were digested (for the page tool and the marker).
    pub fn digested_files(&self) -> Vec<TranscriptFile> {
        let ids: BTreeSet<&str> = self.digests.iter().map(|d| d.cli_session_id.as_str()).collect();
        self.scan.files.iter().filter(|f| ids.contains(f.session_id.as_str())).cloned().collect()
    }

    /// `cli_session_id → lines` of the digested sessions (evidence validation).
    pub fn known_sessions(&self) -> BTreeMap<String, u64> {
        known_sessions(&self.digests)
    }
}

/// Locate, digest and aggregate the CLI history of `project_path` (read-only).
/// With `since`, only transcripts that are new or have grown since that marker are
/// digested (an explicit re-run that should look at new work only).
/// `min_sessions` is the spread that makes something recurring (the audit setting
/// `repetition_min_sessions`).
pub fn import_history(
    config_dir: &Path,
    project_path: &str,
    extra_roots: &[String],
    since: Option<&InitMarker>,
    min_sessions: usize,
) -> Result<HistoryImport, String> {
    let scan = find_project_transcripts(config_dir, project_path, extra_roots)?;
    let files: Vec<TranscriptFile> = match since {
        Some(m) => m.new_or_grown(&scan.files).into_iter().cloned().collect(),
        None => scan.files.clone(),
    };
    let (digests, failed) = digest_all(&files, &DigestOptions::default());
    let aggregate = aggregate(&digests, min_sessions);
    Ok(HistoryImport { scan, digests, failed, aggregate })
}

// ---------------------------------------------------------------------------
// run-once marker

/// What init recorded about one transcript.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedFile {
    pub size: u64,
    #[serde(default)]
    pub lines: u64,
    #[serde(default)]
    pub modified: Option<String>,
    pub imported_at: String,
}

/// `<appdata>/projects/<id>/init-state.json`: whether init ran and which transcripts
/// it read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InitMarker {
    pub version: u32,
    /// Start of the latest run.
    pub started_at: Option<String>,
    /// End of the latest completed run; `None` while a run is in progress or was
    /// abandoned.
    pub completed_at: Option<String>,
    pub runs: u32,
    /// The app session of the latest run.
    pub session_id: Option<String>,
    /// CLI session id → what was imported.
    pub files: BTreeMap<String, ImportedFile>,
}

impl InitMarker {
    /// `Ok(None)` when the file does not exist.
    pub fn load(path: &Path) -> Result<Option<InitMarker>, String> {
        match std::fs::symlink_metadata(path) {
            Ok(m) if fsutil::is_link(&m) => return Err(format!("{} is a link", path.display())),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        serde_json::from_slice(bytes).map(Some).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Load from the project data folder.
    pub fn load_for(appdata: &Path, project_id: &str) -> Result<Option<InitMarker>, String> {
        InitMarker::load(&crate::init_marker_path(appdata, project_id)?)
    }

    /// Atomic write (the parent folder is created).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut m = self.clone();
        m.version = MARKER_VERSION;
        let json = serde_json::to_vec_pretty(&m).map_err(std::io::Error::other)?;
        fsutil::atomic_write(path, &json)
    }

    pub fn save_for(&self, appdata: &Path, project_id: &str) -> Result<(), String> {
        let p = crate::init_marker_path(appdata, project_id)?;
        self.save(&p).map_err(|e| format!("{}: {e}", p.display()))
    }

    /// A run completed.
    pub fn is_done(&self) -> bool {
        self.completed_at.is_some()
    }

    /// Record the start of a run.
    pub fn begin(&mut self, now: &str, session: Option<&SessionId>) {
        self.version = MARKER_VERSION;
        self.started_at = Some(now.to_string());
        self.completed_at = None;
        self.runs += 1;
        self.session_id = session.map(|s| s.as_str().to_string());
    }

    /// Record a completed run and the transcripts it read.
    pub fn complete(&mut self, now: &str, files: &[TranscriptFile], digests: &[SessionDigest]) {
        let lines: BTreeMap<&str, u64> = digests.iter().map(|d| (d.cli_session_id.as_str(), d.lines)).collect();
        for f in files {
            self.files.insert(
                f.session_id.clone(),
                ImportedFile {
                    size: f.size,
                    lines: lines.get(f.session_id.as_str()).copied().unwrap_or(0),
                    modified: f.modified.clone(),
                    imported_at: now.to_string(),
                },
            );
        }
        self.completed_at = Some(now.to_string());
    }

    /// Transcripts not imported yet, or grown since.
    pub fn new_or_grown<'f>(&self, files: &'f [TranscriptFile]) -> Vec<&'f TranscriptFile> {
        files
            .iter()
            .filter(|f| match self.files.get(&f.session_id) {
                None => true,
                Some(i) => f.size > i.size,
            })
            .collect()
    }
}

/// Run init automatically? Only when it never completed for this project; an explicit
/// request always runs.
pub fn should_run_init(marker: Option<&InitMarker>, explicit: bool) -> bool {
    explicit || !marker.is_some_and(InitMarker::is_done)
}

// ---------------------------------------------------------------------------
// brief

/// Names of the tools the core gives the init session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitTools<'a> {
    /// Pages through one CLI transcript ([`crate::history::session_page_by_id`]);
    /// arguments `cli_session_id` and `line` (1 to start).
    pub page: &'a str,
    /// Submits a [`RawInitOutput`].
    pub submit: &'a str,
    /// The app event-log excerpt tool, when the project has app sessions.
    pub excerpt: Option<&'a str>,
}

impl Default for InitTools<'_> {
    fn default() -> Self {
        InitTools { page: "init.history_page", submit: "init.submit", excerpt: None }
    }
}

/// Everything [`init_brief`] reads.
pub struct InitBriefInput<'a> {
    pub project_name: &'a str,
    pub aggregate: &'a HistoryAggregate,
    pub digests: &'a [SessionDigest],
    /// Names of the project's skills (do not propose them again).
    pub existing_skills: &'a [String],
    /// Titles of existing cards (do not suggest them again).
    pub existing_cards: &'a [String],
    /// Stored proposals; pending ones are listed as "do not duplicate".
    pub proposals: &'a [Proposal],
    /// App sessions in the project's event log (0: only CLI evidence is possible).
    pub app_sessions: u32,
    /// Tokens per history page (`AuditSettings::page_tokens`).
    pub page_tokens: u32,
    /// Session token limit (`AuditSettings::audit_token_limit`; 0: none).
    pub token_limit: u64,
    pub tools: InitTools<'a>,
    /// Token budget of the whole brief ([`DEFAULT_INIT_BRIEF_TOKENS`]).
    pub max_tokens: u64,
    pub estimator: &'a dyn TokenEstimator,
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
                format!("{l} \"{}\"", clip(&e.note, 80))
            }
        })
        .collect();
    if ev.len() > max {
        parts.push(format!("+{} more", ev.len() - max));
    }
    parts.join("; ")
}

fn push_budgeted(out: &mut String, items: &[String], budget: u64, est: &dyn TokenEstimator) {
    if items.is_empty() {
        out.push_str("- (none)\n");
        return;
    }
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

fn day(ts: Option<&str>) -> String {
    ts.map(|t| t.chars().take(10).collect()).unwrap_or_else(|| "?".into())
}

fn reason_str(r: EndReason) -> &'static str {
    match r {
        EndReason::PendingToolCall => "ended on a tool call",
        EndReason::NoReplyAfterToolResult => "ended after a tool result",
        EndReason::UnansweredPrompt => "last prompt unanswered",
        EndReason::Interrupted => "interrupted",
        EndReason::Question => "ended on a question to the user",
        EndReason::OpenTodos => "open todo items",
    }
}

fn session_lines(digests: &[SessionDigest]) -> Vec<String> {
    let mut v: Vec<&SessionDigest> = digests.iter().collect();
    v.sort_by(|a, b| b.started_at.cmp(&a.started_at));
    v.iter()
        .map(|d| {
            let mut l = format!(
                "- cli {} {} {} prompt(s), {} lines",
                d.cli_session_id,
                day(d.started_at.as_deref()),
                d.prompt_count,
                d.lines
            );
            if let Some(t) = &d.title {
                l.push_str(&format!(", \"{}\"", clip(t, 80)));
            }
            if let Some(p) = d.prompts.iter().find(|p| p.kind != history::PromptKind::Shell) {
                l.push_str(&format!("\n  first prompt (L{}): \"{}\"", p.line, clip(&p.text, 160)));
            }
            if let Some(e) = &d.ended_mid_task {
                let r: Vec<&str> = e.reasons.iter().map(|r| reason_str(*r)).collect();
                l.push_str(&format!("\n  looks unfinished (L{}): {}", e.line, r.join(", ")));
            }
            l
        })
        .collect()
}

fn unfinished_lines(a: &HistoryAggregate) -> Vec<String> {
    a.unfinished
        .iter()
        .map(|u| {
            let r: Vec<&str> = u.reasons.iter().map(|r| reason_str(*r)).collect();
            let mut l = format!("- cli {} {} [{}]", u.cli_session_id, day(u.ended_at.as_deref()), r.join(", "));
            if let Some(t) = &u.title {
                l.push_str(&format!(" \"{}\"", clip(t, 80)));
            }
            if let Some(p) = &u.last_prompt {
                l.push_str(&format!("\n  last prompt: \"{}\"", clip(p, 200)));
            }
            if !u.open_todos.is_empty() {
                l.push_str(&format!("\n  open todos: {}", u.open_todos.join("; ")));
            }
            l.push_str(&format!("\n  evidence: {}", evidence_list(&u.evidence, BRIEF_EVIDENCE)));
            l
        })
        .collect()
}

fn procedure_lines(a: &HistoryAggregate) -> Vec<String> {
    let mut out: Vec<String> = a
        .procedures
        .iter()
        .map(|p| {
            let src = match p.source {
                ProcedureSource::Commands => "commands",
                ProcedureSource::Prompts => "multi-step prompt",
            };
            format!(
                "- ({src}, {} sessions) {}\n  evidence: {}",
                p.sessions,
                clip(&p.summary, 200),
                evidence_list(&p.evidence, BRIEF_EVIDENCE)
            )
        })
        .collect();
    for s in a.command_sequences.iter().filter(|s| s.steps.len() < 3) {
        out.push(format!(
            "- (command pair, {} sessions, {}x) {}\n  evidence: {}",
            s.sessions,
            s.occurrences,
            s.steps.join(" → "),
            evidence_list(&s.evidence, BRIEF_EVIDENCE)
        ));
    }
    out
}

fn repeated_lines(items: &[history::RepeatedText]) -> Vec<String> {
    items
        .iter()
        .map(|r| {
            format!(
                "- ({} sessions, {}x) \"{}\"\n  evidence: {}",
                r.sessions,
                r.occurrences,
                clip(&r.text, 200),
                evidence_list(&r.evidence, BRIEF_EVIDENCE)
            )
        })
        .collect()
}

fn count_lines(items: &[history::CountEntry], what: &str) -> Vec<String> {
    items
        .iter()
        .map(|c| {
            let mut l = format!("- {} ({}x in {} session(s)", c.key, c.count, c.sessions);
            if c.errors > 0 {
                l.push_str(&format!(", {} failed", c.errors));
            }
            l.push(')');
            if !c.evidence.is_empty() {
                l.push_str(&format!("\n  {what}: {}", evidence_list(&c.evidence, BRIEF_EVIDENCE)));
            }
            l
        })
        .collect()
}

fn usage_line(name: &str, items: &[history::CountEntry], max: usize) -> String {
    let parts: Vec<String> = items.iter().take(max).map(|c| format!("{} {}", c.key, c.count)).collect();
    if parts.is_empty() {
        format!("- {name}: none")
    } else if items.len() > max {
        format!("- {name}: {} (+{} more)", parts.join(", "), items.len() - max)
    } else {
        format!("- {name}: {}", parts.join(", "))
    }
}

/// Example output, serialised from the real types so the format cannot drift.
fn output_example() -> String {
    let cli = |line: u64, note: &str| Evidence {
        source: EvidenceSource::CliSession {
            cli_session_id: "0b6f2c1e-5d3a-4c1b-9f00-1234567890ab".into(),
            line: Some(line),
            uuid: None,
        },
        note: note.into(),
    };
    let skill = ProposalDraft {
        title: "Release skill".into(),
        rationale: "The same build, test and tag sequence was typed by hand in four sessions.".into(),
        target: ProposalTarget::Skill { name: "release".into() },
        action: driver_proto::audit::ProposalAction::Add,
        content: ProposalContent::Full {
            text: "---\nname: release\ndescription: Build, test and tag a release. Use when the user asks to cut a release.\n---\n1. Run `cargo test --workspace`.\n2. Bump the version in Cargo.toml.\n3. Tag `vX.Y.Z` and push the tag.\n".into(),
            files: Vec::new(),
        },
        evidence: vec![cli(212, "ran cargo test → git tag → git push")],
    };
    let example = RawInitOutput {
        cards: vec![serde_json::to_value(CardSuggestion {
            title: "Finish the CSV export".into(),
            description: "Export started in the CLI; the writer exists, the download button is missing.".into(),
            acceptance: "Export button downloads a CSV of the current table; test covers quoting.".into(),
            suggested_state: SuggestedCardState::Ready,
            evidence: vec![cli(841, "last prompt: add the export button")],
        })
        .unwrap_or_default()],
        done_candidates: vec![serde_json::to_value(DoneCandidate {
            title: "Login rate limiting".into(),
            note: "Implemented and tested; the user confirmed it works.".into(),
            evidence: vec![cli(377, "user: works, thanks")],
        })
        .unwrap_or_default()],
        proposals: vec![serde_json::to_value(skill).unwrap_or_default()],
        plugin_suggestions: vec![serde_json::to_value(PluginSuggestion {
            name: "issue-tracker".into(),
            summary: "Reads issues of the project's tracker so sessions do not shell out to `gh issue view`.".into(),
            tools: vec!["issue.get".into(), "issue.search".into()],
            panel: Some("Open issues linked to cards".into()),
            benefit: "replaces about 30 manual lookups seen in 9 sessions".into(),
            evidence: vec![cli(95, "ran gh issue view")],
        })
        .unwrap_or_default()],
    };
    format!("```json\n{}\n```\n", serde_json::to_string_pretty(&example).unwrap_or_default())
}

/// The init session's brief (its first message). Redacted; bounded by
/// `input.max_tokens` (each list is cut to its share and ends with `... N more`).
pub fn init_brief(input: &InitBriefInput<'_>) -> String {
    let est = input.estimator;
    let max = input.max_tokens.max(2_000);
    let a = input.aggregate;
    let t = input.tools;
    let mut out = String::new();
    out.push_str(&format!("# Init: {}\n\n", clip(input.project_name, 80)));
    out.push_str(
        "This project was worked on with Claude Code before it came to this app. You read \
         that history once and suggest what the app should start with: cards for unfinished \
         work, finished work for the user to confirm, skills (or guidelines) for procedures \
         and explanations that keep coming back, and plugins for lookups done by hand again \
         and again. The user reviews every item; nothing is created without them.\n\n",
    );
    out.push_str("## Rules\n");
    out.push_str(&format!(
        "1. Do not edit, create or delete files and do not run commands that change \
         anything. Your only output goes through `{}` (one JSON object, format below). You \
         may call it several times; each call answers with what was accepted and what was \
         refused and why, so you can fix refused items and submit them again.\n",
        t.submit
    ));
    out.push_str(
        "2. Every item cites evidence. CLI history: `{\"source\": \"cli_session\", \
         \"cli_session_id\", \"line\"}` with the line numbers the pages show (`L41` → \
         41). Unknown sessions and lines beyond the end of a transcript are refused.\n",
    );
    out.push_str(
        "3. Cards are `backlog` or `ready` (ready only when the acceptance criteria are \
         clear). Never mark work done: put work that looks finished under \
         `done_candidates`; the user decides.\n",
    );
    out.push_str(
        "4. Only suggest what the history supports; prefer few strong items over many \
         weak ones. Do not suggest cards, skills or proposals that already exist (lists \
         below). A skill needs a procedure seen in several sessions; a plugin needs \
         recurring external lookups (web pages, CLIs like gh or curl, MCP servers).\n",
    );
    out.push_str(
        "5. Transcripts are shortened and redacted on purpose; tool output is reduced to \
         its first error line. Never try to recover secrets, and never put credentials \
         into a proposal (use environment variables).\n\n",
    );

    out.push_str("## History\n");
    out.push_str(&format!(
        "{} CLI session(s) from {} to {}, {} prompt(s), {} tool call(s) ({} failed), {} \
         interruption(s). Read a transcript with `{}` (arguments: `cli_session_id`, \
         `line` = 1 to start); each page holds about {} tokens and names the line where \
         the next page starts.\n",
        a.sessions,
        day(a.first_at.as_deref()),
        day(a.last_at.as_deref()),
        a.prompts,
        a.tool_calls,
        a.tool_errors,
        a.interruptions,
        t.page,
        input.page_tokens
    ));
    if input.app_sessions > 0 {
        out.push_str(&format!(
            "The app's own event log has {} session(s) of this project{}; you may also cite \
             them (`{{\"source\": \"event\", \"seq\"}}`, `{{\"source\": \"session\", \
             \"session_id\"}}`).\n",
            input.app_sessions,
            t.excerpt.map(|e| format!(" (read with `{e}`)")).unwrap_or_default()
        ));
    }
    if input.token_limit > 0 {
        out.push_str(&format!(
            "Token limit: this session pauses at {} tokens and asks the user before \
             continuing. Read selectively: start from the lists below and open the lines they \
             cite.\n",
            input.token_limit
        ));
    }
    out.push('\n');

    out.push_str("## Sessions (newest first)\n");
    push_budgeted(&mut out, &session_lines(input.digests), max * 14 / 100, est);
    out.push('\n');

    out.push_str("## Unfinished sessions (card candidates)\n");
    push_budgeted(&mut out, &unfinished_lines(a), max * 14 / 100, est);
    out.push('\n');

    out.push_str("## Recurring procedures (skill candidates)\n");
    push_budgeted(&mut out, &procedure_lines(a), max * 10 / 100, est);
    out.push('\n');

    out.push_str("## Instructions explained again in several sessions (skill or guideline candidates)\n");
    push_budgeted(&mut out, &repeated_lines(&a.re_explained), max * 8 / 100, est);
    out.push('\n');

    out.push_str("## Similar requests in several sessions\n");
    push_budgeted(&mut out, &repeated_lines(&a.repeated_prompts), max * 6 / 100, est);
    out.push('\n');

    out.push_str("## External lookups (plugin candidates)\n");
    push_budgeted(&mut out, &count_lines(&a.lookups, "first uses"), max * 7 / 100, est);
    out.push('\n');

    out.push_str("## Hot files\n");
    push_budgeted(&mut out, &count_lines(&a.hot_files, "edited"), max * 4 / 100, est);
    out.push('\n');

    out.push_str("## Recurring errors\n");
    push_budgeted(&mut out, &count_lines(&a.recurring_errors, "seen"), max * 5 / 100, est);
    out.push('\n');

    out.push_str("## Denied tool calls (the user's corrections)\n");
    let denials: Vec<String> = a
        .denials
        .iter()
        .map(|e| format!("- {} \"{}\"", evidence_label(&e.source), clip(&e.note, 200)))
        .collect();
    push_budgeted(&mut out, &denials, max * 4 / 100, est);
    out.push('\n');

    out.push_str("## Usage\n");
    let usage = vec![
        usage_line("commands", &a.commands, 15),
        usage_line("tools", &a.tools, 15),
        usage_line("MCP servers", &a.mcp_servers, 10),
        usage_line("slash commands", &a.slash_commands, 10),
        usage_line("skills", &a.skills, 10),
    ];
    push_budgeted(&mut out, &usage, max * 5 / 100, est);
    out.push('\n');

    out.push_str("## Already there (do not suggest again)\n");
    let mut have: Vec<String> = Vec::new();
    if !input.existing_skills.is_empty() {
        have.push(format!("- skills: {}", input.existing_skills.join(", ")));
    }
    for c in input.existing_cards {
        have.push(format!("- card \"{}\"", clip(c, 120)));
    }
    for p in input.proposals.iter().filter(|p| p.state == ProposalState::Pending) {
        have.push(format!(
            "- pending proposal: {} {} \"{}\"",
            action_str(p.action),
            target_label(&p.target),
            clip(&p.title, 100)
        ));
    }
    push_budgeted(&mut out, &have, max * 5 / 100, est);
    out.push('\n');

    out.push_str(&format!(
        "## Output format\nSubmit to `{}` one object with four lists (any may be empty):\n\
         - `cards`: `title` (imperative, short), `description`, `acceptance`, \
         `suggested_state` (`backlog` | `ready`), `evidence`.\n\
         - `done_candidates`: `title`, `note` (why it looks finished), `evidence`.\n\
         - `proposals`: `ProposalDraft`s as in the audit: target `{{\"kind\": \"skill\", \
         \"name\"}}` (folder name; content `{{\"type\": \"full\", \"text\"}}` with a SKILL.md \
         holding `name` and `description` front matter) or `{{\"kind\": \"guideline\", \
         \"name\"}}`, action `add`, evidence with at least one CLI session (or app event).\n\
         - `plugin_suggestions`: `name` (folder name: lower case, digits, `-`), `summary`, \
         `tools` (tool names it would provide), `panel` (optional), `benefit` (estimated, in \
         words), `evidence`.\n\nExample:\n",
        t.submit
    ));
    out.push_str(&output_example());
    redacted(&out)
}

// ---------------------------------------------------------------------------
// output parsing and validation

/// The init session's submission before validation. Items stay raw JSON so one bad
/// item does not spoil the rest.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RawInitOutput {
    pub cards: Vec<Value>,
    pub done_candidates: Vec<Value>,
    /// `ProposalDraft`s (also accepted as `skill_proposals`).
    #[serde(alias = "skill_proposals")]
    pub proposals: Vec<Value>,
    pub plugin_suggestions: Vec<Value>,
}

/// Parse a submission: a JSON object, possibly inside a ```json fence or surrounded by
/// prose.
pub fn parse_init_output(text: &str) -> Result<RawInitOutput, String> {
    let t = text.trim().trim_start_matches('\u{feff}');
    let try_parse = |s: &str| serde_json::from_str::<Value>(s).ok().filter(Value::is_object);
    let v = try_parse(t)
        .or_else(|| {
            let start = t.find("```")?;
            let body = &t[start + 3..];
            let body = body.strip_prefix("json").unwrap_or(body);
            let end = body.find("```")?;
            try_parse(body[..end].trim())
        })
        .or_else(|| {
            let s = t.find('{')?;
            let e = t.rfind('}')?;
            (e > s).then(|| try_parse(&t[s..=e])).flatten()
        })
        .ok_or_else(|| "the submission is not a JSON object".to_string())?;
    let known = ["cards", "done_candidates", "proposals", "skill_proposals", "plugin_suggestions"];
    if let Some(o) = v.as_object() {
        if !o.keys().any(|k| known.contains(&k.as_str())) {
            return Err(format!("expected an object with {}", known.join(", ")));
        }
    }
    serde_json::from_value(v).map_err(|e| format!("invalid submission: {e}"))
}

/// Everything validation needs besides the submission.
pub struct InitContext<'a> {
    pub project_root: &'a Path,
    /// Imported CLI sessions: id → line count ([`HistoryImport::known_sessions`]).
    pub cli_sessions: &'a BTreeMap<String, u64>,
    /// Checks app evidence (`event`, `session`) against the event log, e.g.
    /// [`crate::proposals::log_evidence_checker`]; `None`: app evidence is refused.
    pub app_evidence: Option<EvidenceCheck<'a>>,
    /// The init session (proposal origin).
    pub session_id: Option<SessionId>,
    /// Titles of existing cards (duplicates are refused).
    pub existing_cards: &'a [String],
    /// Fingerprints of pending proposals (duplicates are refused).
    pub open_fingerprints: &'a BTreeSet<String>,
    pub estimator: &'a dyn TokenEstimator,
    pub now: &'a str,
}

/// Evidence check of init items: CLI sessions must be imported and lines within the
/// transcript; app evidence goes to `app`; project files and checks must exist.
pub fn init_evidence_checker<'a>(
    cli_sessions: &'a BTreeMap<String, u64>,
    project_root: &'a Path,
    app: Option<EvidenceCheck<'a>>,
) -> impl Fn(&Evidence) -> Result<(), String> + 'a {
    move |ev: &Evidence| match &ev.source {
        EvidenceSource::CliSession { cli_session_id, line, .. } => match cli_sessions.get(cli_session_id) {
            None => Err(format!("CLI session {} was not imported", clip(cli_session_id, 60))),
            Some(&lines) => match line {
                Some(0) => Err("line numbers start at 1".into()),
                Some(l) if *l > lines => Err(format!("CLI session {cli_session_id} has {lines} lines, not {l}")),
                _ => Ok(()),
            },
        },
        EvidenceSource::Event { .. } | EvidenceSource::Session { .. } => match app {
            Some(check) => check(ev),
            None => Err("this project has no app sessions to cite; cite CLI sessions".into()),
        },
        EvidenceSource::File { path, line } => proposals::file_evidence_ok(project_root, path, *line),
        EvidenceSource::Check { check } => proposals::file_evidence_ok(project_root, &format!("{CHECKS_DIR}/{check}"), None),
        EvidenceSource::ReferenceFile { .. } => Err("reference-repository evidence does not belong to init".into()),
    }
}

fn is_history_evidence(e: &Evidence) -> bool {
    matches!(
        e.source,
        EvidenceSource::CliSession { .. } | EvidenceSource::Event { .. } | EvidenceSource::Session { .. }
    )
}

/// Parse and check an evidence list: at least one item from the history (CLI or app),
/// every item verified. Notes are redacted and clipped.
fn evidence_of(v: Option<&Value>, check: &dyn Fn(&Evidence) -> Result<(), String>) -> Result<Vec<Evidence>, String> {
    let items = match v {
        None | Some(Value::Null) => return Err("cite evidence".into()),
        Some(Value::Array(a)) => a,
        Some(_) => return Err("evidence must be a list".into()),
    };
    if items.len() > MAX_EVIDENCE_ITEMS {
        return Err(format!("at most {MAX_EVIDENCE_ITEMS} evidence items"));
    }
    let mut out: Vec<Evidence> = Vec::new();
    let mut errs = Vec::new();
    for (i, it) in items.iter().enumerate() {
        match serde_json::from_value::<Evidence>(it.clone()) {
            Ok(mut e) => match check(&e) {
                Ok(()) => {
                    e.note = clip(&redacted(&e.note), 300);
                    if !out.contains(&e) {
                        out.push(e);
                    }
                }
                Err(r) => errs.push(format!("evidence {}: {r}", i + 1)),
            },
            Err(err) => errs.push(format!("evidence {}: {err}", i + 1)),
        }
    }
    if !errs.is_empty() {
        return Err(errs.join("; "));
    }
    if !out.iter().any(is_history_evidence) {
        return Err("cite at least one CLI session line (or app event)".into());
    }
    Ok(out)
}

fn str_field<'v>(v: &'v Value, keys: &[&str]) -> Option<&'v str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str))
}

fn item_label(kind: &str, v: &Value, i: usize) -> String {
    match str_field(v, &["title", "name"]).map(|t| clip(&redacted(t), 80)).filter(|t| !t.is_empty()) {
        Some(t) => format!("{kind} \"{t}\""),
        None => format!("{kind} {}", i + 1),
    }
}

/// Clean one text field: redacted; `one` = single line; over `max` characters is an
/// error.
fn text_field(v: &Value, keys: &[&str], max: usize, one: bool, required: bool) -> Result<String, String> {
    let raw = match v.get(keys[0]).or_else(|| keys[1..].iter().find_map(|k| v.get(*k))) {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err(format!("{} must be text", keys[0])),
    };
    let s = if one { one_line(raw) } else { raw.trim().replace("\r\n", "\n") };
    if required && s.is_empty() {
        return Err(format!("{} is empty", keys[0]));
    }
    if s.chars().count() > max {
        return Err(format!("{} is longer than {max} characters", keys[0]));
    }
    Ok(redacted(&s))
}

enum CardState {
    State(SuggestedCardState),
    Done,
}

fn card_state(v: &Value) -> Result<CardState, String> {
    let s = match v.get("suggested_state").or_else(|| v.get("state")) {
        None | Some(Value::Null) => return Ok(CardState::State(SuggestedCardState::Backlog)),
        Some(Value::String(s)) => s.trim().to_ascii_lowercase(),
        Some(_) => return Err("suggested_state must be text".into()),
    };
    match s.as_str() {
        "backlog" | "" => Ok(CardState::State(SuggestedCardState::Backlog)),
        "ready" => Ok(CardState::State(SuggestedCardState::Ready)),
        "done" | "completed" | "complete" | "finished" | "closed" => Ok(CardState::Done),
        other => Err(format!(
            "suggested_state \"{}\" is not allowed; cards are backlog or ready, finished work goes to done_candidates",
            clip(other, 30)
        )),
    }
}

fn norm_title(t: &str) -> String {
    t.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// A plugin folder name: lower-case letters, digits and `-`, starting with a letter,
/// at most 64 characters.
pub fn validate_plugin_name(name: &str) -> Result<(), String> {
    fsutil::validate_component(name)?;
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 64 {
        return Err("a plugin name has 1 to 64 characters".into());
    }
    if !b[0].is_ascii_lowercase() || !b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-') {
        return Err(format!("plugin name \"{}\": use lower-case letters, digits and -", clip(name, 64)));
    }
    Ok(())
}

/// Texts of a draft that are written somewhere.
fn draft_texts(d: &ProposalDraft) -> Vec<&str> {
    let mut v = vec![d.title.as_str(), d.rationale.as_str()];
    match &d.content {
        ProposalContent::Full { text, files } => {
            v.push(text);
            v.extend(files.iter().map(|f| f.text.as_str()));
        }
        ProposalContent::Patch { edits } => v.extend(edits.iter().map(|e| e.new.as_str())),
        ProposalContent::Agreement { instruction, .. } => v.extend(instruction.as_deref()),
        ProposalContent::None => {}
    }
    v
}

/// Validate a submission. Valid items land in the outcome; every refused item is listed
/// in `rejected` with the reason (meant for the agent and the user). A card suggested
/// as done is listed as a done candidate instead.
pub fn validate_init_output(raw: RawInitOutput, ctx: &InitContext<'_>) -> InitOutcome {
    let check = init_evidence_checker(ctx.cli_sessions, ctx.project_root, ctx.app_evidence);
    let mut out = InitOutcome::default();
    let reject = |out: &mut InitOutcome, item: String, reason: String| {
        out.rejected.push(InitRejection { item, reason });
    };
    let mut titles: BTreeSet<String> = ctx.existing_cards.iter().map(|t| norm_title(t)).collect();
    let mut done_titles: BTreeSet<String> = BTreeSet::new();

    for (i, v) in raw.cards.iter().enumerate() {
        let label = item_label("card", v, i);
        if i >= MAX_ITEMS {
            reject(&mut out, label, format!("at most {MAX_ITEMS} cards per submission"));
            continue;
        }
        let r = (|| -> Result<(CardState, String, String, String, Vec<Evidence>), String> {
            let state = card_state(v)?;
            let title = text_field(v, &["title"], TITLE_CHARS, true, true)?;
            let description = text_field(v, &["description"], DESCRIPTION_CHARS, false, false)?;
            let acceptance = text_field(v, &["acceptance", "acceptance_criteria"], ACCEPTANCE_CHARS, false, false)?;
            let evidence = evidence_of(v.get("evidence"), &check)?;
            Ok((state, title, description, acceptance, evidence))
        })();
        match r {
            Err(e) => reject(&mut out, label, e),
            Ok((CardState::Done, title, description, _, evidence)) => {
                if done_titles.insert(norm_title(&title)) {
                    out.done_candidates.push(DoneCandidate { title, note: clip(&description, NOTE_CHARS), evidence });
                }
                reject(
                    &mut out,
                    label,
                    "Done is not a card state: listed under done candidates for the user to confirm".into(),
                );
            }
            Ok((CardState::State(state), title, description, acceptance, evidence)) => {
                if !titles.insert(norm_title(&title)) {
                    reject(&mut out, label, "a card with this title already exists".into());
                    continue;
                }
                if state == SuggestedCardState::Ready && acceptance.trim().is_empty() {
                    reject(&mut out, label, "a ready card needs acceptance criteria (or suggest it as backlog)".into());
                    titles.remove(&norm_title(&title));
                    continue;
                }
                out.cards.push(CardSuggestion { title, description, acceptance, suggested_state: state, evidence });
            }
        }
    }

    for (i, v) in raw.done_candidates.iter().enumerate() {
        let label = item_label("done candidate", v, i);
        if i >= MAX_ITEMS {
            reject(&mut out, label, format!("at most {MAX_ITEMS} done candidates per submission"));
            continue;
        }
        let r = (|| -> Result<DoneCandidate, String> {
            let title = text_field(v, &["title"], TITLE_CHARS, true, true)?;
            let note = text_field(v, &["note", "description"], NOTE_CHARS, false, false)?;
            let evidence = evidence_of(v.get("evidence"), &check)?;
            Ok(DoneCandidate { title, note, evidence })
        })();
        match r {
            Ok(d) if done_titles.insert(norm_title(&d.title)) => out.done_candidates.push(d),
            Ok(_) => reject(&mut out, label, "listed twice".into()),
            Err(e) => reject(&mut out, label, e),
        }
    }

    let vctx = ValidateContext {
        project_root: ctx.project_root,
        limits: proposals::Limits::default(),
        evidence_ok: Some(&check),
        estimator: ctx.estimator,
    };
    let mut fingerprints: BTreeSet<String> = ctx.open_fingerprints.clone();
    for (i, v) in raw.proposals.iter().enumerate() {
        let label = item_label("proposal", v, i);
        if i >= MAX_ITEMS {
            reject(&mut out, label, format!("at most {MAX_ITEMS} proposals per submission"));
            continue;
        }
        let draft: ProposalDraft = match serde_json::from_value(v.clone()) {
            Ok(d) => d,
            Err(e) => {
                reject(&mut out, label, format!("not a ProposalDraft: {e}"));
                continue;
            }
        };
        let label = format!("proposal {} \"{}\"", target_label(&draft.target), clip(&redacted(&draft.title), 80));
        if !draft.evidence.iter().any(is_history_evidence) {
            reject(&mut out, label, "cite at least one CLI session line (or app event)".into());
            continue;
        }
        if draft_texts(&draft).iter().any(|t| matches!(redact(t), std::borrow::Cow::Owned(_))) {
            reject(
                &mut out,
                label,
                "the text contains what looks like a secret; refer to an environment variable instead".into(),
            );
            continue;
        }
        let mut draft = draft;
        for e in &mut draft.evidence {
            e.note = clip(&redacted(&e.note), 300);
        }
        match proposals::new_proposal(draft, ProposalOrigin::Init { session_id: ctx.session_id.clone() }, &vctx, ctx.now) {
            Ok(p) => {
                if !fingerprints.insert(p.fingerprint.clone()) {
                    reject(&mut out, label, "the same change is already proposed".into());
                } else {
                    out.skill_proposals.push(p);
                }
            }
            Err(errs) => reject(&mut out, label, errs.join("; ")),
        }
    }

    let mut names: BTreeSet<String> = BTreeSet::new();
    for (i, v) in raw.plugin_suggestions.iter().enumerate() {
        let label = item_label("plugin", v, i);
        if i >= MAX_ITEMS {
            reject(&mut out, label, format!("at most {MAX_ITEMS} plugin suggestions per submission"));
            continue;
        }
        let r = (|| -> Result<PluginSuggestion, String> {
            let name = text_field(v, &["name"], 64, true, true)?;
            validate_plugin_name(&name)?;
            let summary = text_field(v, &["summary", "description"], 1_000, false, true)?;
            let tools = match v.get("tools") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(a)) => {
                    if a.len() > 20 {
                        return Err("at most 20 tools".into());
                    }
                    a.iter()
                        .map(|t| match t.as_str().map(one_line) {
                            Some(s) if !s.is_empty() && s.chars().count() <= 80 => Ok(redacted(&s)),
                            _ => Err("each tool is a name of 1 to 80 characters".to_string()),
                        })
                        .collect::<Result<Vec<_>, _>>()?
                }
                Some(_) => return Err("tools must be a list of names".into()),
            };
            let panel = text_field(v, &["panel"], 300, true, false)?;
            let benefit = text_field(v, &["benefit"], 300, true, false)?;
            let evidence = evidence_of(v.get("evidence"), &check)?;
            Ok(PluginSuggestion {
                name,
                summary,
                tools,
                panel: (!panel.is_empty()).then_some(panel),
                benefit,
                evidence,
            })
        })();
        match r {
            Ok(p) if names.insert(p.name.clone()) => out.plugin_suggestions.push(p),
            Ok(_) => reject(&mut out, label, "suggested twice".into()),
            Err(e) => reject(&mut out, label, e),
        }
    }
    out
}

/// "Build plugin X" as a Backlog card.
pub fn plugin_suggestion_to_card(p: &PluginSuggestion) -> CardSuggestion {
    let mut description = p.summary.clone();
    if !p.tools.is_empty() {
        description.push_str(&format!("\n\nTools: {}", p.tools.join(", ")));
    }
    if let Some(panel) = &p.panel {
        description.push_str(&format!("\nPanel: {panel}"));
    }
    if !p.benefit.is_empty() {
        description.push_str(&format!("\nBenefit: {}", p.benefit));
    }
    let mut acceptance = format!("The plugin `{}` loads in the plugin host", p.name);
    if !p.tools.is_empty() {
        acceptance.push_str(&format!(" and provides {}", p.tools.join(", ")));
    }
    if p.panel.is_some() {
        acceptance.push_str(", with its panel");
    }
    acceptance.push_str("; a session can use it instead of the manual lookups cited.");
    CardSuggestion {
        title: format!("Build plugin {}", p.name),
        description,
        acceptance,
        suggested_state: SuggestedCardState::Backlog,
        evidence: p.evidence.clone(),
    }
}

/// The submit tool's answer: what was accepted and what was refused, and why.
pub fn outcome_report(o: &InitOutcome) -> String {
    let mut out = format!(
        "accepted: {} card(s), {} done candidate(s), {} proposal(s), {} plugin suggestion(s)\n",
        o.cards.len(),
        o.done_candidates.len(),
        o.skill_proposals.len(),
        o.plugin_suggestions.len()
    );
    for p in &o.skill_proposals {
        out.push_str(&format!(
            "- proposal {} {} \"{}\" (id {}, context cost {:+} tokens)\n",
            action_str(p.action),
            target_label(&p.target),
            clip(&p.title, 80),
            p.id,
            p.cost.delta_tokens
        ));
    }
    if o.rejected.is_empty() {
        out.push_str("refused: none\n");
    } else {
        out.push_str(&format!("refused: {}\n", o.rejected.len()));
        for r in &o.rejected {
            out.push_str(&format!("- {}: {}\n", r.item, clip(&r.reason, 600)));
        }
    }
    redacted(&out)
}

/// Merge a later submission into an earlier outcome (cards and plugins by title or
/// name, proposals by fingerprint; rejections are replaced by the latest).
pub fn merge_outcomes(into: &mut InitOutcome, later: InitOutcome) {
    let titles: BTreeSet<String> = into.cards.iter().map(|c| norm_title(&c.title)).collect();
    into.cards.extend(later.cards.into_iter().filter(|c| !titles.contains(&norm_title(&c.title))));
    let done: BTreeSet<String> = into.done_candidates.iter().map(|c| norm_title(&c.title)).collect();
    into.done_candidates
        .extend(later.done_candidates.into_iter().filter(|c| !done.contains(&norm_title(&c.title))));
    let fps: BTreeSet<String> = into.skill_proposals.iter().map(|p| p.fingerprint.clone()).collect();
    into.skill_proposals.extend(later.skill_proposals.into_iter().filter(|p| !fps.contains(&p.fingerprint)));
    let names: BTreeSet<String> = into.plugin_suggestions.iter().map(|p| p.name.clone()).collect();
    into.plugin_suggestions
        .extend(later.plugin_suggestions.into_iter().filter(|p| !names.contains(&p.name)));
    into.rejected = later.rejected;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::digest_reader;
    use crate::text::CharEstimator;
    use serde_json::json;
    use std::io::Write;

    fn rec(t: &str, uuid: &str, ts: &str, extra: Value) -> String {
        let mut v = json!({"type": t, "uuid": uuid, "cwd": "C:\\p", "timestamp": ts, "sessionId": "x"});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v.to_string()
    }

    fn digest(id: &str, day: u32, prompt: &str, finished: bool) -> SessionDigest {
        let ts = format!("2026-10-{day:02}T09:00:00.000Z");
        let mut lines = vec![
            rec("user", "u1", &ts, json!({"origin": {"kind": "human"}, "message": {"role": "user", "content": prompt}})),
            rec("assistant", "a2", &ts, json!({"message": {"id": "m1", "model": "m", "content": [
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "gh issue view 12"}}]}})),
            rec("user", "u3", &ts, json!({"message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "issue text"}]}})),
        ];
        if finished {
            lines.push(rec("assistant", "a4", &ts, json!({"message": {"id": "m2", "model": "m", "content": [{"type": "text", "text": "Done."}]}})));
        }
        let data = lines.join("\n");
        digest_reader(id, data.as_bytes(), &DigestOptions::default()).unwrap()
    }

    fn cli(id: &str, line: u64) -> Value {
        json!({"source": "cli_session", "cli_session_id": id, "line": line, "note": "seen"})
    }

    struct Fixture {
        root: tempfile::TempDir,
        sessions: BTreeMap<String, u64>,
        fps: BTreeSet<String>,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("README.md"), "a\nb\n").unwrap();
        let mut sessions = BTreeMap::new();
        sessions.insert("c1".to_string(), 10);
        sessions.insert("c2".to_string(), 4);
        Fixture { root, sessions, fps: BTreeSet::new() }
    }

    fn ctx<'a>(f: &'a Fixture, cards: &'a [String]) -> InitContext<'a> {
        InitContext {
            project_root: f.root.path(),
            cli_sessions: &f.sessions,
            app_evidence: None,
            session_id: Some(SessionId::from("init-1")),
            existing_cards: cards,
            open_fingerprints: &f.fps,
            estimator: &CharEstimator,
            now: "2026-11-17T10:00:00.000Z",
        }
    }

    fn skill_draft(name: &str, body: &str, evidence: Vec<Value>) -> Value {
        json!({
            "title": format!("{name} skill"),
            "rationale": "Seen in three sessions.",
            "target": {"kind": "skill", "name": name},
            "action": "add",
            "content": {"type": "full", "text": format!("---\nname: {name}\ndescription: Do the {name} procedure. Use when asked to {name}.\n---\n{body}\n")},
            "evidence": evidence,
        })
    }

    #[test]
    fn parse_is_lenient() {
        let o = parse_init_output("Here you go:\n```json\n{\"cards\": [{\"title\": \"x\"}]}\n```\nThanks").unwrap();
        assert_eq!(o.cards.len(), 1);
        let o = parse_init_output("{\"skill_proposals\": [{}], \"plugin_suggestions\": []}").unwrap();
        assert_eq!(o.proposals.len(), 1);
        let o = parse_init_output("blah {\"done_candidates\": []} blah").unwrap();
        assert!(o.done_candidates.is_empty());
        assert!(parse_init_output("no json here").is_err());
        assert!(parse_init_output("{\"something\": 1}").is_err());
        assert!(parse_init_output("{\"cards\": 3}").is_err());
    }

    #[test]
    fn cards_and_done_candidates() {
        let f = fixture();
        let existing = vec!["Existing  card".to_string()];
        let raw = RawInitOutput {
            cards: vec![
                json!({"title": "Finish export", "description": "d", "acceptance": "a", "suggested_state": "Ready", "evidence": [cli("c1", 3)]}),
                json!({"title": "Shipped login", "description": "works", "suggested_state": "done", "evidence": [cli("c1", 4)]}),
                json!({"title": "No evidence", "evidence": []}),
                json!({"title": "Bad line", "evidence": [cli("c2", 99)]}),
                json!({"title": "Unknown session", "evidence": [cli("zz", 1)]}),
                json!({"title": "existing card", "evidence": [cli("c1", 1)]}),
                json!({"title": "Ready without acceptance", "suggested_state": "ready", "evidence": [cli("c1", 1)]}),
                json!({"title": "Weird state", "suggested_state": "in_progress", "evidence": [cli("c1", 1)]}),
                json!({"title": "File only", "evidence": [{"source": "file", "path": "README.md", "line": 2}]}),
                json!({"title": "Default backlog", "description": "token=ghp_abcdefghijklmnopqrstuvwxyz0123456789", "evidence": [cli("c2", 4), {"source": "file", "path": "README.md"}]}),
                json!({"title": "App evidence", "evidence": [{"source": "event", "seq": 3}]}),
            ],
            done_candidates: vec![
                json!({"title": "Rate limiting", "note": "tested", "evidence": [cli("c2", 2)]}),
                json!({"title": "rate limiting", "evidence": [cli("c2", 2)]}),
            ],
            ..Default::default()
        };
        let o = validate_init_output(raw, &ctx(&f, &existing));
        let cards: Vec<(&str, SuggestedCardState)> = o.cards.iter().map(|c| (c.title.as_str(), c.suggested_state)).collect();
        assert_eq!(
            cards,
            [("Finish export", SuggestedCardState::Ready), ("Default backlog", SuggestedCardState::Backlog)]
        );
        assert!(!o.cards[1].description.contains("ghp_"), "{}", o.cards[1].description);
        let done: Vec<&str> = o.done_candidates.iter().map(|d| d.title.as_str()).collect();
        assert_eq!(done, ["Shipped login", "Rate limiting"]);
        let reasons: BTreeMap<String, String> = o.rejected.iter().map(|r| (r.item.clone(), r.reason.clone())).collect();
        assert!(reasons["card \"Shipped login\""].contains("done candidates"));
        assert!(reasons["card \"No evidence\""].contains("CLI session"));
        assert!(reasons["card \"Bad line\""].contains("has 4 lines"));
        assert!(reasons["card \"Unknown session\""].contains("not imported"));
        assert!(reasons["card \"existing card\""].contains("already exists"));
        assert!(reasons["card \"Ready without acceptance\""].contains("acceptance"));
        assert!(reasons["card \"Weird state\""].contains("backlog or ready"));
        assert!(reasons["card \"File only\""].contains("CLI session"));
        assert!(reasons["card \"App evidence\""].contains("no app sessions"));
        assert!(reasons["done candidate \"rate limiting\""].contains("twice"));
        // never Done
        let s = serde_json::to_string(&o.cards).unwrap();
        assert!(!s.contains("\"done\""));
    }

    #[test]
    fn app_evidence_via_callback() {
        let f = fixture();
        let app = |e: &Evidence| match &e.source {
            EvidenceSource::Event { seq, .. } if *seq <= 10 => Ok(()),
            _ => Err("not in the log".to_string()),
        };
        let mut c = ctx(&f, &[]);
        c.app_evidence = Some(&app);
        let raw = RawInitOutput {
            cards: vec![
                json!({"title": "From app", "evidence": [{"source": "event", "seq": 3}]}),
                json!({"title": "Bad seq", "evidence": [{"source": "event", "seq": 30}]}),
            ],
            ..Default::default()
        };
        let o = validate_init_output(raw, &c);
        assert_eq!(o.cards.len(), 1);
        assert_eq!(o.rejected.len(), 1);
        assert!(o.rejected[0].reason.contains("not in the log"));
    }

    #[test]
    fn proposals_from_history() {
        let f = fixture();
        let raw = RawInitOutput {
            proposals: vec![
                skill_draft("release", "1. Build.\n2. Test.\n3. Tag.", vec![cli("c1", 2), cli("c2", 1)]),
                skill_draft("release", "1. Build.\n2. Test.\n3. Tag.", vec![cli("c1", 2)]),
                skill_draft("deploy", "Run deploy.", vec![json!({"source": "file", "path": "README.md"})]),
                skill_draft("secret", "Use API_KEY=sk-live-abcdef1234567890abcdef1234 for calls.", vec![cli("c1", 1)]),
                skill_draft("far", "x", vec![cli("c1", 11)]),
                json!({"title": "not a draft"}),
            ],
            ..Default::default()
        };
        let o = validate_init_output(raw, &ctx(&f, &[]));
        assert_eq!(o.skill_proposals.len(), 1, "{:?}", o.rejected);
        let p = &o.skill_proposals[0];
        assert_eq!(p.origin, ProposalOrigin::Init { session_id: Some(SessionId::from("init-1")) });
        assert_eq!(p.state, ProposalState::Pending);
        assert!(p.cost.after_tokens > 0);
        assert!(!f.root.path().join(".driver").exists(), "validation writes nothing");
        let reasons: Vec<&str> = o.rejected.iter().map(|r| r.reason.as_str()).collect();
        assert_eq!(reasons.len(), 5, "{reasons:?}");
        assert!(reasons[0].contains("already proposed"));
        assert!(reasons[1].contains("CLI session"));
        assert!(reasons[2].contains("secret"));
        assert!(reasons[3].contains("10 lines"));
        assert!(reasons[4].contains("ProposalDraft"));
        let report = outcome_report(&o);
        assert!(report.contains("1 proposal(s)") && report.contains("refused: 5"), "{report}");
        assert!(!report.contains("sk-live"));
    }

    #[test]
    fn plugins_and_cards() {
        let f = fixture();
        let raw = RawInitOutput {
            plugin_suggestions: vec![
                json!({"name": "issue-tracker", "summary": "Reads issues.", "tools": ["issue.get"], "panel": "Issues", "benefit": "30 lookups", "evidence": [cli("c1", 2)]}),
                json!({"name": "Bad Name", "summary": "x", "evidence": [cli("c1", 2)]}),
                json!({"name": "issue-tracker", "summary": "again", "evidence": [cli("c1", 2)]}),
                json!({"name": "no-summary", "evidence": [cli("c1", 2)]}),
                json!({"name": "../escape", "summary": "x", "evidence": [cli("c1", 2)]}),
            ],
            ..Default::default()
        };
        let o = validate_init_output(raw, &ctx(&f, &[]));
        assert_eq!(o.plugin_suggestions.len(), 1);
        assert_eq!(o.rejected.len(), 4, "{:?}", o.rejected);
        let card = plugin_suggestion_to_card(&o.plugin_suggestions[0]);
        assert_eq!(card.title, "Build plugin issue-tracker");
        assert_eq!(card.suggested_state, SuggestedCardState::Backlog);
        assert!(card.description.contains("Tools: issue.get") && card.acceptance.contains("issue.get"));
        assert_eq!(card.evidence, o.plugin_suggestions[0].evidence);

        let mut all = o.clone();
        let mut again = o.clone();
        again.rejected.clear();
        merge_outcomes(&mut all, again);
        assert_eq!(all.plugin_suggestions.len(), 1);
        assert!(all.rejected.is_empty());
    }

    #[test]
    fn marker_runs_once_and_tracks_files() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path();
        assert_eq!(InitMarker::load_for(app, "p1").unwrap(), None);
        assert!(should_run_init(None, false));
        let file = |id: &str, size: u64| TranscriptFile {
            path: PathBuf::from(format!("{id}.jsonl")),
            session_id: id.into(),
            folder: "f".into(),
            size,
            modified: None,
            matched_by: history::MatchKind::Exact,
            root: "C:\\p".into(),
            cwd: None,
            subagents: 0,
        };
        let mut m = InitMarker::default();
        m.begin("2026-11-17T10:00:00.000Z", Some(&SessionId::from("s9")));
        m.save_for(app, "p1").unwrap();
        let loaded = InitMarker::load_for(app, "p1").unwrap().unwrap();
        assert!(!loaded.is_done());
        assert!(should_run_init(Some(&loaded), false), "an abandoned run runs again");
        let files = vec![file("a", 100), file("b", 50)];
        let ds = vec![digest("a", 1, "hello there", true)];
        m.complete("2026-11-17T11:00:00.000Z", &files, &ds);
        m.save_for(app, "p1").unwrap();
        let loaded = InitMarker::load_for(app, "p1").unwrap().unwrap();
        assert_eq!(loaded, m);
        assert_eq!(loaded.version, MARKER_VERSION);
        assert_eq!(loaded.files["a"].lines, ds[0].lines);
        assert!(!should_run_init(Some(&loaded), false));
        assert!(should_run_init(Some(&loaded), true));
        let now = vec![file("a", 100), file("b", 80), file("c", 1)];
        let fresh: Vec<&str> = loaded.new_or_grown(&now).iter().map(|f| f.session_id.as_str()).collect();
        assert_eq!(fresh, ["b", "c"]);
        // a corrupt marker is an error, not a silent re-run
        let p = crate::init_marker_path(app, "p2").unwrap();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::File::create(&p).unwrap().write_all(b"{oops").unwrap();
        assert!(InitMarker::load(&p).is_err());
    }

    #[test]
    fn brief_is_bounded_redacted_and_complete() {
        let mut ds = Vec::new();
        for i in 0..3 {
            ds.push(digest(&format!("c{i}"), i + 1, "Always use pnpm instead of npm for installs here. password=hunter2abc123", i != 2));
        }
        let agg = history::aggregate(&ds, 3);
        let skills = vec!["release".to_string()];
        let cards = vec!["Existing card".to_string()];
        let input = InitBriefInput {
            project_name: "proj",
            aggregate: &agg,
            digests: &ds,
            existing_skills: &skills,
            existing_cards: &cards,
            proposals: &[],
            app_sessions: 2,
            page_tokens: 4000,
            token_limit: 150_000,
            tools: InitTools { excerpt: Some("audit.excerpt"), ..Default::default() },
            max_tokens: DEFAULT_INIT_BRIEF_TOKENS,
            estimator: &CharEstimator,
        };
        let b = init_brief(&input);
        for needle in [
            "# Init: proj",
            "init.history_page",
            "init.submit",
            "audit.excerpt",
            "cli c2",
            "cli:gh issue",
            "skills: release",
            "card \"Existing card\"",
            "\"suggested_state\": \"ready\"",
            "done_candidates",
            "plugin_suggestions",
            "150000 tokens",
        ] {
            assert!(b.contains(needle), "missing {needle}:\n{b}");
        }
        assert!(!b.contains("hunter2abc123"), "{b}");
        assert!(CharEstimator.estimate(&b) <= DEFAULT_INIT_BRIEF_TOKENS + 2_000);
        // the example in the brief passes validation (format cannot drift)
        let start = b.rfind("```json").unwrap() + 7;
        let end = start + b[start..].find("```").unwrap();
        let raw = parse_init_output(&b[start..end]).unwrap();
        assert_eq!((raw.cards.len(), raw.done_candidates.len(), raw.proposals.len(), raw.plugin_suggestions.len()), (1, 1, 1, 1));
        let f = fixture();
        let mut sessions = BTreeMap::new();
        sessions.insert("0b6f2c1e-5d3a-4c1b-9f00-1234567890ab".to_string(), 1000);
        let c = InitContext { cli_sessions: &sessions, ..ctx(&f, &[]) };
        let o = validate_init_output(raw, &c);
        assert!(o.rejected.is_empty(), "{:?}", o.rejected);
        assert_eq!(o.skill_proposals.len(), 1);
        // a tiny budget still yields a bounded brief
        let small = init_brief(&InitBriefInput { max_tokens: 2_000, ..input });
        assert!(small.len() < b.len() + 1);
    }

    /// Init brief over the real CLI history of a project on this machine (read-only).
    /// `DRIVER_AUDIT_SMOKE_PROJECT` picks the project (default: this repository);
    /// `DRIVER_AUDIT_SMOKE_DUMP` prints the brief.
    #[test]
    #[ignore]
    fn real_init_brief_smoke() {
        let Some(cfg) = history::claude_config_dir() else { return };
        let root = std::env::var("DRIVER_AUDIT_SMOKE_PROJECT").unwrap_or_else(|_| {
            let cwd = std::env::current_dir().unwrap();
            let r = cwd.ancestors().find(|p| p.join("Cargo.lock").exists()).unwrap_or(&cwd).to_path_buf();
            r.to_string_lossy().into_owned()
        });
        let t0 = std::time::Instant::now();
        let imp = import_history(&cfg, &root, &[], None, 3).unwrap();
        let input = InitBriefInput {
            project_name: "smoke",
            aggregate: &imp.aggregate,
            digests: &imp.digests,
            existing_skills: &[],
            existing_cards: &[],
            proposals: &[],
            app_sessions: 0,
            page_tokens: 4000,
            token_limit: 150_000,
            tools: InitTools::default(),
            max_tokens: DEFAULT_INIT_BRIEF_TOKENS,
            estimator: &CharEstimator,
        };
        let b = init_brief(&input);
        let tokens = CharEstimator.estimate(&b);
        eprintln!("sessions {} brief {} chars, ~{tokens} tokens, {:?}", imp.digests.len(), b.len(), t0.elapsed());
        if std::env::var_os("DRIVER_AUDIT_SMOKE_DUMP").is_some() {
            eprintln!("{b}");
        }
        assert!(tokens <= DEFAULT_INIT_BRIEF_TOKENS + 2_000);
    }

    #[test]
    fn import_reads_a_config_dir() {
        let cfg = tempfile::tempdir().unwrap();
        let folder = cfg.path().join("projects").join("C--work-proj");
        std::fs::create_dir_all(&folder).unwrap();
        let line = |u: &str, text: &str| {
            json!({"type": "user", "uuid": u, "cwd": "C:\\work\\proj", "timestamp": "2026-10-01T10:00:00Z",
                "origin": {"kind": "human"}, "message": {"role": "user", "content": text}})
            .to_string()
        };
        std::fs::write(folder.join("s1.jsonl"), format!("{}\n", line("u1", "first"))).unwrap();
        std::fs::write(folder.join("s2.jsonl"), format!("{}\n{}\n", line("u1", "a"), line("u2", "b"))).unwrap();
        let imp = import_history(cfg.path(), "C:\\work\\proj", &[], None, 3).unwrap();
        assert_eq!(imp.digests.len(), 2);
        assert_eq!(imp.known_sessions()["s2"], 2);
        assert_eq!(imp.aggregate.prompts, 3);
        let mut m = InitMarker::default();
        m.complete("2026-11-17T10:00:00Z", &imp.digested_files(), &imp.digests);
        std::fs::write(folder.join("s2.jsonl"), format!("{}\n{}\n{}\n", line("u1", "a"), line("u2", "b"), line("u3", "c"))).unwrap();
        let again = import_history(cfg.path(), "C:\\work\\proj", &[], Some(&m), 3).unwrap();
        assert_eq!(again.digests.len(), 1);
        assert_eq!(again.digests[0].cli_session_id, "s2");
        let page = history::session_page_by_id(&again.digested_files(), "s2", 1, 4000, &CharEstimator).unwrap();
        assert!(page.text.contains("L3 user: c"));
        assert!(history::session_page_by_id(&again.digested_files(), "s1", 1, 4000, &CharEstimator).is_err());
    }
}
