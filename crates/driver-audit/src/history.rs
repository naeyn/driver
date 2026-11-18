//! Read-only importer for Claude Code CLI transcripts (init mode): locating a
//! project's transcripts, a tolerant streaming parser, a bounded per-session digest,
//! cross-session aggregates with evidence, and paged excerpts for the init session.
//!
//! # Where transcripts live
//! `<config>/projects/<encoded path>/<session id>.jsonl`, where `<config>` is
//! `CLAUDE_CONFIG_DIR` or `~/.claude` and the encoding replaces every character that
//! is not an ASCII letter or digit with `-` (`C:\Users\me\repo` → `C--Users-me-repo`).
//! Subagent transcripts sit in `<session id>/subagents/agent-*.jsonl`; they are
//! counted, not parsed. The encoding is lossy (`a-b` and `a\b` encode alike), so
//! attribution also checks the first `cwd` recorded in each file:
//! * the folder named exactly like the project (or an extra root): files whose cwd
//!   lies outside every root are skipped; files without a cwd are kept;
//! * folders named `<encoded>-…` (worktrees such as `<project>\.claude\worktrees\x`):
//!   only files whose cwd lies inside the project or an extra root are kept, so a
//!   sibling `<project>-v2` is not attributed;
//! * anything else (temp folders that merely contain the encoding) is ignored.
//!
//! # Record format (empirical, Claude Code 2.x)
//! One JSON object per line with a `type`. Used: `user`, `assistant`, `system`
//! (`compact_boundary`, `turn_duration`), `ai-title` (`aiTitle`), `summary`
//! (`summary`). Every other type (`api-request-blob`, `file-history-snapshot`,
//! `attachment`, `cost-state`, …) is skipped, as are unparsable lines. Common keys:
//! `uuid`, `timestamp`, `cwd`, `gitBranch`, `sessionId`, `isSidechain`, `isMeta`.
//! * `assistant.message` has `id`, `model`, `usage` and `content` items `text`,
//!   `thinking` (ignored), `tool_use{id,name,input}`. One API message is split over
//!   several records with the same `message.id`; usage is counted once per id.
//! * `user.message.content` is a string or a list of `text` and
//!   `tool_result{tool_use_id,content,is_error}` items. A human prompt is a user
//!   record that is not meta, not a compact summary, carries no tool result and
//!   whose `origin.kind` (or, in older records, `turnOrigin`) is `human` when present.
//!   `<command-name>` text is a slash command, `<bash-input>` a shell command typed by
//!   the user, other `<some-tag>` text (task notifications, local command output,
//!   system reminders) is machine-generated. `[Request interrupted by user` marks an
//!   interruption; a tool result saying the user "doesn't want to proceed" is a
//!   denied permission, with the user's feedback after "the user said:".
//!
//! # Privacy
//! Nothing here writes, and links are never followed. Tool-result bodies never
//! leave the importer: only counts, the first line of an error (at most
//! [`ERROR_CHARS`] characters) and denial feedback. Every string that leaves (prompts,
//! commands, paths, titles, errors, excerpts) goes through [`crate::redact`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use driver_proto::audit::{Evidence, EvidenceSource};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::commands::{command_of_input, normalize_command, SHELL_TOOLS};
use crate::fsutil::is_link;
use crate::input::{rel_to_workspace, tool_path, EDIT_TOOLS};
use crate::redact::redacted;
use crate::similarity::{content_words, repeated, rule_sentences, KeyedSentence, DEFAULT_THRESHOLD, MIN_WORDS};
use crate::skills::invoked_skill;
use crate::text::{clip, TokenEstimator};

/// Lines longer than this are skipped without being buffered.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
/// Attribution reads at most this many lines of a file to find its `cwd`...
pub const SAMPLE_LINES: usize = 200;
/// ...and at most this many bytes.
pub const SAMPLE_BYTES: u64 = 4 * 1024 * 1024;
/// Characters kept of each prompt in a digest.
pub const PROMPT_CHARS: usize = 600;
/// Prompts kept per digest (the first ones and always the latest).
pub const MAX_PROMPTS: usize = 30;
/// Characters kept of an error line.
pub const ERROR_CHARS: usize = 160;
/// Evidence items per aggregate entry.
pub const MAX_EVIDENCE: usize = 5;
/// Folder names longer than this may be shortened by Claude Code; longer encodings
/// also match on this prefix (with the cwd check).
pub const LONG_NAME: usize = 200;

const MAX_ERRORS: usize = 30;
const MAX_MARKS: usize = 20;
const MAX_COMMANDS: usize = 500;
const MAX_SEQUENCE: usize = 2000;
const MAX_FILES: usize = 500;
const MAX_LOOKUPS: usize = 200;
const MAX_INSTRUCTIONS: usize = 200;
const MAX_TODOS: usize = 10;
const MAX_LIST: usize = 5;
/// Text scanned of one prompt or command (redaction and sentence splitting).
const MAX_SCAN_BYTES: usize = 64 * 1024;
const INTERRUPT_MARK: &str = "[Request interrupted by user";

// ---------------------------------------------------------------------------
// locating transcripts

/// `CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn claude_config_dir() -> Option<PathBuf> {
    config_dir_from(std::env::var_os("CLAUDE_CONFIG_DIR"), dirs::home_dir())
}

/// [`claude_config_dir`] from explicit inputs.
pub fn config_dir_from(env: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    match env {
        Some(v) if !v.is_empty() => Some(PathBuf::from(v)),
        _ => home.map(|h| h.join(".claude")),
    }
}

/// Claude Code's folder name for a project path: every character that is not an
/// ASCII letter or digit becomes `-`.
pub fn encode_project_path(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// `(normalised, windows)`: `\` → `/`, `\\?\` and trailing `/` removed, Git Bash
/// `/c/…` → `c:/…` when `msys`, lower case for Windows paths.
fn norm_path(p: &str, msys: bool) -> (String, bool) {
    let mut s = p.trim().replace('\\', "/");
    if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    let b = s.as_bytes();
    if msys && b.len() >= 2 && b[0] == b'/' && b[1].is_ascii_alphabetic() && (b.len() == 2 || b[2] == b'/') {
        s = format!("{}:{}", b[1] as char, &s[2..]);
    }
    while s.len() > 1 && s.ends_with('/') && !s.ends_with(":/") {
        s.pop();
    }
    let windows = s.as_bytes().get(1) == Some(&b':') || s.starts_with("//");
    if windows {
        s = s.to_ascii_lowercase();
    }
    (s, windows)
}

fn is_windows_path(p: &str) -> bool {
    norm_path(p, false).1
}

/// Is `path` the directory `root` or inside it? Windows paths compare
/// case-insensitively; `\`/`/`, `\\?\` and Git Bash `/c/` forms are accepted.
pub fn path_within(path: &str, root: &str) -> bool {
    let (r, win) = norm_path(root, false);
    if r.is_empty() {
        return false;
    }
    let (p, _) = norm_path(path, win);
    p == r || (p.len() > r.len() && p.starts_with(&r) && (r.ends_with('/') || p.as_bytes()[r.len()] == b'/'))
}

/// How a transcript was attributed to the project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    /// The folder named exactly like the project path.
    Exact,
    /// A folder named `<encoded project>-…` whose file's cwd lies inside the project.
    Prefix,
    /// The folder of a caller-supplied extra root (a worktree elsewhere).
    ExtraRoot,
}

/// One transcript attributed to the project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptFile {
    pub path: PathBuf,
    /// The file stem: Claude Code's session id.
    pub session_id: String,
    /// The folder name under `<config>/projects`.
    pub folder: String,
    pub size: u64,
    /// Modification time, RFC 3339 UTC.
    #[serde(default)]
    pub modified: Option<String>,
    pub matched_by: MatchKind,
    /// The root (project or extra root) it was attributed to.
    pub root: String,
    /// The first cwd recorded in the file.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Subagent transcripts next to it (not parsed).
    #[serde(default)]
    pub subagents: u32,
}

/// A transcript in a candidate folder that was not attributed, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedTranscript {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptScan {
    /// Oldest first (by modification time).
    pub files: Vec<TranscriptFile>,
    pub skipped: Vec<SkippedTranscript>,
}

fn name_eq(a: &str, b: &str, ci: bool) -> bool {
    if ci {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn name_starts(name: &str, prefix: &str, ci: bool) -> bool {
    name.len() >= prefix.len()
        && name.is_char_boundary(prefix.len())
        && name_eq(&name[..prefix.len()], prefix, ci)
}

fn rfc3339(t: std::time::SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn read_dir_sorted(dir: &Path) -> io::Result<Vec<(String, PathBuf, fs::Metadata)>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        let Ok(e) = e else { continue };
        let Ok(name) = e.file_name().into_string() else { continue };
        let path = e.path();
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if is_link(&meta) {
            continue;
        }
        out.push((name, path, meta));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn count_subagents(folder: &Path, session: &str) -> u32 {
    let dir = folder.join(session).join("subagents");
    match fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() && !is_link(&m) => read_dir_sorted(&dir)
            .map(|v| {
                v.iter()
                    .filter(|(n, _, m)| m.is_file() && n.ends_with(".jsonl"))
                    .count() as u32
            })
            .unwrap_or(0),
        _ => 0,
    }
}

/// The first `cwd` in the first [`SAMPLE_LINES`] lines / [`SAMPLE_BYTES`] bytes.
pub fn sample_cwd(path: &Path) -> io::Result<Option<String>> {
    let f = open_read_only(path)?;
    let mut r = LineReader::new(BufReader::new(f.take(SAMPLE_BYTES)), 1024 * 1024);
    while let Some(line) = r.next_line()? {
        if line.number as usize > SAMPLE_LINES {
            break;
        }
        let Some(v) = line.bytes.as_deref().and_then(|b| parse_record(b, line.number)) else {
            continue;
        };
        if let Some(c) = v.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()) {
            return Ok(Some(c.to_string()));
        }
    }
    Ok(None)
}

fn open_read_only(path: &Path) -> io::Result<File> {
    let meta = fs::symlink_metadata(path)?;
    if is_link(&meta) || !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    File::open(path)
}

/// Transcripts of the project at `project_path` (and of `extra_roots`, e.g.
/// worktrees elsewhere) under `<config_dir>/projects`. Read-only; links are not
/// followed. A missing `projects` folder is an empty result.
pub fn find_project_transcripts(
    config_dir: &Path,
    project_path: &str,
    extra_roots: &[String],
) -> Result<TranscriptScan, String> {
    let projects = config_dir.join("projects");
    match fs::symlink_metadata(&projects) {
        Ok(m) if m.is_dir() && !is_link(&m) => {}
        Ok(_) => return Err(format!("{} is not a directory", projects.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(TranscriptScan::default()),
        Err(e) => return Err(format!("{}: {e}", projects.display())),
    }
    // (root, encoding, case-insensitive, primary)
    let mut roots: Vec<(String, String, bool, bool)> = Vec::new();
    for (i, r) in std::iter::once(project_path).chain(extra_roots.iter().map(String::as_str)).enumerate() {
        let trimmed = r.trim().trim_end_matches(['/', '\\']);
        if trimmed.is_empty() || roots.iter().any(|(x, ..)| path_within(trimmed, x) && path_within(x, trimmed)) {
            continue;
        }
        let enc = encode_project_path(trimmed);
        roots.push((trimmed.to_string(), enc, is_windows_path(trimmed), i == 0));
    }
    if roots.is_empty() {
        return Err("empty project path".into());
    }
    let folders = read_dir_sorted(&projects).map_err(|e| format!("{}: {e}", projects.display()))?;
    let mut scan = TranscriptScan::default();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (name, folder, meta) in folders {
        if !meta.is_dir() {
            continue;
        }
        let exact = roots.iter().find(|(_, enc, ci, _)| name_eq(&name, enc, *ci));
        let kind_root = match exact {
            Some((root, _, _, primary)) => Some((
                if *primary { MatchKind::Exact } else { MatchKind::ExtraRoot },
                root.clone(),
            )),
            None => roots
                .iter()
                .find(|(_, enc, ci, _)| {
                    name_starts(&name, &format!("{enc}-"), *ci)
                        || (enc.len() > LONG_NAME && name_starts(&name, &enc[..LONG_NAME], *ci))
                })
                .map(|(root, ..)| (MatchKind::Prefix, root.clone())),
        };
        let Some((kind, root)) = kind_root else { continue };
        let Ok(entries) = read_dir_sorted(&folder) else { continue };
        for (fname, path, fmeta) in entries {
            if !fmeta.is_file() {
                continue;
            }
            let Some(stem) = fname.strip_suffix(".jsonl") else { continue };
            let cwd = match sample_cwd(&path) {
                Ok(c) => c,
                Err(e) => {
                    scan.skipped.push(SkippedTranscript { path, reason: format!("unreadable: {e}") });
                    continue;
                }
            };
            let inside = cwd
                .as_deref()
                .map(|c| roots.iter().any(|(r, ..)| path_within(c, r)));
            let keep = match (kind, inside) {
                (MatchKind::Prefix, Some(true)) => true,
                (MatchKind::Prefix, _) => false,
                (_, Some(false)) => false,
                _ => true,
            };
            if !keep {
                let reason = match &cwd {
                    Some(c) => format!("cwd {} lies outside the project", redacted(c)),
                    None => "no cwd recorded in a folder matched by prefix only".into(),
                };
                scan.skipped.push(SkippedTranscript { path, reason });
                continue;
            }
            if !seen.insert(stem.to_string()) {
                continue;
            }
            scan.files.push(TranscriptFile {
                session_id: stem.to_string(),
                folder: name.clone(),
                size: fmeta.len(),
                modified: fmeta.modified().ok().map(rfc3339),
                matched_by: kind,
                root: root.clone(),
                cwd,
                subagents: count_subagents(&folder, stem),
                path,
            });
        }
    }
    scan.files.sort_by(|a, b| a.modified.cmp(&b.modified).then(a.session_id.cmp(&b.session_id)));
    Ok(scan)
}

// ---------------------------------------------------------------------------
// streaming lines

/// One physical line. `bytes` is `None` when the line exceeded the reader's cap; its
/// content was skipped without being buffered. Line numbers are 1-based.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawLine {
    pub number: u64,
    pub bytes: Option<Vec<u8>>,
}

/// A line reader that never holds more than `cap` bytes of one line.
pub struct LineReader<R> {
    inner: R,
    cap: usize,
    line: u64,
    done: bool,
}

impl<R: BufRead> LineReader<R> {
    pub fn new(inner: R, cap: usize) -> Self {
        LineReader { inner, cap, line: 0, done: false }
    }

    pub fn next_line(&mut self) -> io::Result<Option<RawLine>> {
        if self.done {
            return Ok(None);
        }
        let mut buf: Vec<u8> = Vec::new();
        let mut over = false;
        let mut any = false;
        loop {
            let (consumed, found) = {
                let avail = match self.inner.fill_buf() {
                    Ok(a) => a,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                if avail.is_empty() {
                    self.done = true;
                    break;
                }
                any = true;
                let nl = avail.iter().position(|&b| b == b'\n');
                let chunk = &avail[..nl.unwrap_or(avail.len())];
                if !over {
                    if buf.len() + chunk.len() > self.cap {
                        over = true;
                        buf = Vec::new();
                    } else {
                        buf.extend_from_slice(chunk);
                    }
                }
                (nl.map_or(avail.len(), |i| i + 1), nl.is_some())
            };
            self.inner.consume(consumed);
            if found {
                break;
            }
        }
        if !any {
            return Ok(None);
        }
        self.line += 1;
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        Ok(Some(RawLine { number: self.line, bytes: (!over).then_some(buf) }))
    }
}

/// A JSON object from one line (a UTF-8 BOM on line 1 is ignored). `None` for empty,
/// unparsable or non-object lines.
pub fn parse_record(bytes: &[u8], number: u64) -> Option<Value> {
    let b = if number == 1 { bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes) } else { bytes };
    match serde_json::from_slice::<Value>(b) {
        Ok(v @ Value::Object(_)) => Some(v),
        _ => None,
    }
}

fn is_blank(b: &[u8]) -> bool {
    b.iter().all(u8::is_ascii_whitespace)
}

// ---------------------------------------------------------------------------
// small helpers

/// The first `max` bytes of `s`, cut at a char boundary.
fn head_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Redacted, then clipped to one line of at most `max` characters.
fn safe(s: &str, max: usize) -> String {
    clip(&redacted(head_bytes(s, MAX_SCAN_BYTES)), max)
}

fn tail_chars(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let mut out = String::from("…");
    out.extend(s.chars().skip(n - max + 1));
    out
}

fn str_of<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key).and_then(Value::as_str)
}

fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn tag_inner<'t>(text: &'t str, tag: &str) -> Option<&'t str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = text.find(&open)? + open.len();
    let e = text[s..].find(&close).map_or(text.len(), |i| s + i);
    Some(&text[s..e])
}

/// A leading `<some-tag` (lower case, with a hyphen): machine-generated text.
fn leading_tag(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('<')?;
    let end = rest.find(|c: char| c == '>' || c.is_whitespace())?;
    let name = &rest[..end];
    (name.contains('-') && name.split('-').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase())))
        .then_some(name)
}

/// Host of an http(s) URL, lower case, without credentials or port.
pub fn url_host(url: &str) -> Option<String> {
    let rest = url.trim().split_once("://")?.1;
    let host = rest.split(['/', '?', '#']).next()?;
    let host = host.rsplit('@').next()?;
    let host = host.split(':').next()?.to_ascii_lowercase();
    (!host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')).then_some(host)
}

/// Command-line tools whose use is an external lookup (a plugin candidate).
pub const LOOKUP_CLIS: &[&str] = &[
    "gh", "glab", "curl", "wget", "http", "https", "xh", "az", "aws", "gcloud", "kubectl",
    "helm", "psql", "mysql", "sqlite3", "mongosh", "redis-cli", "jira", "sentry-cli",
    "vercel", "netlify", "heroku", "fly", "flyctl", "stripe", "supabase", "firebase",
    "doctl", "invoke-webrequest", "invoke-restmethod", "iwr", "irm", "nslookup", "dig",
];
const SUBCOMMAND_CLIS: &[&str] = &["gh", "glab", "az", "aws", "gcloud", "kubectl", "helm", "jira", "stripe", "supabase", "firebase", "doctl", "vercel", "fly", "flyctl", "heroku", "netlify"];

/// `cli:<tool> [subcommand]` for a normalised command that calls a lookup tool.
pub fn cli_lookup(normalized: &str) -> Option<String> {
    let mut words = normalized.split_whitespace();
    let head = words.next()?;
    let head = head.rsplit(['/', '\\']).next().unwrap_or(head).to_ascii_lowercase();
    let head = head.strip_suffix(".exe").unwrap_or(&head).to_string();
    if !LOOKUP_CLIS.contains(&head.as_str()) {
        return None;
    }
    if SUBCOMMAND_CLIS.contains(&head.as_str()) {
        if let Some(sub) = words.next().filter(|w| !w.starts_with('-') && w.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
            return Some(format!("cli:{head} {sub}"));
        }
    }
    Some(format!("cli:{head}"))
}

/// Does prompt text describe several steps (numbered or bulleted lines, or several
/// sequencing words)?
pub fn has_steps(text: &str) -> bool {
    let listed = text
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            let digits = t.bytes().take_while(u8::is_ascii_digit).count();
            (digits > 0 && matches!(t.as_bytes().get(digits), Some(b'.') | Some(b')')))
                || t.starts_with("- ")
                || t.starts_with("* ")
        })
        .count();
    if listed >= 2 {
        return true;
    }
    let l = format!(" {} ", text.to_lowercase());
    [" then ", " after that", " afterwards", " finally", " first,", " next,", " danach", " dann ", " zuerst"]
        .iter()
        .filter(|m| l.contains(*m))
        .count()
        >= 2
}

// ---------------------------------------------------------------------------
// digest types

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptKind {
    /// Typed by the user.
    Typed,
    /// A human prompt delivered through the SDK (desktop app, IDE).
    Sdk,
    /// A `/command`.
    Slash,
    /// A shell command the user ran (`!cmd`).
    Shell,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompt {
    pub line: u64,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub at: Option<String>,
    pub kind: PromptKind,
    /// Redacted, one line, at most [`PROMPT_CHARS`] characters.
    pub text: String,
}

/// A rule-like sentence from a prompt ("always run cargo fmt first").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instruction {
    pub text: String,
    pub line: u64,
    #[serde(default)]
    pub uuid: Option<String>,
}

/// A located event with a short note.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub line: u64,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub note: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolStat {
    pub calls: u32,
    pub errors: u32,
    #[serde(default)]
    pub denied: u32,
}

/// A normalised shell command (see [`crate::commands`]) with its first occurrence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandStat {
    pub command: String,
    pub count: u32,
    pub errors: u32,
    pub line: u64,
    #[serde(default)]
    pub uuid: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeqItem {
    pub command: String,
    pub line: u64,
    #[serde(default)]
    pub uuid: Option<String>,
}

/// A file written by an edit tool, relative to the session's cwd.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStat {
    pub path: String,
    pub edits: u32,
    pub line: u64,
    #[serde(default)]
    pub uuid: Option<String>,
}

/// An external lookup: `web:<host>`, `web-search`, `mcp:<server>`, `cli:<tool> [sub]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lookup {
    pub key: String,
    pub count: u32,
    pub line: u64,
    #[serde(default)]
    pub uuid: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolError {
    pub tool: String,
    pub line: u64,
    #[serde(default)]
    pub uuid: Option<String>,
    /// The first meaningful line, redacted, at most [`ERROR_CHARS`] characters.
    pub text: String,
}

/// API token usage, counted once per assistant message id.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
}

impl UsageTotals {
    fn of(u: &Value) -> UsageTotals {
        let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        UsageTotals {
            input_tokens: n("input_tokens"),
            output_tokens: n("output_tokens"),
            cache_read_tokens: n("cache_read_input_tokens"),
            cache_creation_tokens: n("cache_creation_input_tokens"),
        }
    }

    fn add(&mut self, o: &UsageTotals) {
        self.input_tokens += o.input_tokens;
        self.output_tokens += o.output_tokens;
        self.cache_read_tokens += o.cache_read_tokens;
        self.cache_creation_tokens += o.cache_creation_tokens;
    }
}

/// Why a session looks unfinished.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// The last record is a tool call without a result.
    PendingToolCall,
    /// The last record is a tool result the model never answered.
    NoReplyAfterToolResult,
    /// The last record is a user prompt without an answer.
    UnansweredPrompt,
    /// The user interrupted and the session ended.
    Interrupted,
    /// The model's last message asks the user something.
    Question,
    /// The last todo list has items that are not completed.
    OpenTodos,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenEnd {
    pub reasons: Vec<EndReason>,
    pub line: u64,
    #[serde(default)]
    pub uuid: Option<String>,
    pub detail: String,
}

/// Bounded, redacted summary of one CLI session. Every list is capped.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionDigest {
    pub cli_session_id: String,
    pub file: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub git_branches: Vec<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub duration_secs: Option<u64>,
    /// Sum of the CLI's turn durations.
    pub active_secs: u64,
    pub models: Vec<String>,
    pub lines: u64,
    pub bad_lines: u64,
    pub oversize_lines: u64,
    pub prompt_count: u32,
    /// The first [`MAX_PROMPTS`]` - 1` prompts and the latest one.
    pub prompts: Vec<Prompt>,
    pub instructions: Vec<Instruction>,
    pub slash_commands: BTreeMap<String, u32>,
    pub skills: BTreeMap<String, u32>,
    pub tools: BTreeMap<String, ToolStat>,
    pub mcp_servers: BTreeMap<String, u32>,
    pub commands: Vec<CommandStat>,
    pub command_sequence: Vec<SeqItem>,
    pub files_edited: Vec<FileStat>,
    /// Edits of files outside the session's cwd (not listed).
    pub files_outside: u32,
    pub lookups: Vec<Lookup>,
    pub errors: Vec<ToolError>,
    pub tool_errors: u32,
    /// A failed shell command run again right away.
    pub retries: u32,
    pub api_errors: u32,
    pub interruptions: Vec<Mark>,
    pub interruption_count: u32,
    /// Denied tool calls; the note carries the user's feedback when given.
    pub denials: Vec<Mark>,
    pub denial_count: u32,
    pub compactions: u32,
    pub usage: UsageTotals,
    pub assistant_messages: u32,
    /// Inline subagent records (old transcript format), not analysed.
    pub sidechain_records: u32,
    pub subagents: u32,
    pub open_todos: Vec<String>,
    pub last_assistant_text: Option<String>,
    pub ended_mid_task: Option<OpenEnd>,
}

#[derive(Clone, Debug)]
pub struct DigestOptions {
    pub max_line_bytes: usize,
    pub max_prompts: usize,
    pub prompt_chars: usize,
}

impl Default for DigestOptions {
    fn default() -> Self {
        DigestOptions { max_line_bytes: MAX_LINE_BYTES, max_prompts: MAX_PROMPTS, prompt_chars: PROMPT_CHARS }
    }
}

// ---------------------------------------------------------------------------
// classification shared by the digest and the pages

enum UserText {
    Prompt(PromptKind, String),
    Slash(String, String),
    Shell(String),
    Machine(String),
    Skip,
}

fn human_kind(v: &Value) -> Option<PromptKind> {
    let sdk = str_of(v, "promptSource") == Some("sdk");
    let kind = if sdk { PromptKind::Sdk } else { PromptKind::Typed };
    if let Some(k) = v.get("origin").and_then(|o| o.get("kind")).and_then(Value::as_str) {
        return (k == "human").then_some(kind);
    }
    match str_of(v, "turnOrigin") {
        Some("human") => Some(kind),
        Some("sdk") => Some(PromptKind::Sdk),
        Some(_) => None,
        None => Some(kind),
    }
}

/// Classify the text items of a user record that carries no tool result.
fn classify_user_text(v: &Value, texts: &[&str]) -> UserText {
    if flag(v, "isMeta") || flag(v, "isVisibleInTranscriptOnly") || flag(v, "isCompactSummary") {
        return UserText::Skip;
    }
    let text: Vec<&str> = texts
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty() && !t.starts_with("<system-reminder>"))
        .collect();
    let text = text.join("\n");
    if text.is_empty() {
        return UserText::Skip;
    }
    let Some(kind) = human_kind(v) else {
        return match leading_tag(&text) {
            Some(t) => UserText::Machine(t.to_string()),
            None => UserText::Skip,
        };
    };
    if text.starts_with("<command-") {
        if let Some(name) = tag_inner(&text, "command-name") {
            let name = name.trim().trim_start_matches('/');
            if name.is_empty() {
                return UserText::Skip;
            }
            let args = tag_inner(&text, "command-args").unwrap_or("").trim();
            let shown = if args.is_empty() { format!("/{name}") } else { format!("/{name} {args}") };
            return UserText::Slash(name.to_string(), shown);
        }
    }
    if text.starts_with("<bash-input>") {
        let cmd = tag_inner(&text, "bash-input").unwrap_or("").trim();
        return if cmd.is_empty() { UserText::Skip } else { UserText::Shell(cmd.to_string()) };
    }
    if let Some(t) = leading_tag(&text) {
        return UserText::Machine(t.to_string());
    }
    UserText::Prompt(kind, text)
}

/// The first text of a tool result's content (a string or the first text item).
fn result_head(c: Option<&Value>) -> &str {
    match c {
        Some(Value::String(s)) => s,
        Some(Value::Array(a)) => a
            .iter()
            .find(|i| str_of(i, "type") == Some("text"))
            .and_then(|i| str_of(i, "text"))
            .unwrap_or(""),
        _ => "",
    }
}

fn result_lines(c: Option<&Value>) -> usize {
    match c {
        Some(Value::String(s)) => s.lines().count(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|i| str_of(i, "text"))
            .map(|t| t.lines().count())
            .sum(),
        _ => 0,
    }
}

/// `Some(feedback)` when a tool result reports a denied permission.
fn denial(body: &str) -> Option<&str> {
    let head = head_bytes(body, 8192);
    if !(head.contains("doesn't want to proceed") || head.contains("tool use was rejected")) {
        return None;
    }
    let lower = head.to_ascii_lowercase();
    Some(match lower.find("the user said:") {
        Some(i) => head[i + "the user said:".len()..].trim(),
        None => "",
    })
}

/// The first meaningful line of an error result, redacted and clipped.
fn error_line(body: &str) -> String {
    let mut exit: Option<&str> = None;
    for l in head_bytes(body, 8192).lines() {
        let t = l
            .trim()
            .trim_start_matches("<tool_use_error>")
            .trim_end_matches("</tool_use_error>")
            .trim();
        if t.is_empty() {
            continue;
        }
        if let Some(code) = t.strip_prefix("Exit code ") {
            if code.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
                exit = Some(code);
                continue;
            }
        }
        let s = match exit {
            Some(c) => format!("exit {c}: {t}"),
            None => t.to_string(),
        };
        return safe(&s, ERROR_CHARS);
    }
    exit.map_or_else(|| "error".to_string(), |c| format!("exit {c}"))
}

fn ends_with_question(text: &str) -> bool {
    text.trim_end()
        .lines()
        .last()
        .map(|l| l.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '_' | '`' | ')')))
        .is_some_and(|l| l.ends_with('?'))
}

// ---------------------------------------------------------------------------
// digest builder

#[derive(Clone, Debug, Default)]
struct Loc {
    line: u64,
    uuid: Option<String>,
}

#[derive(Clone, Debug)]
enum Last {
    Nothing,
    Prompt(Loc),
    Text(Loc, bool),
    ToolUse(Loc),
    ToolResult(Loc),
    Interrupt(Loc),
}

struct Pending {
    name: String,
    cmds: Vec<String>,
}

struct Builder<'o> {
    opts: &'o DigestOptions,
    d: SessionDigest,
    usage: HashMap<String, Option<UsageTotals>>,
    anon_messages: u32,
    pending: HashMap<String, Pending>,
    cmd_index: HashMap<String, usize>,
    file_index: HashMap<String, usize>,
    lookup_index: HashMap<String, usize>,
    last_failed: Option<Vec<String>>,
    last: Last,
    last_text: Option<String>,
    todos: Vec<(String, String)>,
    pending_question: bool,
    active_ms: u64,
}

impl<'o> Builder<'o> {
    fn new(session_id: &str, opts: &'o DigestOptions) -> Self {
        Builder {
            opts,
            d: SessionDigest { cli_session_id: session_id.to_string(), ..Default::default() },
            usage: HashMap::new(),
            anon_messages: 0,
            pending: HashMap::new(),
            cmd_index: HashMap::new(),
            file_index: HashMap::new(),
            lookup_index: HashMap::new(),
            last_failed: None,
            last: Last::Nothing,
            last_text: None,
            todos: Vec::new(),
            pending_question: false,
            active_ms: 0,
        }
    }

    fn record(&mut self, line: u64, v: &Value) {
        let t = str_of(v, "type").unwrap_or("");
        let at = str_of(v, "timestamp");
        if let Some(ts) = at.filter(|_| matches!(t, "user" | "assistant" | "system")) {
            if self.d.started_at.is_none() {
                self.d.started_at = Some(ts.to_string());
            }
            self.d.ended_at = Some(ts.to_string());
        }
        if self.d.cwd.is_none() {
            if let Some(c) = str_of(v, "cwd").filter(|c| !c.is_empty()) {
                self.d.cwd = Some(redacted(c));
            }
        }
        if let Some(b) = str_of(v, "gitBranch").filter(|b| !b.is_empty()) {
            let b = safe(b, 120);
            if self.d.git_branches.len() < MAX_LIST && !self.d.git_branches.contains(&b) {
                self.d.git_branches.push(b);
            }
        }
        if flag(v, "isSidechain") {
            self.d.sidechain_records += 1;
            return;
        }
        let loc = Loc { line, uuid: str_of(v, "uuid").map(str::to_string) };
        match t {
            "user" => self.user(loc, v, at),
            "assistant" => self.assistant(loc, v),
            "system" => match str_of(v, "subtype") {
                Some("compact_boundary") => self.d.compactions += 1,
                Some("turn_duration") => {
                    self.active_ms += v.get("durationMs").and_then(Value::as_u64).unwrap_or(0)
                }
                _ => {}
            },
            "ai-title" => {
                if let Some(s) = str_of(v, "aiTitle").filter(|s| !s.trim().is_empty()) {
                    self.d.title = Some(safe(s, 160));
                }
            }
            "summary" if self.d.title.is_none() => {
                if let Some(s) = str_of(v, "summary").filter(|s| !s.trim().is_empty()) {
                    self.d.title = Some(safe(s, 160));
                }
            }
            _ => {}
        }
    }

    fn user(&mut self, loc: Loc, v: &Value, at: Option<&str>) {
        let content = v.get("message").and_then(|m| m.get("content"));
        let mut texts: Vec<&str> = Vec::new();
        let mut had_result = false;
        match content {
            Some(Value::String(s)) => texts.push(s),
            Some(Value::Array(items)) => {
                for it in items {
                    match str_of(it, "type") {
                        Some("text") => texts.extend(str_of(it, "text")),
                        Some("tool_result") => {
                            had_result = true;
                            self.tool_result(&loc, it);
                        }
                        _ => {}
                    }
                }
            }
            _ => return,
        }
        if texts.iter().any(|t| t.trim_start().starts_with(INTERRUPT_MARK)) {
            self.interruption(&loc, "interrupted by the user");
            return;
        }
        if had_result {
            return;
        }
        match classify_user_text(v, &texts) {
            UserText::Prompt(kind, text) => self.prompt(loc, at, kind, &text),
            UserText::Slash(name, shown) => {
                *self.d.slash_commands.entry(safe(&name, 80)).or_default() += 1;
                self.prompt(loc, at, PromptKind::Slash, &shown);
            }
            UserText::Shell(cmd) => self.prompt(loc, at, PromptKind::Shell, &cmd),
            UserText::Machine(_) | UserText::Skip => {}
        }
    }

    fn prompt(&mut self, loc: Loc, at: Option<&str>, kind: PromptKind, text: &str) {
        self.d.prompt_count += 1;
        let clean = redacted(head_bytes(text, MAX_SCAN_BYTES));
        match kind {
            PromptKind::Typed | PromptKind::Sdk => {
                for (s, _) in rule_sentences(&clean) {
                    if self.d.instructions.len() >= MAX_INSTRUCTIONS {
                        break;
                    }
                    self.d.instructions.push(Instruction {
                        text: clip(&s, 300),
                        line: loc.line,
                        uuid: loc.uuid.clone(),
                    });
                }
            }
            PromptKind::Shell => {
                for c in normalize_command(head_bytes(text, MAX_SCAN_BYTES)) {
                    self.command(&safe(&c, 200), &loc);
                }
            }
            PromptKind::Slash => {}
        }
        let p = Prompt {
            line: loc.line,
            uuid: loc.uuid.clone(),
            at: at.map(str::to_string),
            kind,
            text: clip(&clean, self.opts.prompt_chars),
        };
        if self.d.prompts.len() >= self.opts.max_prompts.max(1) {
            self.d.prompts.pop();
        }
        self.d.prompts.push(p);
        self.last = Last::Prompt(loc);
        self.pending_question = false;
    }

    fn interruption(&mut self, loc: &Loc, note: &str) {
        self.d.interruption_count += 1;
        if self.d.interruptions.len() < MAX_MARKS {
            self.d.interruptions.push(Mark { line: loc.line, uuid: loc.uuid.clone(), note: note.to_string() });
        }
        self.last = Last::Interrupt(loc.clone());
    }

    fn tool_stat(&mut self, name: &str) -> &mut ToolStat {
        self.d.tools.entry(name.to_string()).or_default()
    }

    fn tool_result(&mut self, loc: &Loc, it: &Value) {
        let id = str_of(it, "tool_use_id").unwrap_or("");
        let pending = self.pending.remove(id);
        let tool = pending.as_ref().map_or("unknown", |p| p.name.as_str()).to_string();
        let body = result_head(it.get("content"));
        let is_error = it.get("is_error").and_then(Value::as_bool).unwrap_or(false);
        self.last = Last::ToolResult(loc.clone());
        if tool == "AskUserQuestion" {
            self.pending_question = false;
        }
        if let Some(feedback) = denial(body) {
            self.d.denial_count += 1;
            self.tool_stat(&tool).denied += 1;
            if self.d.denials.len() < MAX_MARKS {
                let note = if feedback.is_empty() {
                    format!("{tool} denied")
                } else {
                    format!("{tool} denied: {}", safe(feedback, 300))
                };
                self.d.denials.push(Mark { line: loc.line, uuid: loc.uuid.clone(), note });
            }
            return;
        }
        if body.trim_start().starts_with(INTERRUPT_MARK) {
            self.interruption(loc, &format!("interrupted during {tool}"));
            return;
        }
        let cmds = pending.map(|p| p.cmds).unwrap_or_default();
        if is_error {
            self.d.tool_errors += 1;
            self.tool_stat(&tool).errors += 1;
            if self.d.errors.len() < MAX_ERRORS {
                self.d.errors.push(ToolError {
                    tool: tool.clone(),
                    line: loc.line,
                    uuid: loc.uuid.clone(),
                    text: error_line(body),
                });
            }
            for c in &cmds {
                if let Some(&i) = self.cmd_index.get(c) {
                    self.d.commands[i].errors += 1;
                }
            }
            if !cmds.is_empty() {
                self.last_failed = Some(cmds);
            }
        } else if !cmds.is_empty() {
            self.last_failed = None;
        }
    }

    fn assistant(&mut self, loc: Loc, v: &Value) {
        let Some(msg) = v.get("message") else { return };
        if flag(v, "isApiErrorMessage") {
            self.d.api_errors += 1;
        }
        let usage = msg.get("usage").map(UsageTotals::of);
        match str_of(msg, "id") {
            Some(id) => {
                let e = self.usage.entry(id.to_string()).or_insert(None);
                if usage.is_some() {
                    *e = usage;
                }
            }
            None => self.anon_messages += 1,
        }
        if let Some(m) = str_of(msg, "model").filter(|m| !m.is_empty() && !m.starts_with('<')) {
            let m = safe(m, 80);
            if self.d.models.len() < MAX_LIST && !self.d.models.contains(&m) {
                self.d.models.push(m);
            }
        }
        let cwd = str_of(v, "cwd");
        let Some(Value::Array(items)) = msg.get("content") else { return };
        for it in items {
            match str_of(it, "type") {
                Some("text") => {
                    let t = str_of(it, "text").unwrap_or("");
                    if !t.trim().is_empty() {
                        self.last_text = Some(tail_chars(head_bytes(t.trim_end(), MAX_SCAN_BYTES), 400));
                        self.last = Last::Text(loc.clone(), ends_with_question(t));
                    }
                }
                Some("tool_use") => self.tool_use(&loc, it, cwd),
                _ => {}
            }
        }
    }

    fn tool_use(&mut self, loc: &Loc, it: &Value, cwd: Option<&str>) {
        let name = str_of(it, "name").unwrap_or("unknown").to_string();
        let id = str_of(it, "id").unwrap_or("").to_string();
        let null = Value::Null;
        let input = it.get("input").unwrap_or(&null);
        self.tool_stat(&name).calls += 1;
        if let Some(rest) = name.strip_prefix("mcp__") {
            let server = rest.split("__").next().unwrap_or(rest).to_string();
            *self.d.mcp_servers.entry(server.clone()).or_default() += 1;
            self.lookup(&format!("mcp:{server}"), loc);
        }
        let mut cmds = Vec::new();
        if SHELL_TOOLS.contains(&name.as_str()) {
            if let Some(c) = command_of_input(input) {
                cmds = normalize_command(head_bytes(&c, MAX_SCAN_BYTES))
                    .iter()
                    .map(|c| safe(c, 200))
                    .collect();
                if !cmds.is_empty() && self.last_failed.as_ref() == Some(&cmds) {
                    self.d.retries += 1;
                }
                for c in &cmds {
                    self.command(c, loc);
                }
            }
        }
        if EDIT_TOOLS.contains(&name.as_str()) {
            if let Some(p) = tool_path(input) {
                match rel_to_workspace(p, cwd) {
                    Some(rel) => self.file(&safe(&rel, 300), loc),
                    None => self.d.files_outside += 1,
                }
            }
        }
        if let Some(s) = invoked_skill(&name, input) {
            *self.d.skills.entry(safe(&s, 80)).or_default() += 1;
        }
        match name.as_str() {
            "WebFetch" => {
                if let Some(h) = str_of(input, "url").and_then(url_host) {
                    self.lookup(&format!("web:{h}"), loc);
                }
            }
            "WebSearch" => self.lookup("web-search", loc),
            "TodoWrite" => {
                if let Some(todos) = input.get("todos").and_then(Value::as_array) {
                    self.todos = todos
                        .iter()
                        .filter_map(|t| {
                            let c = str_of(t, "content").or_else(|| str_of(t, "subject"))?;
                            let s = str_of(t, "status").unwrap_or("pending");
                            Some((head_bytes(c, 2048).to_string(), s.to_string()))
                        })
                        .collect();
                }
            }
            "AskUserQuestion" => self.pending_question = true,
            _ => {}
        }
        self.pending.insert(id, Pending { name, cmds });
        self.last = Last::ToolUse(loc.clone());
    }

    fn command(&mut self, c: &str, loc: &Loc) {
        match self.cmd_index.get(c) {
            Some(&i) => self.d.commands[i].count += 1,
            None if self.d.commands.len() < MAX_COMMANDS => {
                self.cmd_index.insert(c.to_string(), self.d.commands.len());
                self.d.commands.push(CommandStat {
                    command: c.to_string(),
                    count: 1,
                    errors: 0,
                    line: loc.line,
                    uuid: loc.uuid.clone(),
                });
            }
            None => {}
        }
        if self.d.command_sequence.len() < MAX_SEQUENCE {
            self.d.command_sequence.push(SeqItem { command: c.to_string(), line: loc.line, uuid: loc.uuid.clone() });
        }
        if let Some(key) = cli_lookup(c) {
            self.lookup(&key, loc);
        }
    }

    fn file(&mut self, rel: &str, loc: &Loc) {
        match self.file_index.get(rel) {
            Some(&i) => self.d.files_edited[i].edits += 1,
            None if self.d.files_edited.len() < MAX_FILES => {
                self.file_index.insert(rel.to_string(), self.d.files_edited.len());
                self.d.files_edited.push(FileStat { path: rel.to_string(), edits: 1, line: loc.line, uuid: loc.uuid.clone() });
            }
            None => {}
        }
    }

    fn lookup(&mut self, key: &str, loc: &Loc) {
        match self.lookup_index.get(key) {
            Some(&i) => self.d.lookups[i].count += 1,
            None if self.d.lookups.len() < MAX_LOOKUPS => {
                self.lookup_index.insert(key.to_string(), self.d.lookups.len());
                self.d.lookups.push(Lookup { key: safe(key, 120), count: 1, line: loc.line, uuid: loc.uuid.clone() });
            }
            None => {}
        }
    }

    fn finish(mut self) -> SessionDigest {
        let mut usage = UsageTotals::default();
        for u in self.usage.values().flatten() {
            usage.add(u);
        }
        self.d.usage = usage;
        self.d.assistant_messages = self.usage.len() as u32 + self.anon_messages;
        self.d.active_secs = self.active_ms / 1000;
        if let (Some(a), Some(b)) = (&self.d.started_at, &self.d.ended_at) {
            if let (Ok(a), Ok(b)) = (
                chrono::DateTime::parse_from_rfc3339(a),
                chrono::DateTime::parse_from_rfc3339(b),
            ) {
                self.d.duration_secs = Some((b - a).num_seconds().max(0) as u64);
            }
        }
        self.d.open_todos = self
            .todos
            .iter()
            .filter(|(_, s)| s != "completed")
            .take(MAX_TODOS)
            .map(|(c, s)| format!("[{s}] {}", safe(c, 160)))
            .collect();
        self.d.last_assistant_text = self.last_text.as_deref().map(|t| safe(t, 400));
        let mut reasons = Vec::new();
        let (at, detail) = match &self.last {
            Last::Nothing => (Loc::default(), String::new()),
            Last::ToolUse(l) => {
                reasons.push(EndReason::PendingToolCall);
                (l.clone(), "the last tool call has no result".to_string())
            }
            Last::ToolResult(l) => {
                reasons.push(EndReason::NoReplyAfterToolResult);
                (l.clone(), "the model never answered the last tool result".to_string())
            }
            Last::Prompt(l) => {
                reasons.push(EndReason::UnansweredPrompt);
                (l.clone(), "the last prompt has no answer".to_string())
            }
            Last::Interrupt(l) => {
                reasons.push(EndReason::Interrupted);
                (l.clone(), "the user interrupted and the session ended".to_string())
            }
            Last::Text(l, question) => {
                if *question {
                    reasons.push(EndReason::Question);
                }
                (l.clone(), "the model's last message asks the user something".to_string())
            }
        };
        if self.pending_question && !reasons.contains(&EndReason::Question) {
            reasons.push(EndReason::Question);
        }
        if !self.d.open_todos.is_empty() {
            reasons.push(EndReason::OpenTodos);
        }
        if !reasons.is_empty() {
            let detail = if reasons == [EndReason::OpenTodos] {
                format!("{} todo items not completed", self.d.open_todos.len())
            } else {
                detail
            };
            self.d.ended_mid_task = Some(OpenEnd { reasons, line: at.line, uuid: at.uuid, detail });
        }
        self.d
    }
}

/// Digest one transcript from a reader (the file name is left empty).
pub fn digest_reader<R: BufRead>(session_id: &str, reader: R, opts: &DigestOptions) -> io::Result<SessionDigest> {
    let mut b = Builder::new(session_id, opts);
    let mut lines = LineReader::new(reader, opts.max_line_bytes);
    while let Some(raw) = lines.next_line()? {
        b.d.lines = raw.number;
        let Some(bytes) = raw.bytes else {
            b.d.oversize_lines += 1;
            continue;
        };
        if is_blank(&bytes) {
            continue;
        }
        match parse_record(&bytes, raw.number) {
            Some(v) => b.record(raw.number, &v),
            None => b.d.bad_lines += 1,
        }
    }
    Ok(b.finish())
}

/// Digest one attributed transcript.
pub fn digest_transcript(file: &TranscriptFile, opts: &DigestOptions) -> io::Result<SessionDigest> {
    let f = open_read_only(&file.path)?;
    let mut d = digest_reader(&file.session_id, BufReader::with_capacity(64 * 1024, f), opts)?;
    d.file = file.path.to_string_lossy().into_owned();
    d.subagents = file.subagents;
    Ok(d)
}

/// Digest every file, oldest first; unreadable files are returned as errors.
pub fn digest_all(files: &[TranscriptFile], opts: &DigestOptions) -> (Vec<SessionDigest>, Vec<(PathBuf, String)>) {
    let mut ok = Vec::new();
    let mut failed = Vec::new();
    for f in files {
        match digest_transcript(f, opts) {
            Ok(d) => ok.push(d),
            Err(e) => failed.push((f.path.clone(), e.to_string())),
        }
    }
    (ok, failed)
}

// ---------------------------------------------------------------------------
// pages

/// A bounded, redacted excerpt of one transcript for the init session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub cli_session_id: String,
    pub text: String,
    /// The first line rendered (0 when nothing was).
    pub first_line: u64,
    /// The last line examined.
    pub last_line: u64,
    /// Where the next page starts; `None` at the end of the file.
    pub next_line: Option<u64>,
    pub entries: u32,
    pub est_tokens: u64,
}

fn call_summary(name: &str, input: &Value) -> String {
    if SHELL_TOOLS.contains(&name) {
        if let Some(c) = command_of_input(input) {
            return format!("{name}: {}", safe(&c, 300));
        }
    }
    if name == "TodoWrite" {
        if let Some(t) = input.get("todos").and_then(Value::as_array) {
            let open = t.iter().filter(|i| str_of(i, "status") != Some("completed")).count();
            let items: Vec<String> = t
                .iter()
                .take(8)
                .filter_map(|i| {
                    Some(format!(
                        "[{}] {}",
                        str_of(i, "status").unwrap_or("?"),
                        safe(str_of(i, "content").or_else(|| str_of(i, "subject"))?, 80)
                    ))
                })
                .collect();
            return format!("TodoWrite: {} items, {open} open: {}", t.len(), items.join("; "));
        }
    }
    if let Some(p) = tool_path(input) {
        return format!("{name} {}", safe(p, 200));
    }
    for k in ["pattern", "url", "query", "skill", "command", "description", "subject"] {
        if let Some(s) = str_of(input, k) {
            return format!("{name} {k}={}", safe(s, 200));
        }
    }
    let keys: Vec<&str> = input.as_object().map(|o| o.keys().map(String::as_str).take(8).collect()).unwrap_or_default();
    format!("{name}({})", keys.join(", "))
}

/// Compact lines for one record; empty for records not worth showing. Thinking,
/// tool-result bodies and machine payloads are never included.
fn render_record(line: u64, v: &Value, names: &mut HashMap<String, String>) -> Vec<String> {
    let mut out = Vec::new();
    if flag(v, "isSidechain") {
        return out;
    }
    match str_of(v, "type").unwrap_or("") {
        "user" => {
            if flag(v, "isCompactSummary") {
                out.push(format!("L{line} (summary of earlier context, omitted)"));
                return out;
            }
            let content = v.get("message").and_then(|m| m.get("content"));
            let mut texts: Vec<&str> = Vec::new();
            let mut had_result = false;
            match content {
                Some(Value::String(s)) => texts.push(s),
                Some(Value::Array(items)) => {
                    for it in items {
                        match str_of(it, "type") {
                            Some("text") => texts.extend(str_of(it, "text")),
                            Some("tool_result") => {
                                had_result = true;
                                let id = str_of(it, "tool_use_id").unwrap_or("");
                                let tool = names.get(id).cloned().unwrap_or_else(|| "tool".into());
                                let body = result_head(it.get("content"));
                                let err = it.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                                let s = if let Some(f) = denial(body) {
                                    if f.is_empty() {
                                        format!("L{line} result {tool}: denied by the user")
                                    } else {
                                        format!("L{line} result {tool}: denied by the user, feedback: {}", safe(f, 600))
                                    }
                                } else if body.trim_start().starts_with(INTERRUPT_MARK) {
                                    format!("L{line} result {tool}: interrupted by the user")
                                } else if err {
                                    format!("L{line} result {tool}: error: {}", error_line(body))
                                } else {
                                    format!("L{line} result {tool}: ok ({} lines)", result_lines(it.get("content")))
                                };
                                out.push(s);
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            if texts.iter().any(|t| t.trim_start().starts_with(INTERRUPT_MARK)) {
                out.push(format!("L{line} (interrupted by the user)"));
                return out;
            }
            if had_result {
                return out;
            }
            match classify_user_text(v, &texts) {
                UserText::Prompt(_, t) => out.push(format!("L{line} user: {}", safe(&t, 2000))),
                UserText::Slash(_, shown) => out.push(format!("L{line} user: {}", safe(&shown, 600))),
                UserText::Shell(c) => out.push(format!("L{line} user ran: {}", safe(&c, 300))),
                UserText::Machine(tag) => out.push(format!("L{line} ({})", safe(&tag, 60))),
                UserText::Skip => {}
            }
        }
        "assistant" => {
            let Some(Value::Array(items)) = v.get("message").and_then(|m| m.get("content")) else {
                return out;
            };
            for it in items {
                match str_of(it, "type") {
                    Some("text") => {
                        let t = str_of(it, "text").unwrap_or("");
                        if !t.trim().is_empty() {
                            out.push(format!("L{line} assistant: {}", safe(t, 1500)));
                        }
                    }
                    Some("tool_use") => {
                        let name = str_of(it, "name").unwrap_or("tool");
                        if let Some(id) = str_of(it, "id") {
                            names.insert(id.to_string(), name.to_string());
                        }
                        let null = Value::Null;
                        out.push(format!("L{line} call {}", call_summary(name, it.get("input").unwrap_or(&null))));
                    }
                    _ => {}
                }
            }
        }
        "system" => {
            if str_of(v, "subtype") == Some("compact_boundary") {
                out.push(format!("L{line} (context compacted)"));
            }
        }
        "ai-title" => {
            if let Some(s) = str_of(v, "aiTitle") {
                out.push(format!("L{line} title: {}", safe(s, 160)));
            }
        }
        "summary" => {
            if let Some(s) = str_of(v, "summary") {
                out.push(format!("L{line} summary: {}", safe(s, 300)));
            }
        }
        _ => {}
    }
    out
}

/// A page of one transcript from `start_line` (1-based) within about `max_tokens`.
/// At least one entry is returned when any remains.
pub fn session_page_from<R: BufRead>(
    reader: R,
    cli_session_id: &str,
    start_line: u64,
    max_tokens: u64,
    est: &dyn TokenEstimator,
) -> io::Result<HistoryPage> {
    page_with_cap(reader, cli_session_id, start_line, max_tokens, est, MAX_LINE_BYTES)
}

fn page_with_cap<R: BufRead>(
    reader: R,
    cli_session_id: &str,
    start_line: u64,
    max_tokens: u64,
    est: &dyn TokenEstimator,
    cap: usize,
) -> io::Result<HistoryPage> {
    let start = start_line.max(1);
    let header = format!("CLI session {} from line {start}\n", safe(cli_session_id, 80));
    let mut text = header.clone();
    let mut used = est.estimate(&header);
    let mut lines = LineReader::new(reader, cap);
    let mut names: HashMap<String, String> = HashMap::new();
    let (mut first, mut last, mut next, mut entries) = (0u64, start.saturating_sub(1), None, 0u32);
    while let Some(raw) = lines.next_line()? {
        if raw.number < start {
            // remember tool names so results on this page can be labelled
            if let Some(b) = raw.bytes.as_deref() {
                if b.windows(10).any(|w| w == b"\"tool_use\"") {
                    if let Some(v) = parse_record(b, raw.number) {
                        if let Some(Value::Array(items)) = v.get("message").and_then(|m| m.get("content")) {
                            for it in items.iter().filter(|i| str_of(i, "type") == Some("tool_use")) {
                                if let (Some(id), Some(n)) = (str_of(it, "id"), str_of(it, "name")) {
                                    names.insert(id.to_string(), n.to_string());
                                }
                            }
                        }
                    }
                }
            }
            continue;
        }
        let rendered = match raw.bytes {
            None => vec![format!("L{} (line over {} bytes, skipped)", raw.number, cap)],
            Some(b) => parse_record(&b, raw.number)
                .map(|v| render_record(raw.number, &v, &mut names))
                .unwrap_or_default(),
        };
        if rendered.is_empty() {
            last = raw.number;
            continue;
        }
        let mut chunk = rendered.join("\n");
        chunk.push('\n');
        let cost = est.estimate(&chunk);
        if entries > 0 && used + cost > max_tokens {
            next = Some(raw.number);
            break;
        }
        if first == 0 {
            first = raw.number;
        }
        text.push_str(&chunk);
        used += cost;
        entries += 1;
        last = raw.number;
    }
    match next {
        Some(n) => text.push_str(&format!("-- more: next page starts at line {n}\n")),
        None => text.push_str("-- end of session\n"),
    }
    Ok(HistoryPage {
        cli_session_id: cli_session_id.to_string(),
        est_tokens: est.estimate(&text),
        text,
        first_line: first,
        last_line: last,
        next_line: next,
        entries,
    })
}

/// [`session_page_from`] over a transcript file.
pub fn session_page(
    path: &Path,
    cli_session_id: &str,
    start_line: u64,
    max_tokens: u64,
    est: &dyn TokenEstimator,
) -> io::Result<HistoryPage> {
    let f = open_read_only(path)?;
    session_page_from(BufReader::with_capacity(64 * 1024, f), cli_session_id, start_line, max_tokens, est)
}

/// [`session_page`] for a session id among attributed files (the init session's
/// page tool). Unknown ids are an error, so the tool cannot read other files.
pub fn session_page_by_id(
    files: &[TranscriptFile],
    cli_session_id: &str,
    start_line: u64,
    max_tokens: u64,
    est: &dyn TokenEstimator,
) -> Result<HistoryPage, String> {
    let f = files
        .iter()
        .find(|f| f.session_id == cli_session_id)
        .ok_or_else(|| format!("unknown CLI session {}", safe(cli_session_id, 80)))?;
    session_page(&f.path, cli_session_id, start_line, max_tokens, est).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// aggregates

/// A counted key across sessions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountEntry {
    pub key: String,
    pub count: u32,
    pub sessions: u32,
    #[serde(default)]
    pub errors: u32,
    pub evidence: Vec<Evidence>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequenceEntry {
    pub steps: Vec<String>,
    pub sessions: u32,
    pub occurrences: u32,
    pub evidence: Vec<Evidence>,
}

/// Similar texts from several sessions (re-explained rules, repeated prompts).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepeatedText {
    /// The most typical member.
    pub text: String,
    /// Words most members share (the explanation).
    pub shared: Vec<String>,
    pub sessions: u32,
    pub occurrences: u32,
    /// The representative describes several steps.
    #[serde(default)]
    pub multi_step: bool,
    pub evidence: Vec<Evidence>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcedureSource {
    /// A recurring sequence of three or more commands.
    Commands,
    /// A recurring multi-step prompt.
    Prompts,
}

/// A recurring manual multi-step procedure: a skill candidate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Procedure {
    pub source: ProcedureSource,
    pub summary: String,
    #[serde(default)]
    pub steps: Vec<String>,
    pub sessions: u32,
    pub evidence: Vec<Evidence>,
}

/// A session that looks unfinished: a card candidate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnfinishedEntry {
    pub cli_session_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub ended_at: Option<String>,
    pub reasons: Vec<EndReason>,
    #[serde(default)]
    pub last_prompt: Option<String>,
    #[serde(default)]
    pub open_todos: Vec<String>,
    pub detail: String,
    pub evidence: Vec<Evidence>,
}

/// Cross-session facts for the init brief. Every entry carries CLI-session evidence.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryAggregate {
    pub sessions: u32,
    pub prompts: u32,
    pub tool_calls: u32,
    pub tool_errors: u32,
    pub first_at: Option<String>,
    pub last_at: Option<String>,
    pub usage: UsageTotals,
    /// Command n-grams (2 to 4) recurring in at least `min_sessions` sessions.
    pub command_sequences: Vec<SequenceEntry>,
    /// Most used commands.
    pub commands: Vec<CountEntry>,
    pub re_explained: Vec<RepeatedText>,
    pub repeated_prompts: Vec<RepeatedText>,
    /// Skill candidates.
    pub procedures: Vec<Procedure>,
    /// Plugin candidates (web hosts, MCP servers, lookup CLIs), most sessions first.
    pub lookups: Vec<CountEntry>,
    /// Card candidates, most recent first.
    pub unfinished: Vec<UnfinishedEntry>,
    /// Files edited in at least two sessions.
    pub hot_files: Vec<CountEntry>,
    pub tools: Vec<CountEntry>,
    pub mcp_servers: Vec<CountEntry>,
    pub slash_commands: Vec<CountEntry>,
    pub skills: Vec<CountEntry>,
    /// The same error (digits masked) in at least two sessions or three times.
    pub recurring_errors: Vec<CountEntry>,
    /// Denied tool calls with the user's feedback (corrections), most recent first.
    pub denials: Vec<Evidence>,
    pub interruptions: u32,
}

/// Evidence pointing into a CLI transcript.
pub fn cli_evidence(session: &str, line: u64, uuid: Option<&str>, note: impl Into<String>) -> Evidence {
    Evidence {
        source: EvidenceSource::CliSession {
            cli_session_id: session.to_string(),
            line: (line > 0).then_some(line),
            uuid: uuid.map(str::to_string),
        },
        note: note.into(),
    }
}

#[derive(Default)]
struct Acc {
    count: u32,
    errors: u32,
    sessions: BTreeSet<usize>,
    evidence: Vec<Evidence>,
}

impl Acc {
    fn add(&mut self, si: usize, count: u32, errors: u32, ev: impl FnOnce() -> Evidence) {
        self.count += count;
        self.errors += errors;
        if self.sessions.insert(si) && self.evidence.len() < MAX_EVIDENCE {
            self.evidence.push(ev());
        }
    }
}

fn counts(map: BTreeMap<String, Acc>, min_sessions: usize, min_count: u32, cap: usize) -> Vec<CountEntry> {
    let mut v: Vec<CountEntry> = map
        .into_iter()
        .filter(|(_, a)| a.sessions.len() >= min_sessions || a.count >= min_count)
        .map(|(key, a)| CountEntry {
            key,
            count: a.count,
            sessions: a.sessions.len() as u32,
            errors: a.errors,
            evidence: a.evidence,
        })
        .collect();
    v.sort_by(|a, b| b.sessions.cmp(&a.sessions).then(b.count.cmp(&a.count)).then(a.key.cmp(&b.key)));
    v.truncate(cap);
    v
}

fn mask_digits(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev = false;
    for c in s.chars() {
        if c.is_ascii_digit() {
            if !prev {
                out.push('#');
            }
            prev = true;
        } else {
            out.push(c);
            prev = false;
        }
    }
    out
}

type Located = (u64, Option<String>);

fn repeated_texts(
    digests: &[SessionDigest],
    items: &[KeyedSentence<usize, Located>],
    min_sessions: usize,
    note: &str,
    cap: usize,
) -> Vec<RepeatedText> {
    let mut out: Vec<RepeatedText> = repeated(items, DEFAULT_THRESHOLD, min_sessions)
        .into_iter()
        .map(|r| {
            let mut evidence = Vec::new();
            let mut seen = BTreeSet::new();
            for m in &r.members {
                if seen.insert(m.group) && evidence.len() < MAX_EVIDENCE {
                    let d = &digests[m.group];
                    evidence.push(cli_evidence(
                        &d.cli_session_id,
                        m.location.0,
                        m.location.1.as_deref(),
                        format!("{note}: {}", clip(&m.text, 160)),
                    ));
                }
            }
            RepeatedText {
                text: r.representative.text.clone(),
                shared: r.shared.clone(),
                sessions: r.groups.len() as u32,
                occurrences: r.members.len() as u32,
                multi_step: has_steps(&r.representative.text),
                evidence,
            }
        })
        .collect();
    out.truncate(cap);
    out
}

/// Cap on clustered items (sentences or prompts), most recent sessions kept.
const MAX_CLUSTER_ITEMS: usize = 20_000;

/// One occurrence of a command n-gram: (digest index, line, uuid).
type GramHit = (usize, u64, Option<String>);

/// Cross-session aggregates. `min_sessions` (default: the audit setting
/// `repetition_min_sessions`, 3) is the spread that makes something recurring.
pub fn aggregate(digests: &[SessionDigest], min_sessions: usize) -> HistoryAggregate {
    let min_sessions = min_sessions.max(2);
    let mut a = HistoryAggregate { sessions: digests.len() as u32, ..Default::default() };
    let mut order: Vec<usize> = (0..digests.len()).collect();
    order.sort_by(|&x, &y| digests[x].started_at.cmp(&digests[y].started_at).then(x.cmp(&y)));

    let mut commands: BTreeMap<String, Acc> = BTreeMap::new();
    let mut lookups: BTreeMap<String, Acc> = BTreeMap::new();
    let mut files: BTreeMap<String, Acc> = BTreeMap::new();
    let mut tools: BTreeMap<String, Acc> = BTreeMap::new();
    let mut mcp: BTreeMap<String, Acc> = BTreeMap::new();
    let mut slash: BTreeMap<String, Acc> = BTreeMap::new();
    let mut skills: BTreeMap<String, Acc> = BTreeMap::new();
    let mut errors: BTreeMap<String, Acc> = BTreeMap::new();
    let mut grams: BTreeMap<Vec<String>, Vec<GramHit>> = BTreeMap::new();
    let mut denials: Vec<(Option<String>, Evidence)> = Vec::new();

    for &si in &order {
        let d = &digests[si];
        let sid = d.cli_session_id.as_str();
        a.prompts += d.prompt_count;
        a.tool_errors += d.tool_errors;
        a.interruptions += d.interruption_count;
        a.usage.add(&d.usage);
        a.tool_calls += d.tools.values().map(|t| t.calls).sum::<u32>();
        if let Some(s) = &d.started_at {
            if a.first_at.as_ref().is_none_or(|f| s < f) {
                a.first_at = Some(s.clone());
            }
        }
        if let Some(e) = &d.ended_at {
            if a.last_at.as_ref().is_none_or(|l| e > l) {
                a.last_at = Some(e.clone());
            }
        }
        for c in &d.commands {
            commands.entry(c.command.clone()).or_default().add(si, c.count, c.errors, || {
                cli_evidence(sid, c.line, c.uuid.as_deref(), format!("ran {}", c.command))
            });
        }
        for l in &d.lookups {
            lookups.entry(l.key.clone()).or_default().add(si, l.count, 0, || {
                cli_evidence(sid, l.line, l.uuid.as_deref(), format!("used {}", l.key))
            });
        }
        for f in &d.files_edited {
            files.entry(f.path.clone()).or_default().add(si, f.edits, 0, || {
                cli_evidence(sid, f.line, f.uuid.as_deref(), format!("edited {}", f.path))
            });
        }
        for (name, t) in &d.tools {
            tools.entry(name.clone()).or_default().add(si, t.calls, t.errors, || {
                cli_evidence(sid, 0, None, format!("{} calls of {name}", t.calls))
            });
        }
        for (name, n) in &d.mcp_servers {
            mcp.entry(name.clone()).or_default().add(si, *n, 0, || {
                cli_evidence(sid, 0, None, format!("{n} calls to MCP server {name}"))
            });
        }
        for (name, n) in &d.slash_commands {
            let first = d.prompts.iter().find(|p| p.kind == PromptKind::Slash && p.text.starts_with(&format!("/{name}")));
            slash.entry(name.clone()).or_default().add(si, *n, 0, || {
                cli_evidence(sid, first.map_or(0, |p| p.line), first.and_then(|p| p.uuid.as_deref()), format!("/{name}"))
            });
        }
        for (name, n) in &d.skills {
            skills.entry(name.clone()).or_default().add(si, *n, 0, || {
                cli_evidence(sid, 0, None, format!("skill {name} invoked {n} times"))
            });
        }
        for e in &d.errors {
            let key = format!("{}: {}", e.tool, clip(&mask_digits(&e.text), 120));
            errors.entry(key).or_default().add(si, 1, 1, || {
                cli_evidence(sid, e.line, e.uuid.as_deref(), format!("{} failed: {}", e.tool, e.text))
            });
        }
        for m in &d.denials {
            denials.push((d.ended_at.clone(), cli_evidence(sid, m.line, m.uuid.as_deref(), m.note.clone())));
        }
        // command n-grams, first occurrence per session
        let seq = &d.command_sequence;
        let mut local: BTreeSet<Vec<String>> = BTreeSet::new();
        for n in 2..=4usize {
            if seq.len() < n {
                break;
            }
            for w in seq.windows(n) {
                let pat: Vec<String> = w.iter().map(|s| s.command.clone()).collect();
                let distinct: BTreeSet<&String> = pat.iter().collect();
                if distinct.len() < 2 || !local.insert(pat.clone()) {
                    continue;
                }
                grams.entry(pat).or_default().push((si, w[0].line, w[0].uuid.clone()));
            }
        }
    }

    // sequences: recurring, minus patterns inside a longer one with the same sessions
    let mut kept: Vec<(Vec<String>, Vec<GramHit>, BTreeSet<usize>)> = grams
        .into_iter()
        .filter_map(|(p, occ)| {
            let ss: BTreeSet<usize> = occ.iter().map(|o| o.0).collect();
            (ss.len() >= min_sessions).then_some((p, occ, ss))
        })
        .collect();
    let snapshot: Vec<(Vec<String>, BTreeSet<usize>)> = kept.iter().map(|(p, _, s)| (p.clone(), s.clone())).collect();
    kept.retain(|(p, _, ss)| {
        !snapshot.iter().any(|(q, qs)| {
            q.len() > p.len() && qs == ss && q.windows(p.len()).any(|w| w == p.as_slice())
        })
    });
    kept.sort_by(|x, y| {
        y.2.len()
            .cmp(&x.2.len())
            .then(y.0.len().cmp(&x.0.len()))
            .then(x.0.cmp(&y.0))
    });
    kept.truncate(30);
    for (steps, occ, ss) in kept {
        let evidence: Vec<Evidence> = occ
            .iter()
            .rev()
            .take(MAX_EVIDENCE)
            .map(|(si, line, uuid)| {
                cli_evidence(&digests[*si].cli_session_id, *line, uuid.as_deref(), format!("ran {}", steps.join(" → ")))
            })
            .collect();
        let entry = SequenceEntry { steps, sessions: ss.len() as u32, occurrences: occ.len() as u32, evidence };
        let distinct: BTreeSet<&String> = entry.steps.iter().collect();
        if distinct.len() >= 3 {
            a.procedures.push(Procedure {
                source: ProcedureSource::Commands,
                summary: entry.steps.join(" → "),
                steps: entry.steps.clone(),
                sessions: entry.sessions,
                evidence: entry.evidence.clone(),
            });
        }
        a.command_sequences.push(entry);
    }

    // re-explained instructions and repeated prompts (most recent sessions kept)
    let mut sentences: Vec<KeyedSentence<usize, Located>> = Vec::new();
    let mut prompts: Vec<KeyedSentence<usize, Located>> = Vec::new();
    for &si in order.iter().rev() {
        let d = &digests[si];
        for i in &d.instructions {
            if sentences.len() >= MAX_CLUSTER_ITEMS {
                break;
            }
            let words = content_words(&i.text);
            if words.len() >= MIN_WORDS {
                sentences.push(KeyedSentence { group: si, location: (i.line, i.uuid.clone()), text: i.text.clone(), words });
            }
        }
        for p in &d.prompts {
            if prompts.len() >= MAX_CLUSTER_ITEMS || !matches!(p.kind, PromptKind::Typed | PromptKind::Sdk) {
                continue;
            }
            let words = content_words(&p.text);
            if words.len() >= 4 {
                prompts.push(KeyedSentence { group: si, location: (p.line, p.uuid.clone()), text: p.text.clone(), words });
            }
        }
    }
    a.re_explained = repeated_texts(digests, &sentences, min_sessions, "said", 30);
    a.repeated_prompts = repeated_texts(digests, &prompts, min_sessions, "asked", 30);
    for r in a.repeated_prompts.iter().filter(|r| r.multi_step) {
        a.procedures.push(Procedure {
            source: ProcedureSource::Prompts,
            summary: clip(&r.text, 200),
            steps: Vec::new(),
            sessions: r.sessions,
            evidence: r.evidence.clone(),
        });
    }

    // unfinished sessions, most recent first
    let mut unfinished: Vec<UnfinishedEntry> = order
        .iter()
        .rev()
        .filter_map(|&si| {
            let d = &digests[si];
            let end = d.ended_mid_task.as_ref()?;
            let last_prompt = d.prompts.iter().rfind(|p| p.kind != PromptKind::Shell);
            let mut evidence = vec![cli_evidence(&d.cli_session_id, end.line, end.uuid.as_deref(), end.detail.clone())];
            if let Some(p) = last_prompt {
                if p.line != end.line {
                    evidence.push(cli_evidence(&d.cli_session_id, p.line, p.uuid.as_deref(), "last prompt"));
                }
            }
            Some(UnfinishedEntry {
                cli_session_id: d.cli_session_id.clone(),
                title: d.title.clone(),
                ended_at: d.ended_at.clone(),
                reasons: end.reasons.clone(),
                last_prompt: last_prompt.map(|p| clip(&p.text, 300)),
                open_todos: d.open_todos.clone(),
                detail: end.detail.clone(),
                evidence,
            })
        })
        .collect();
    unfinished.truncate(40);
    a.unfinished = unfinished;

    a.commands = counts(commands, 1, 0, 40);
    a.lookups = counts(lookups, 1, 0, 40);
    a.hot_files = counts(files, 2, 8, 40);
    a.tools = counts(tools, 1, 0, 60);
    a.mcp_servers = counts(mcp, 1, 0, 40);
    a.slash_commands = counts(slash, 1, 0, 40);
    a.skills = counts(skills, 1, 0, 40);
    a.recurring_errors = counts(errors, 2, 3, 30);
    denials.sort_by(|x, y| y.0.cmp(&x.0));
    a.denials = denials.into_iter().map(|(_, e)| e).take(30).collect();
    a
}

/// `cli_session_id → lines` of the digested sessions (for evidence validation).
pub fn known_sessions(digests: &[SessionDigest]) -> BTreeMap<String, u64> {
    digests.iter().map(|d| (d.cli_session_id.clone(), d.lines)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::CharEstimator;
    use serde_json::json;
    use std::io::Write;

    const CWD: &str = "C:\\Users\\me\\repos\\proj";

    fn base(t: &str, uuid: &str) -> Value {
        json!({
            "type": t, "uuid": uuid, "sessionId": "s1", "cwd": CWD, "gitBranch": "main",
            "timestamp": "2026-11-01T10:00:00.000Z", "isSidechain": false,
        })
    }

    fn with(mut v: Value, extra: Value) -> Value {
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    }

    fn prompt(uuid: &str, text: &str) -> Value {
        with(base("user", uuid), json!({"origin": {"kind": "human"}, "promptSource": "typed",
            "message": {"role": "user", "content": text}}))
    }

    fn assistant(uuid: &str, id: &str, content: Value, usage: Value) -> Value {
        with(base("assistant", uuid), json!({"message": {"id": id, "model": "claude-test",
            "role": "assistant", "content": content, "usage": usage}}))
    }

    fn call(uuid: &str, id: &str, tool_id: &str, name: &str, input: Value) -> Value {
        assistant(uuid, id, json!([{"type": "tool_use", "id": tool_id, "name": name, "input": input}]), json!({"input_tokens": 1}))
    }

    fn result(uuid: &str, tool_id: &str, content: &str, is_error: bool) -> Value {
        with(base("user", uuid), json!({"message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": tool_id, "content": content, "is_error": is_error}]}}))
    }

    fn jsonl(lines: &[String]) -> Vec<u8> {
        let mut out = Vec::new();
        for l in lines {
            out.extend_from_slice(l.as_bytes());
            out.push(b'\n');
        }
        out
    }

    fn fixture() -> Vec<String> {
        let mut l: Vec<String> = Vec::new();
        l.push(json!({"type": "permission-mode", "permissionMode": "default"}).to_string()); // 1
        l.push(prompt("u2", "Please fix the login bug. Always run cargo fmt before committing. My key is API_KEY=sk-live-abcdef1234567890abcdef1234").to_string()); // 2
        l.push(assistant("a3", "m1", json!([{"type": "thinking", "thinking": "THINKING_MARKER secret plan", "signature": "x"}, {"type": "text", "text": "Looking."}]),
            json!({"input_tokens": 100, "output_tokens": 10, "cache_read_input_tokens": 5000, "cache_creation_input_tokens": 50})).to_string()); // 3
        l.push(assistant("a4", "m1", json!([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cargo build && cargo test"}}]),
            json!({"input_tokens": 100, "output_tokens": 10, "cache_read_input_tokens": 5000, "cache_creation_input_tokens": 50})).to_string()); // 4
        l.push(result("u5", "t1", "Exit code 101\nerror[E0425]: cannot find value `x`\nSECRET_BODY_LINE2 token=ghp_abcdefghijklmnopqrstuvwxyz0123456789", true).to_string()); // 5
        l.push(assistant("a6", "m2", json!([{"type": "tool_use", "id": "t2", "name": "Bash", "input": {"command": "cargo build && cargo test"}}]),
            json!({"input_tokens": 200, "output_tokens": 20})).to_string()); // 6
        l.push(result("u7", "t2", "BODY_MARKER_OK all good\nline 2\nline 3", false).to_string()); // 7
        l.push(call("a8", "m3", "t3", "Edit", json!({"file_path": "C:\\Users\\me\\repos\\proj\\src\\main.rs", "old_string": "OLD_MARKER", "new_string": "NEW_MARKER"})).to_string()); // 8
        l.push(result("u9", "t3", "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). To tell you how to proceed, the user said:\nuse the helper in src/auth.rs instead", true).to_string()); // 9
        l.push(with(base("user", "u10"), json!({"message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user for tool use]"}]}})).to_string()); // 10
        l.push("{not json".to_string()); // 11
        l.push(with(base("user", "u12"), json!({"isMeta": true, "message": {"role": "user", "content": "<local-command-caveat>Caveat</local-command-caveat>"}})).to_string()); // 12
        l.push(with(base("user", "u13"), json!({"origin": {"kind": "human"}, "message": {"role": "user", "content": "<command-message>review</command-message>\n<command-name>/review</command-name>\n<command-args>src</command-args>"}})).to_string()); // 13
        l.push(with(base("user", "u14"), json!({"origin": {"kind": "task-notification"}, "message": {"role": "user", "content": "<task-notification>done TASK_MARKER</task-notification>"}})).to_string()); // 14
        l.push(with(base("user", "u15"), json!({"origin": {"kind": "human"}, "message": {"role": "user", "content": "<bash-input>git status</bash-input>"}})).to_string()); // 15
        l.push(with(base("system", "s16"), json!({"subtype": "compact_boundary", "compactMetadata": {}})).to_string()); // 16
        l.push(with(base("user", "u17"), json!({"isCompactSummary": true, "message": {"role": "user", "content": "This session is being continued COMPACT_MARKER"}})).to_string()); // 17
        l.push(assistant("a18", "m4", json!([
            {"type": "tool_use", "id": "t4", "name": "Skill", "input": {"skill": "proj:release"}},
            {"type": "tool_use", "id": "t5", "name": "mcp__github__get_issue", "input": {"number": 3}},
            {"type": "tool_use", "id": "t6", "name": "WebFetch", "input": {"url": "https://user:pw@Docs.rs:443/serde"}}]), json!({"input_tokens": 300})).to_string()); // 18
        l.push(with(base("user", "u19"), json!({"message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t4", "content": "ok"},
            {"type": "tool_result", "tool_use_id": "t5", "content": [{"type": "text", "text": "issue body"}]},
            {"type": "tool_result", "tool_use_id": "t6", "content": "page"}]}})).to_string()); // 19
        l.push(call("a20", "m5", "t7", "TodoWrite", json!({"todos": [{"content": "Write tests", "status": "completed"}, {"content": "Update docs", "status": "in_progress"}]})).to_string()); // 20
        l.push(result("u21", "t7", "ok", false).to_string()); // 21
        l.push(json!({"type": "ai-title", "aiTitle": "Fix login bug", "sessionId": "s1"}).to_string()); // 22
        l.push(with(call("a23", "m9", "t9", "Bash", json!({"command": "rm -rf /tmp/x"})), json!({"isSidechain": true})).to_string()); // 23
        l.push(format!("{{\"type\":\"user\",\"pad\":\"{}\"}}", "x".repeat(5000))); // 24 oversize with a 4 KiB cap
        l.push(with(call("a25", "m6", "t8", "Bash", json!({"command": "cargo test"})), json!({"timestamp": "2026-11-01T10:30:00.000Z"})).to_string()); // 25
        l
    }

    fn opts() -> DigestOptions {
        DigestOptions { max_line_bytes: 4096, ..Default::default() }
    }

    #[test]
    fn line_reader_caps_and_numbers() {
        let data = b"a\nBBBBBBBBBB\r\n\nc";
        let mut r = LineReader::new(io::BufReader::with_capacity(3, &data[..]), 5);
        assert_eq!(r.next_line().unwrap(), Some(RawLine { number: 1, bytes: Some(b"a".to_vec()) }));
        assert_eq!(r.next_line().unwrap(), Some(RawLine { number: 2, bytes: None }));
        assert_eq!(r.next_line().unwrap(), Some(RawLine { number: 3, bytes: Some(Vec::new()) }));
        assert_eq!(r.next_line().unwrap(), Some(RawLine { number: 4, bytes: Some(b"c".to_vec()) }));
        assert_eq!(r.next_line().unwrap(), None);
        let mut r = LineReader::new(&b"x\n"[..], 5);
        assert!(r.next_line().unwrap().is_some());
        assert_eq!(r.next_line().unwrap(), None);
        assert!(parse_record(b"\xEF\xBB\xBF{\"a\":1}", 1).is_some());
        assert!(parse_record(b"[1]", 2).is_none());
    }

    #[test]
    fn encoding_config_and_paths() {
        assert_eq!(encode_project_path(r"C:\Users\nikla\Documents\repos\driver"), "C--Users-nikla-Documents-repos-driver");
        assert_eq!(encode_project_path("/home/me/my_repo.x"), "-home-me-my-repo-x");
        assert_eq!(
            config_dir_from(Some(OsString::from("D:/cfg")), Some(PathBuf::from("C:/h"))),
            Some(PathBuf::from("D:/cfg"))
        );
        assert_eq!(config_dir_from(Some(OsString::new()), Some(PathBuf::from("C:/h"))), Some(PathBuf::from("C:/h").join(".claude")));
        assert_eq!(config_dir_from(None, None), None);
        assert!(path_within(r"c:\users\ME\repos\proj\src", r"C:\Users\me\repos\proj"));
        assert!(path_within("/c/Users/me/repos/proj", r"C:\Users\me\repos\proj\"));
        assert!(path_within(r"\\?\C:\Users\me\repos\proj", r"C:\Users\me\repos\proj"));
        assert!(!path_within(r"C:\Users\me\repos\proj-v2", r"C:\Users\me\repos\proj"));
        assert!(!path_within(r"C:\Users\me\repos", r"C:\Users\me\repos\proj"));
        assert!(path_within("/home/me/proj/a", "/home/me/proj"));
        assert!(!path_within("/home/me/Proj/a", "/home/me/proj"));
        assert!(!path_within("/c/x", "/home/me/proj"));
        assert_eq!(url_host("https://user:pw@Docs.rs:443/serde?x"), Some("docs.rs".into()));
        assert_eq!(url_host("not a url"), None);
        assert_eq!(cli_lookup("gh pr view --json"), Some("cli:gh pr".into()));
        assert_eq!(cli_lookup("curl -s"), Some("cli:curl".into()));
        assert_eq!(cli_lookup("cargo build"), None);
        assert!(has_steps("1. build\n2. test\n3. tag"));
        assert!(has_steps("First, build it, then run the tests and finally tag"));
        assert!(!has_steps("fix the login bug"));
    }

    fn write_session(dir: &Path, name: &str, cwd: Option<&str>) {
        fs::create_dir_all(dir).unwrap();
        let mut f = File::create(dir.join(name)).unwrap();
        let rec = match cwd {
            Some(c) => json!({"type": "user", "cwd": c, "message": {"role": "user", "content": "hi there"}}),
            None => json!({"type": "summary", "summary": "old session"}),
        };
        writeln!(f, "{}", json!({"type": "permission-mode"})).unwrap();
        writeln!(f, "{rec}").unwrap();
    }

    #[test]
    fn attribution_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("projects");
        let exact = p.join("C--Users-me-repos-proj");
        write_session(&exact, "a.jsonl", Some(r"C:\Users\me\repos\proj"));
        write_session(&exact, "b.jsonl", None);
        write_session(&exact, "c.jsonl", Some(r"C:\Users\me\repos-proj")); // lossy-encoding collision
        fs::write(exact.join("notes.txt"), "x").unwrap();
        write_session(&exact.join("a").join("subagents"), "agent-1.jsonl", Some(r"C:\Users\me\repos\proj"));
        write_session(&p.join("C--Users-me-repos-proj-v2"), "d.jsonl", Some(r"C:\Users\me\repos\proj-v2"));
        write_session(&p.join("C--Users-me-repos-proj--claude-worktrees-feat"), "e.jsonl", Some(r"C:\Users\me\repos\proj\.claude\worktrees\feat"));
        write_session(&p.join("C--Users-me-repos-proj--claude-worktrees-old"), "h.jsonl", None);
        write_session(&p.join("C--Users-me-AppData-Local-Temp-claude-C--Users-me-repos-proj-x"), "f.jsonl", Some(r"C:\Users\me\repos\proj"));
        write_session(&p.join("C--Users-me-wt-proj-feature"), "g.jsonl", Some(r"C:\Users\me\wt\proj-feature"));

        let scan = find_project_transcripts(tmp.path(), r"C:\Users\me\repos\proj", &[r"C:\Users\me\wt\proj-feature".to_string()]).unwrap();
        let got: Vec<(&str, MatchKind)> = scan.files.iter().map(|f| (f.session_id.as_str(), f.matched_by)).collect::<BTreeSet<_>>().into_iter().collect();
        assert_eq!(
            got,
            vec![("a", MatchKind::Exact), ("b", MatchKind::Exact), ("e", MatchKind::Prefix), ("g", MatchKind::ExtraRoot)]
        );
        let a = scan.files.iter().find(|f| f.session_id == "a").unwrap();
        assert_eq!(a.subagents, 1);
        assert_eq!(a.cwd.as_deref(), Some(r"C:\Users\me\repos\proj"));
        let skipped: BTreeSet<String> = scan.skipped.iter().map(|s| s.path.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(skipped, ["c.jsonl", "d.jsonl", "h.jsonl"].iter().map(|s| s.to_string()).collect());
        // case-insensitive folder match for Windows paths
        let scan = find_project_transcripts(tmp.path(), r"c:\users\me\repos\proj", &[]).unwrap();
        assert!(scan.files.iter().any(|f| f.session_id == "a"));
        // no projects folder
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(find_project_transcripts(empty.path(), "/x", &[]).unwrap(), TranscriptScan::default());
    }

    #[test]
    fn digest_of_a_session() {
        let data = jsonl(&fixture());
        let d = digest_reader("s1", &data[..], &opts()).unwrap();
        assert_eq!(d.lines, 25);
        assert_eq!((d.bad_lines, d.oversize_lines), (1, 1));
        let kinds: Vec<PromptKind> = d.prompts.iter().map(|p| p.kind).collect();
        assert_eq!(kinds, [PromptKind::Typed, PromptKind::Slash, PromptKind::Shell]);
        assert_eq!(d.prompt_count, 3);
        assert_eq!((d.prompts[0].line, d.prompts[0].uuid.as_deref()), (2, Some("u2")));
        assert!(d.prompts[0].text.contains(crate::redact::MARK), "{}", d.prompts[0].text);
        assert_eq!(d.prompts[1].text, "/review src");
        assert!(d.instructions.iter().any(|i| i.text.starts_with("Always run cargo fmt")));
        assert_eq!(d.slash_commands.get("review"), Some(&1));
        let norm = normalize_command("cargo build && cargo test");
        let first = d.commands.iter().find(|c| c.command == norm[0]).unwrap();
        assert_eq!((first.count, first.errors, first.line), (2, 1, 4));
        assert!(d.commands.iter().any(|c| normalize_command("git status").contains(&c.command)));
        assert!(!d.commands.iter().any(|c| c.command.contains("rm")), "sidechain commands are not counted");
        assert_eq!(d.retries, 1);
        assert_eq!(d.files_edited.len(), 1);
        assert_eq!(d.files_edited[0].path, "src/main.rs");
        assert_eq!(d.denial_count, 1);
        assert!(d.denials[0].note.contains("use the helper in src/auth.rs instead"), "{:?}", d.denials);
        assert_eq!(d.interruption_count, 1);
        assert_eq!(d.tool_errors, 1);
        assert!(d.errors[0].text.starts_with("exit 101: error[E0425]"), "{}", d.errors[0].text);
        assert_eq!(d.tools["Bash"], ToolStat { calls: 3, errors: 1, denied: 0 });
        assert_eq!(d.tools["Edit"].denied, 1);
        assert_eq!(d.compactions, 1);
        assert_eq!(d.skills.get("release"), Some(&1));
        assert_eq!(d.mcp_servers.get("github"), Some(&1));
        let keys: Vec<&str> = d.lookups.iter().map(|l| l.key.as_str()).collect();
        assert!(keys.contains(&"web:docs.rs") && keys.contains(&"mcp:github"), "{keys:?}");
        assert_eq!(d.title.as_deref(), Some("Fix login bug"));
        assert_eq!(d.sidechain_records, 1);
        assert_eq!(d.usage.input_tokens, 100 + 200 + 1 + 300 + 1 + 1, "usage counted once per message id");
        assert_eq!(d.usage.cache_read_tokens, 5000);
        assert_eq!(d.assistant_messages, 6);
        assert_eq!(d.models, ["claude-test"]);
        assert_eq!(d.git_branches, ["main"]);
        assert_eq!(d.duration_secs, Some(1800));
        assert_eq!(d.open_todos, ["[in_progress] Update docs"]);
        let end = d.ended_mid_task.as_ref().unwrap();
        assert_eq!(end.reasons, [EndReason::PendingToolCall, EndReason::OpenTodos]);
        assert_eq!(end.line, 25);
        // nothing private leaves
        let s = serde_json::to_string(&d).unwrap();
        for bad in ["SECRET_BODY_LINE2", "BODY_MARKER_OK", "ghp_", "sk-live", "THINKING_MARKER", "TASK_MARKER", "COMPACT_MARKER", "OLD_MARKER", "NEW_MARKER", "issue body", "Caveat"] {
            assert!(!s.contains(bad), "{bad} leaked: {s}");
        }
        // a digest round-trips (the core may cache it)
        let back: SessionDigest = serde_json::from_str(&s).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn question_unanswered_and_prompt_window() {
        let mut l = vec![prompt("u1", "first prompt here").to_string()];
        for i in 0..40 {
            l.push(prompt(&format!("p{i}"), &format!("prompt number {i}")).to_string());
        }
        l.push(assistant("a", "m1", json!([{"type": "text", "text": "Done. Should I also **commit** this?"}]), json!({})).to_string());
        let d = digest_reader("s", &jsonl(&l)[..], &DigestOptions::default()).unwrap();
        assert_eq!(d.prompt_count, 41);
        assert_eq!(d.prompts.len(), MAX_PROMPTS);
        assert_eq!(d.prompts[0].text, "first prompt here");
        assert_eq!(d.prompts.last().unwrap().text, "prompt number 39");
        assert_eq!(d.ended_mid_task.unwrap().reasons, [EndReason::Question]);

        let l = [prompt("u1", "do it").to_string(), assistant("a", "m1", json!([{"type": "text", "text": "Done."}]), json!({})).to_string()];
        let d = digest_reader("s", &jsonl(&l)[..], &DigestOptions::default()).unwrap();
        assert_eq!(d.ended_mid_task, None);

        // older records without origin: plain text is a prompt, tags are not
        let l = [
            json!({"type": "user", "message": {"role": "user", "content": "old style prompt"}}).to_string(),
            json!({"type": "user", "message": {"role": "user", "content": "<local-command-stdout>x</local-command-stdout>"}}).to_string(),
            json!({"type": "user", "turnOrigin": "peer", "message": {"role": "user", "content": "from a peer"}}).to_string(),
            json!({"type": "user", "turnOrigin": "sdk", "message": {"role": "user", "content": "via sdk"}}).to_string(),
        ];
        let d = digest_reader("s", &jsonl(&l)[..], &DigestOptions::default()).unwrap();
        let got: Vec<(PromptKind, &str)> = d.prompts.iter().map(|p| (p.kind, p.text.as_str())).collect();
        assert_eq!(got, [(PromptKind::Typed, "old style prompt"), (PromptKind::Sdk, "via sdk")]);
        assert_eq!(d.ended_mid_task.unwrap().reasons, [EndReason::UnansweredPrompt]);
    }

    #[test]
    fn pages_are_bounded_redacted_and_complete() {
        let data = jsonl(&fixture());
        let est = CharEstimator;
        let p = page_with_cap(&data[..], "s1", 1, 100_000, &est, 4096).unwrap();
        assert_eq!(p.next_line, None);
        assert_eq!(p.first_line, 2);
        assert!(p.text.contains("L2 user: Please fix the login bug."), "{}", p.text);
        assert!(p.text.contains("L5 result Bash: error: exit 101: error[E0425]"), "{}", p.text);
        assert!(p.text.contains("L7 result Bash: ok (3 lines)"));
        assert!(p.text.contains("L9 result Edit: denied by the user, feedback: use the helper"));
        assert!(p.text.contains("L13 user: /review src"));
        assert!(p.text.contains("L15 user ran: git status"));
        assert!(p.text.contains("L14 (task-notification)"));
        assert!(p.text.contains("L24 (line over"));
        for bad in ["SECRET_BODY_LINE2", "BODY_MARKER_OK", "ghp_", "sk-live", "THINKING_MARKER", "TASK_MARKER", "COMPACT_MARKER", "OLD_MARKER", "NEW_MARKER", "issue body", "rm -rf"] {
            assert!(!p.text.contains(bad), "{bad} leaked: {}", p.text);
        }
        // small pages: every entry exactly once, cursors chain
        let mut start = 1;
        let mut all = String::new();
        let mut pages = 0;
        loop {
            let pg = page_with_cap(&data[..], "s1", start, 60, &est, 4096).unwrap();
            assert!(pg.entries >= 1);
            all.push_str(&pg.text);
            pages += 1;
            match pg.next_line {
                Some(n) => {
                    assert!(n > start);
                    start = n;
                }
                None => break,
            }
        }
        assert!(pages > 3);
        for needle in ["L2 user:", "L9 result Edit", "L25 call Bash: cargo test"] {
            assert_eq!(all.matches(needle).count(), 1, "{needle}");
        }
        // by id: unknown sessions cannot be read
        assert!(session_page_by_id(&[], "nope", 1, 100, &est).is_err());
    }

    fn session(id: &str, day: u32, pending: bool) -> SessionDigest {
        let ts = format!("2026-11-{day:02}T10:00:00.000Z");
        let mut l = vec![
            with(prompt("u1", "Never use npm in this repo, always use pnpm for installs."), json!({"timestamp": ts})).to_string(),
            call("a2", "m1", "t1", "Bash", json!({"command": "cargo build"})).to_string(),
            result("u3", "t1", "ok", false).to_string(),
            call("a4", "m2", "t2", "Bash", json!({"command": "cargo test"})).to_string(),
            result("u5", "t2", "ok", false).to_string(),
            call("a6", "m3", "t3", "Bash", json!({"command": "cargo clippy"})).to_string(),
            result("u7", "t3", "ok", false).to_string(),
            call("a8", "m4", "t4", "WebFetch", json!({"url": "https://docs.rs/tokio"})).to_string(),
            result("u9", "t4", "ok", false).to_string(),
            call("a10", "m5", "t5", "Write", json!({"file_path": "src/lib.rs", "content": "x"})).to_string(),
            result("u11", "t5", "Exit code 2\nfailed to write 12 bytes", true).to_string(),
        ];
        if !pending {
            l.push(assistant("a12", "m6", json!([{"type": "text", "text": "All done."}]), json!({})).to_string());
        }
        let mut d = digest_reader(id, &jsonl(&l)[..], &DigestOptions::default()).unwrap();
        d.started_at = Some(ts.clone());
        d.ended_at = Some(ts);
        d
    }

    #[test]
    fn aggregates_with_evidence() {
        let ds = vec![session("c1", 1, false), session("c2", 2, false), session("c3", 3, true)];
        let a = aggregate(&ds, 3);
        assert_eq!(a.sessions, 3);
        let steps = normalize_command("cargo build")
            .into_iter()
            .chain(normalize_command("cargo test"))
            .chain(normalize_command("cargo clippy"))
            .collect::<Vec<_>>();
        assert_eq!(a.command_sequences.len(), 1, "{:?}", a.command_sequences);
        assert_eq!(a.command_sequences[0].steps, steps);
        assert_eq!(a.command_sequences[0].sessions, 3);
        assert!(a.procedures.iter().any(|p| p.source == ProcedureSource::Commands && p.steps == steps));
        assert_eq!(a.re_explained.len(), 1);
        assert_eq!(a.re_explained[0].sessions, 3);
        assert_eq!(a.lookups[0].key, "web:docs.rs");
        assert_eq!(a.lookups[0].sessions, 3);
        assert_eq!(a.hot_files[0].key, "src/lib.rs");
        assert_eq!(a.recurring_errors.len(), 1);
        assert!(a.recurring_errors[0].key.contains("failed to write # bytes"), "{:?}", a.recurring_errors);
        assert_eq!(a.unfinished.len(), 1);
        assert_eq!(a.unfinished[0].cli_session_id, "c3");
        assert_eq!(a.unfinished[0].reasons, [EndReason::NoReplyAfterToolResult]);
        assert_eq!(a.first_at.as_deref(), Some("2026-11-01T10:00:00.000Z"));
        // all evidence points into CLI sessions with a line
        let mut ev: Vec<&Evidence> = Vec::new();
        ev.extend(a.command_sequences.iter().flat_map(|s| &s.evidence));
        ev.extend(a.re_explained.iter().flat_map(|s| &s.evidence));
        ev.extend(a.lookups.iter().flat_map(|s| &s.evidence));
        ev.extend(a.hot_files.iter().flat_map(|s| &s.evidence));
        ev.extend(a.unfinished.iter().flat_map(|s| &s.evidence));
        assert!(!ev.is_empty());
        for e in ev {
            match &e.source {
                EvidenceSource::CliSession { cli_session_id, line, .. } => {
                    assert!(["c1", "c2", "c3"].contains(&cli_session_id.as_str()));
                    assert!(line.is_some());
                }
                other => panic!("unexpected evidence {other:?}"),
            }
        }
        assert_eq!(known_sessions(&ds)["c1"], 12);
        // below the spread nothing recurs
        let a = aggregate(&ds[..2], 3);
        assert!(a.command_sequences.is_empty() && a.re_explained.is_empty());
    }

    /// Read-only smoke test over the real `~/.claude` of this machine:
    /// `cargo test -p driver-audit real_history -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_history_smoke() {
        let Some(cfg) = claude_config_dir() else { return };
        let root = match std::env::var("DRIVER_AUDIT_SMOKE_PROJECT") {
            Ok(p) => p,
            Err(_) => {
                let cwd = std::env::current_dir().unwrap();
                let r = cwd.ancestors().find(|p| p.join("Cargo.lock").exists()).unwrap_or(&cwd).to_path_buf();
                r.to_string_lossy().into_owned()
            }
        };
        let t0 = std::time::Instant::now();
        let scan = find_project_transcripts(&cfg, &root, &[]).unwrap();
        let (ds, failed) = digest_all(&scan.files, &DigestOptions::default());
        let t1 = t0.elapsed();
        let a = aggregate(&ds, 3);
        eprintln!("scan+digest {t1:?}, aggregate {:?}", t0.elapsed() - t1);
        if std::env::var_os("DRIVER_AUDIT_SMOKE_DUMP").is_some() {
            let mut slim = a.clone();
            slim.tools.truncate(5);
            slim.commands.truncate(5);
            eprintln!("{}", serde_json::to_string_pretty(&slim).unwrap());
        }
        eprintln!(
            "files {} skipped {} failed {} prompts {} tool calls {} sequences {} re-explained {} lookups {} unfinished {} hot files {}",
            scan.files.len(),
            scan.skipped.len(),
            failed.len(),
            a.prompts,
            a.tool_calls,
            a.command_sequences.len(),
            a.re_explained.len(),
            a.lookups.len(),
            a.unfinished.len(),
            a.hot_files.len()
        );
        if let Some(f) = scan.files.last() {
            let p = session_page(&f.path, &f.session_id, 1, 2000, &CharEstimator).unwrap();
            assert!(p.est_tokens < 4000);
        }
    }
}
