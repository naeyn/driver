//! Skills: the SKILL.md folder format, listing, the skills view inventory, Claude
//! Code placement and the personal library.
//!
//! How Claude Code loads a skill (and therefore what it costs):
//! * at session start, every available skill's `name` and `description` (front
//!   matter) are listed in the system prompt: the *standing* cost, paid by every
//!   session whether or not the skill is used ([`standing_tokens`]);
//! * when the skill is invoked (the `Skill` tool, or `/name`), the SKILL.md body is
//!   loaded into the context ([`SkillDoc::body`], `body_tokens`);
//! * further files in the folder are read only when the body tells the agent to.
//!
//! Layout: project skills in `.driver/skills/<name>/SKILL.md`, the personal library
//! in `<appdata>/library/skills/<name>/`, Claude Code placement in
//! `.claude/skills/<name>/`. Dotfiles in a skill folder belong to the app
//! (`.driver-generated`, `.driver-library`) and are excluded from hashes and copies.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use driver_proto::audit::{
    FileChange, FileChangeKind, LibraryStatus, Proposal, ProposalState, ProposalTarget,
    SkillInfo, SkillScope, SkillUsage,
};
use driver_proto::{Event, EventData, MessageOrigin, SessionId};

use crate::fsutil;
use crate::input::{Extras, LogView};
use crate::text::{self, FrontMatter, TokenEstimator};

pub const SKILLS_DIR: &str = ".driver/skills";
pub const CLAUDE_SKILLS_DIR: &str = ".claude/skills";
pub const SKILL_FILE: &str = "SKILL.md";
/// Marker in a generated copy (Claude Code placement).
pub const GENERATED_MARKER: &str = ".driver-generated";
/// Copy record in a project skill folder: the content hash both sides had when the
/// skill was last promoted to or copied from the library.
pub const LIBRARY_RECORD: &str = ".driver-library";

pub const MAX_NAME: usize = 64;
pub const MAX_DESCRIPTION: usize = 1024;
pub const MAX_SKILL_FILES: usize = 200;
pub const MAX_SKILL_FILE_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_SKILL_BYTES: u64 = 16 * 1024 * 1024;

/// `<appdata>/library/skills`.
pub fn library_skills_dir(appdata: &Path) -> PathBuf {
    appdata.join("library").join("skills")
}

// ---------------------------------------------------------------------------
// format

/// Skill name rules (Claude): at most 64 characters, lower-case letters, digits and
/// hyphens, not containing the reserved words "anthropic" or "claude".
pub fn validate_skill_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("skill name is empty".into());
    }
    if name.len() > MAX_NAME {
        return Err(format!("skill name {name:?} is longer than {MAX_NAME} characters"));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(format!(
            "skill name {name:?} may only contain lower-case letters, digits and '-'"
        ));
    }
    if name.starts_with('-') || name.ends_with('-') || name.contains("--") {
        return Err(format!("skill name {name:?} has a misplaced '-'"));
    }
    if name.contains("anthropic") || name.contains("claude") {
        return Err(format!(
            "skill name {name:?} contains a reserved word (\"anthropic\", \"claude\")"
        ));
    }
    fsutil::validate_component(name)
}

fn has_xml_tag(s: &str) -> bool {
    let b = s.as_bytes();
    for (i, c) in b.iter().enumerate() {
        if *c == b'<' {
            let next = b.get(i + 1).copied().unwrap_or(0);
            if (next.is_ascii_alphabetic() || next == b'/') && s[i..].contains('>') {
                return true;
            }
        }
    }
    false
}

/// Description rules (Claude): non-empty, at most 1024 characters, no XML tags.
pub fn validate_description(d: &str) -> Result<(), String> {
    if d.trim().is_empty() {
        return Err("description is empty".into());
    }
    if d.chars().count() > MAX_DESCRIPTION {
        return Err(format!(
            "description is longer than {MAX_DESCRIPTION} characters"
        ));
    }
    if has_xml_tag(d) {
        return Err("description contains XML tags".into());
    }
    Ok(())
}

/// A parsed SKILL.md.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillDoc {
    /// Folder name.
    pub name: String,
    /// `name:` from the front matter.
    pub declared_name: Option<String>,
    pub description: String,
    pub front_matter: FrontMatter,
    /// Text after the front matter (LF endings).
    pub body: String,
    pub problems: Vec<String>,
}

/// Parse and validate a SKILL.md of folder `folder`.
pub fn parse_skill_md(folder: &str, text: &str) -> SkillDoc {
    let mut problems = Vec::new();
    if let Err(e) = validate_skill_name(folder) {
        problems.push(e);
    }
    let lf = text.replace("\r\n", "\n");
    let (fm, body) = match text::split_front_matter(&lf) {
        Ok((Some(fm), body)) => (fm, body.to_string()),
        Ok((None, body)) => {
            problems.push("SKILL.md has no front matter (name, description)".into());
            (FrontMatter::default(), body.to_string())
        }
        Err(e) => {
            problems.push(format!("front matter: {e}"));
            (FrontMatter::default(), lf.clone())
        }
    };
    let declared_name = fm.str("name").map(|s| s.trim().to_string());
    match &declared_name {
        Some(n) if n != folder => problems.push(format!(
            "front-matter name {n:?} differs from the folder name {folder:?}"
        )),
        None if !fm.fields.is_empty() => problems.push("front matter has no name".into()),
        _ => {}
    }
    let description = fm.str("description").map(|s| s.trim().to_string()).unwrap_or_default();
    if let Err(e) = validate_description(&description) {
        problems.push(e);
    }
    if body.trim().is_empty() {
        problems.push("SKILL.md has no instructions after the front matter".into());
    }
    SkillDoc {
        name: folder.to_string(),
        declared_name,
        description,
        front_matter: fm,
        body,
        problems,
    }
}

/// Standing cost: the line the backend lists for the skill at session start.
pub fn standing_tokens(name: &str, description: &str, estimator: &dyn TokenEstimator) -> u64 {
    estimator.estimate(&format!("- {name}: {}\n", text::one_line(description)))
}

// ---------------------------------------------------------------------------
// listing

/// One file of a skill folder (relative, `/` separators).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillFile {
    pub rel: String,
    pub bytes: u64,
    pub hash: String,
}

/// A skill folder on disk.
#[derive(Clone, Debug)]
pub struct SkillEntry {
    pub name: String,
    pub dir: PathBuf,
    /// `None` when SKILL.md is missing or unreadable.
    pub doc: Option<SkillDoc>,
    /// Files (dotfiles excluded), sorted.
    pub files: Vec<SkillFile>,
    /// Hash over all files (paths and contents).
    pub content_hash: String,
    pub modified: Option<SystemTime>,
    pub problems: Vec<String>,
}

fn walk_files(
    dir: &Path,
    rel: &str,
    depth: usize,
    out: &mut Vec<(String, PathBuf)>,
    problems: &mut Vec<String>,
) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let r = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let Ok(meta) = std::fs::symlink_metadata(e.path()) else { continue };
        if fsutil::is_link(&meta) {
            problems.push(format!("{r} is a link (ignored)"));
            continue;
        }
        if meta.is_dir() {
            if depth >= 8 {
                problems.push(format!("{r} is nested too deeply (ignored)"));
                continue;
            }
            walk_files(&e.path(), &r, depth + 1, out, problems);
        } else if meta.is_file() {
            if out.len() >= MAX_SKILL_FILES {
                problems.push(format!("more than {MAX_SKILL_FILES} files (rest ignored)"));
                return;
            }
            out.push((r, e.path()));
        }
    }
}

/// Read one skill folder.
pub fn read_skill(dir: &Path) -> SkillEntry {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut problems = Vec::new();
    let mut paths = Vec::new();
    walk_files(dir, "", 0, &mut paths, &mut problems);
    let mut files = Vec::new();
    let mut agg = Vec::new();
    let mut total = 0u64;
    let mut modified: Option<SystemTime> = None;
    let mut doc = None;
    for (rel, p) in paths {
        let Ok(meta) = std::fs::metadata(&p) else { continue };
        if let Ok(m) = meta.modified() {
            modified = Some(modified.map_or(m, |x: SystemTime| x.max(m)));
        }
        if let Err(e) = fsutil::validate_rel_path(&rel) {
            problems.push(e);
        }
        if meta.len() > MAX_SKILL_FILE_BYTES {
            problems.push(format!("{rel} is larger than {MAX_SKILL_FILE_BYTES} bytes"));
        }
        total += meta.len();
        let bytes = if meta.len() <= MAX_SKILL_FILE_BYTES {
            std::fs::read(&p).unwrap_or_default()
        } else {
            Vec::new()
        };
        let hash = format!("fnv64:{:016x}", text::fnv64(&bytes));
        agg.extend_from_slice(rel.as_bytes());
        agg.push(0);
        agg.extend_from_slice(hash.as_bytes());
        agg.push(0);
        if rel == SKILL_FILE {
            doc = Some(parse_skill_md(&name, &String::from_utf8_lossy(&bytes)));
        }
        files.push(SkillFile {
            rel,
            bytes: meta.len(),
            hash,
        });
    }
    if total > MAX_SKILL_BYTES {
        problems.push(format!("the skill folder is larger than {MAX_SKILL_BYTES} bytes"));
    }
    if doc.is_none() {
        problems.push("SKILL.md is missing".into());
    }
    if let Some(d) = &doc {
        problems.extend(d.problems.iter().cloned());
    }
    SkillEntry {
        name,
        dir: dir.to_path_buf(),
        doc,
        files,
        content_hash: format!("fnv64:{:016x}", text::fnv64(&agg)),
        modified,
        problems,
    }
}

/// Skill folders under `root` (sorted by name; links and dotfolders skipped).
pub fn list_skills(root: &Path) -> Vec<SkillEntry> {
    let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter(|e| {
            std::fs::symlink_metadata(e.path())
                .map(|m| m.is_dir() && !fsutil::is_link(&m))
                .unwrap_or(false)
        })
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs.iter().map(|d| read_skill(d)).collect()
}

// ---------------------------------------------------------------------------
// usage

/// The skill a `Skill` tool call invoked (`plugin:name` → `name`).
pub fn invoked_skill(name: &str, input: &serde_json::Value) -> Option<String> {
    if name != "Skill" {
        return None;
    }
    let s = ["skill", "command", "name"]
        .iter()
        .find_map(|k| input.get(*k).and_then(|v| v.as_str()))?;
    let s = s.trim().trim_start_matches('/');
    let s = s.rsplit(':').next().unwrap_or(s);
    (!s.is_empty()).then(|| s.to_string())
}

/// A `/name` slash command at the start of a user prompt.
pub fn slash_command(text: &str) -> Option<&str> {
    let t = text.trim_start();
    let rest = t.strip_prefix('/')?;
    let end = rest
        .find(|c: char| c.is_whitespace())
        .unwrap_or(rest.len());
    let cmd = &rest[..end];
    let cmd = cmd.rsplit(':').next().unwrap_or(cmd);
    (!cmd.is_empty() && cmd.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        .then_some(cmd)
}

/// Invocations of each skill: (session, event) pairs in log order.
pub fn skill_invocations<'a>(view: &LogView<'a>) -> BTreeMap<String, Vec<(SessionId, &'a Event)>> {
    let mut out: BTreeMap<String, Vec<(SessionId, &Event)>> = BTreeMap::new();
    for s in &view.sessions {
        for e in view.session_events(s) {
            let skill = match &e.data {
                EventData::ToolCall { name, input, .. } => invoked_skill(name, input),
                EventData::UserMessage {
                    text,
                    origin: MessageOrigin::User,
                    ..
                } => slash_command(text).map(str::to_string),
                _ => None,
            };
            if let Some(k) = skill {
                out.entry(k).or_default().push((s.id.clone(), e));
            }
        }
    }
    out
}

/// Skills available in a session: explicit record, else the default, else unknown.
pub fn skills_available_in<'e>(extras: &'e Extras, session: &SessionId) -> Option<&'e [String]> {
    extras
        .skills_available
        .get(session)
        .map(Vec::as_slice)
        .or(extras.default_skills.as_deref())
}

/// Usage statistics of one skill.
pub fn skill_usage(view: &LogView<'_>, extras: &Extras, name: &str) -> SkillUsage {
    let inv = skill_invocations(view);
    usage_from(view, extras, name, inv.get(name).map(Vec::as_slice).unwrap_or(&[]))
}

fn usage_from(
    view: &LogView<'_>,
    extras: &Extras,
    name: &str,
    inv: &[(SessionId, &Event)],
) -> SkillUsage {
    let mut known = false;
    let mut available = 0u32;
    for s in &view.sessions {
        if let Some(list) = skills_available_in(extras, &s.id) {
            known = true;
            if list.iter().any(|x| x == name) {
                available += 1;
            }
        }
    }
    let sessions: BTreeSet<&SessionId> = inv.iter().map(|(s, _)| s).collect();
    let last = inv.iter().max_by_key(|(_, e)| e.seq);
    let since = match last {
        Some((sid, _)) => {
            let first = view.session(sid).map(|s| s.first_seq).unwrap_or(i64::MAX);
            view.sessions.iter().filter(|s| s.first_seq > first).count() as u32
        }
        None => view.sessions.len() as u32,
    };
    SkillUsage {
        sessions_available: known.then_some(available),
        sessions_invoked: sessions.len() as u32,
        invocations: inv.len() as u32,
        last_used: last.map(|(_, e)| e.at.clone()),
        last_used_session: last.map(|(s, _)| s.clone()),
        sessions_since_last_use: Some(since),
    }
}

// ---------------------------------------------------------------------------
// library

/// Read the copy record of a project skill folder.
pub fn read_library_record(project_skill_dir: &Path) -> Option<String> {
    let t = std::fs::read_to_string(project_skill_dir.join(LIBRARY_RECORD)).ok()?;
    t.lines()
        .find_map(|l| l.strip_prefix("base: "))
        .map(|s| s.trim().to_string())
}

fn library_record_text(hash: &str) -> String {
    format!(
        "# Written by Agentic Driver: content hash shared with the personal library at the last copy.\nbase: {hash}\n"
    )
}

/// How a project skill relates to its library copy (`lib` = `None`: not in library).
pub fn library_status(project: &SkillEntry, lib: Option<&SkillEntry>) -> LibraryStatus {
    let Some(lib) = lib else { return LibraryStatus::NotInLibrary };
    if lib.content_hash == project.content_hash {
        return LibraryStatus::Same;
    }
    match read_library_record(&project.dir) {
        Some(base) => match (project.content_hash != base, lib.content_hash != base) {
            (true, false) => LibraryStatus::ProjectNewer,
            (false, true) => LibraryStatus::LibraryNewer,
            (true, true) => LibraryStatus::Diverged,
            (false, false) => LibraryStatus::Same,
        },
        None => LibraryStatus::Differs,
    }
}

/// Errors of library operations.
#[derive(Debug, thiserror::Error)]
pub enum SkillError {
    #[error("invalid skill name: {0}")]
    InvalidName(String),
    #[error("skill {0:?} not found")]
    NotFound(String),
    #[error("skill {0:?} already exists in the project (update it instead)")]
    AlreadyExists(String),
    #[error("refusing: {0}")]
    Refused(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Result of a copy between project and library.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyOutcome {
    pub name: String,
    pub dest: PathBuf,
    /// Paths relative to the destination skill folder.
    pub changes: Vec<FileChange>,
    pub content_hash: String,
}

/// Make `dst` an exact copy of `src` (non-dot files), atomically per file; stale
/// files in `dst` are removed. Refuses links on either side and invalid names.
pub fn mirror_dir(src: &Path, dst: &Path) -> Result<Vec<FileChange>, SkillError> {
    let mut problems = Vec::new();
    let mut files = Vec::new();
    walk_files(src, "", 0, &mut files, &mut problems);
    if let Some(p) = problems.iter().find(|p| p.contains("link")) {
        return Err(SkillError::Refused(p.clone()));
    }
    let mut total = 0u64;
    for (rel, p) in &files {
        fsutil::validate_rel_path(rel).map_err(SkillError::Refused)?;
        let len = std::fs::metadata(p)?.len();
        if len > MAX_SKILL_FILE_BYTES {
            return Err(SkillError::Refused(format!("{rel} is too large")));
        }
        total += len;
    }
    if total > MAX_SKILL_BYTES {
        return Err(SkillError::Refused("the skill folder is too large".into()));
    }
    if let Ok(m) = std::fs::symlink_metadata(dst) {
        if fsutil::is_link(&m) {
            return Err(SkillError::Refused(format!("{} is a link", dst.display())));
        }
    }
    std::fs::create_dir_all(dst)?;
    let mut changes = Vec::new();
    let wanted: BTreeSet<&str> = files.iter().map(|(r, _)| r.as_str()).collect();
    for (rel, p) in &files {
        let parts: Vec<String> = rel.split('/').map(str::to_string).collect();
        fsutil::ensure_no_links(dst, &parts).map_err(SkillError::Refused)?;
        let target = fsutil::join_parts(dst, &parts);
        let bytes = std::fs::read(p)?;
        let old = std::fs::read(&target).ok();
        if old.as_deref() == Some(bytes.as_slice()) {
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        fsutil::atomic_write(&target, &bytes)?;
        changes.push(FileChange {
            path: rel.clone(),
            kind: if old.is_some() {
                FileChangeKind::Modified
            } else {
                FileChangeKind::Created
            },
            bytes: bytes.len() as u64,
        });
    }
    let mut existing = Vec::new();
    let mut ignored = Vec::new();
    walk_files(dst, "", 0, &mut existing, &mut ignored);
    for (rel, p) in existing {
        if !wanted.contains(rel.as_str()) {
            std::fs::remove_file(&p)?;
            changes.push(FileChange {
                path: rel,
                kind: FileChangeKind::Deleted,
                bytes: 0,
            });
        }
    }
    remove_empty_dirs(dst);
    Ok(changes)
}

fn remove_empty_dirs(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
        if m.is_dir() && !fsutil::is_link(&m) {
            remove_empty_dirs(&e.path());
            let _ = std::fs::remove_dir(e.path()); // fails unless empty
        }
    }
}

fn check_name(name: &str) -> Result<(), SkillError> {
    fsutil::validate_component(name).map_err(SkillError::InvalidName)
}

fn finish_copy(
    project_skills: &Path,
    name: &str,
    dest: PathBuf,
    changes: Vec<FileChange>,
) -> Result<CopyOutcome, SkillError> {
    let entry = read_skill(&dest);
    let pdir = project_skills.join(name);
    let hash = read_skill(&pdir).content_hash;
    fsutil::atomic_write(&pdir.join(LIBRARY_RECORD), library_record_text(&hash).as_bytes())?;
    Ok(CopyOutcome {
        name: name.to_string(),
        dest,
        changes,
        content_hash: entry.content_hash,
    })
}

/// Copy a project skill into the library, replacing the library copy.
pub fn promote_skill(
    project_skills: &Path,
    library_skills: &Path,
    name: &str,
) -> Result<CopyOutcome, SkillError> {
    check_name(name)?;
    let src = project_skills.join(name);
    if !src.join(SKILL_FILE).is_file() {
        return Err(SkillError::NotFound(name.into()));
    }
    std::fs::create_dir_all(library_skills)?;
    let dest = library_skills.join(name);
    let changes = mirror_dir(&src, &dest)?;
    finish_copy(project_skills, name, dest, changes)
}

/// Copy a library skill into the project (`.driver/skills/<name>/`). Fails when the
/// project already has it. Only on a user action: project skills govern the agent.
pub fn add_from_library(
    project_skills: &Path,
    library_skills: &Path,
    name: &str,
) -> Result<CopyOutcome, SkillError> {
    check_name(name)?;
    if project_skills.join(name).exists() {
        return Err(SkillError::AlreadyExists(name.into()));
    }
    update_from_library(project_skills, library_skills, name)
}

/// Replace the project's copy with the library's. Only on a user action.
pub fn update_from_library(
    project_skills: &Path,
    library_skills: &Path,
    name: &str,
) -> Result<CopyOutcome, SkillError> {
    check_name(name)?;
    let src = library_skills.join(name);
    if !src.join(SKILL_FILE).is_file() {
        return Err(SkillError::NotFound(name.into()));
    }
    std::fs::create_dir_all(project_skills)?;
    let dest = project_skills.join(name);
    let changes = mirror_dir(&src, &dest)?;
    finish_copy(project_skills, name, dest, changes)
}

// ---------------------------------------------------------------------------
// inventory

/// Inputs of [`skill_inventory`].
pub struct InventoryInput<'a> {
    /// `<project>/.driver/skills`.
    pub project_skills: &'a Path,
    /// `<appdata>/library/skills`.
    pub library_skills: Option<&'a Path>,
    pub events: &'a [Event],
    pub extras: &'a Extras,
    pub proposals: &'a [Proposal],
    pub estimator: &'a dyn TokenEstimator,
}

fn info_of(
    e: &SkillEntry,
    scope: SkillScope,
    usage: SkillUsage,
    pending: Vec<String>,
    library: LibraryStatus,
    estimator: &dyn TokenEstimator,
) -> SkillInfo {
    let (description, body) = match &e.doc {
        Some(d) => (d.description.clone(), d.body.as_str()),
        None => (String::new(), ""),
    };
    SkillInfo {
        name: e.name.clone(),
        scope,
        path: e.dir.to_string_lossy().into_owned(),
        standing_tokens: if description.is_empty() {
            0
        } else {
            standing_tokens(&e.name, &description, estimator)
        },
        description,
        body_tokens: estimator.estimate(body),
        body_bytes: body.len() as u64,
        files: e.files.len() as u32,
        usage,
        pending_proposals: pending,
        problems: e.problems.clone(),
        library,
    }
}

/// The skills view: project skills (with usage, pending proposals, problems and
/// library status), then library skills the project does not have.
pub fn skill_inventory(input: &InventoryInput<'_>) -> Vec<SkillInfo> {
    let view = LogView::new(input.events, &input.extras.excluded_sessions);
    let inv = skill_invocations(&view);
    let project = list_skills(input.project_skills);
    let library = input.library_skills.map(list_skills).unwrap_or_default();
    let lib_by_name: BTreeMap<&str, &SkillEntry> =
        library.iter().map(|e| (e.name.as_str(), e)).collect();
    let mut pending: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for p in input.proposals {
        if p.state == ProposalState::Pending {
            if let ProposalTarget::Skill { name } = &p.target {
                pending.entry(name.as_str()).or_default().push(p.id.clone());
            }
        }
    }
    let mut out = Vec::new();
    for e in &project {
        let usage = usage_from(
            &view,
            input.extras,
            &e.name,
            inv.get(&e.name).map(Vec::as_slice).unwrap_or(&[]),
        );
        let lib = lib_by_name.get(e.name.as_str()).copied();
        out.push(info_of(
            e,
            SkillScope::Project,
            usage,
            pending.get(e.name.as_str()).cloned().unwrap_or_default(),
            library_status(e, lib),
            input.estimator,
        ));
    }
    let have: BTreeSet<&str> = project.iter().map(|e| e.name.as_str()).collect();
    for e in &library {
        if have.contains(e.name.as_str()) {
            continue;
        }
        out.push(info_of(
            e,
            SkillScope::Library,
            SkillUsage::default(),
            Vec::new(),
            LibraryStatus::OnlyInLibrary,
            input.estimator,
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Claude Code placement

/// How skills reach `.claude/skills/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlacementMode {
    /// A generated copy (with [`GENERATED_MARKER`]); works everywhere.
    Copy,
    /// A directory link (junction on Windows, symlink elsewhere) to the source.
    Reference,
}

/// What exists at a destination folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DestState {
    Missing,
    /// A link; `target` when it could be resolved.
    Link { target: Option<PathBuf> },
    /// A copy we generated: the source hash in the marker, and the hash of what is
    /// there now.
    Generated { marker_hash: String, current_hash: String },
    /// A folder (or file) the user made.
    Foreign,
}

/// One step for the core to carry out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlacementAction {
    /// Copy `source` to `dest` (all non-dot files), then write [`GENERATED_MARKER`]
    /// with `marker`.
    Copy {
        skill: String,
        source: PathBuf,
        dest: PathBuf,
        marker: String,
        /// `dest` holds a generated copy someone edited by hand; copying discards it.
        overwrites_edits: bool,
    },
    Unchanged { skill: String, dest: PathBuf },
    /// Delete the generated copy (its source is gone, or it becomes a link).
    Remove { skill: String, dest: PathBuf },
    /// Create a directory link `dest` → `source`.
    Link { skill: String, source: PathBuf, dest: PathBuf },
    /// Left alone.
    Conflict { skill: String, dest: PathBuf, reason: String },
}

/// The text of a generated copy's marker file.
pub fn generated_marker(skill: &str, source_hash: &str) -> String {
    format!(
        "Generated by Agentic Driver from .driver/skills/{skill}/ - do not edit this copy; it is replaced.\nThat folder is the user's (edit it in the app's Skills view). An agent in a work session proposes a change with the driver tool: call instructions.propose with target {{\"kind\": \"skill\", \"name\": \"{skill}\"}}; the user accepts or rejects it.\nhash: {source_hash}\n"
    )
}

/// Inspect a destination folder.
pub fn dest_state(dest: &Path) -> DestState {
    let Ok(meta) = std::fs::symlink_metadata(dest) else { return DestState::Missing };
    if fsutil::is_link(&meta) {
        return DestState::Link {
            target: std::fs::canonicalize(dest).ok(),
        };
    }
    if !meta.is_dir() {
        return DestState::Foreign;
    }
    match std::fs::read_to_string(dest.join(GENERATED_MARKER)) {
        Ok(t) => {
            let marker_hash = t
                .lines()
                .find_map(|l| l.strip_prefix("hash: "))
                .unwrap_or("")
                .trim()
                .to_string();
            DestState::Generated {
                marker_hash,
                current_hash: read_skill(dest).content_hash,
            }
        }
        Err(_) => DestState::Foreign,
    }
}

/// Plan Claude Code placement of the project's skills into
/// `<project>/.claude/skills/`. Reads the file system; writes nothing.
pub fn plan_claude_placement(project_root: &Path, mode: PlacementMode) -> Vec<PlacementAction> {
    let sources = list_skills(&project_root.join(SKILLS_DIR));
    let dest_root = project_root.join(CLAUDE_SKILLS_DIR);
    let mut existing: Vec<(String, DestState)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dest_root) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if !n.starts_with('.') {
                existing.push((n, dest_state(&e.path())));
            }
        }
    }
    existing.sort_by(|a, b| a.0.cmp(&b.0));
    plan_placement(&sources, &dest_root, &existing, mode)
}

/// Pure planning over source skills and the destination's state.
pub fn plan_placement(
    sources: &[SkillEntry],
    dest_root: &Path,
    existing: &[(String, DestState)],
    mode: PlacementMode,
) -> Vec<PlacementAction> {
    let mut out = Vec::new();
    let state_of: BTreeMap<&str, &DestState> =
        existing.iter().map(|(n, s)| (n.as_str(), s)).collect();
    for s in sources {
        let skill = s.name.clone();
        let dest = dest_root.join(&s.name);
        if fsutil::validate_component(&s.name).is_err() || s.doc.is_none() {
            out.push(PlacementAction::Conflict {
                skill,
                dest,
                reason: "the source skill is invalid (see its problems)".into(),
            });
            continue;
        }
        let state = state_of.get(s.name.as_str()).copied().unwrap_or(&DestState::Missing);
        let marker = generated_marker(&s.name, &s.content_hash);
        match (mode, state) {
            (PlacementMode::Copy, DestState::Missing) => out.push(PlacementAction::Copy {
                skill,
                source: s.dir.clone(),
                dest,
                marker,
                overwrites_edits: false,
            }),
            (
                PlacementMode::Copy,
                DestState::Generated {
                    marker_hash,
                    current_hash,
                },
            ) => {
                if *marker_hash == s.content_hash && *current_hash == s.content_hash {
                    out.push(PlacementAction::Unchanged { skill, dest });
                } else {
                    out.push(PlacementAction::Copy {
                        skill,
                        source: s.dir.clone(),
                        dest,
                        marker,
                        overwrites_edits: current_hash != marker_hash,
                    });
                }
            }
            (PlacementMode::Reference, DestState::Missing) => out.push(PlacementAction::Link {
                skill,
                source: s.dir.clone(),
                dest,
            }),
            (PlacementMode::Reference, DestState::Generated { .. }) => {
                out.push(PlacementAction::Remove {
                    skill: skill.clone(),
                    dest: dest.clone(),
                });
                out.push(PlacementAction::Link {
                    skill,
                    source: s.dir.clone(),
                    dest,
                });
            }
            (_, DestState::Link { target }) => {
                let src = std::fs::canonicalize(&s.dir).ok();
                if target.is_some() && *target == src {
                    if mode == PlacementMode::Reference {
                        out.push(PlacementAction::Unchanged { skill, dest });
                    } else {
                        out.push(PlacementAction::Conflict {
                            skill,
                            dest,
                            reason: "a link to the source exists; remove it to switch to copies".into(),
                        });
                    }
                } else {
                    out.push(PlacementAction::Conflict {
                        skill,
                        dest,
                        reason: "a link to somewhere else exists".into(),
                    });
                }
            }
            (_, DestState::Foreign) => out.push(PlacementAction::Conflict {
                skill,
                dest,
                reason: "a skill folder of the same name exists that the app did not create".into(),
            }),
        }
    }
    let names: BTreeSet<&str> = sources.iter().map(|s| s.name.as_str()).collect();
    for (n, st) in existing {
        if names.contains(n.as_str()) {
            continue;
        }
        if let DestState::Generated { .. } = st {
            out.push(PlacementAction::Remove {
                skill: n.clone(),
                dest: dest_root.join(n),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::testutil::Log;
    use crate::text::CharEstimator;
    use serde_json::json;

    fn write(p: &Path, t: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, t).unwrap();
    }

    fn skill_md(name: &str, desc: &str) -> String {
        format!("---\nname: {name}\ndescription: {desc}\n---\n\n# {name}\n\nDo the thing.\n")
    }

    #[test]
    fn name_and_description_rules() {
        assert!(validate_skill_name("pdf-forms2").is_ok());
        for bad in ["", "PDF", "a_b", "-a", "a--b", "my-claude-skill", "anthropic", "con", &"a".repeat(65)] {
            assert!(validate_skill_name(bad).is_err(), "{bad}");
        }
        assert!(validate_description("Fills PDF forms. Use when x < y.").is_ok());
        assert!(validate_description("Use <tool> here").is_err());
        assert!(validate_description(" ").is_err());
        assert!(validate_description(&"x".repeat(1025)).is_err());
    }

    #[test]
    fn parse_and_problems() {
        let d = parse_skill_md("release", &skill_md("release", "Cut a release."));
        assert!(d.problems.is_empty(), "{:?}", d.problems);
        assert_eq!(d.description, "Cut a release.");
        assert!(d.body.contains("Do the thing."));
        let bad = parse_skill_md("release", "---\nname: other\n---\n");
        assert_eq!(bad.problems.len(), 3, "{:?}", bad.problems);
        let none = parse_skill_md("x", "just text");
        assert!(none.problems.iter().any(|p| p.contains("no front matter")));
    }

    #[test]
    fn usage_counts() {
        let mut log = Log::new();
        log.start("s1", "/w");
        log.tool("s1", "t1", "Skill", json!({"skill": "release"}));
        log.start("s2", "/w");
        log.user("s2", "/release now please");
        log.start("s3", "/w");
        log.start("s4", "/w");
        let extras = Extras {
            default_skills: Some(vec!["release".into(), "unused".into()]),
            ..Default::default()
        };
        let view = LogView::new(&log.events, &BTreeSet::new());
        let u = skill_usage(&view, &extras, "release");
        assert_eq!(u.sessions_available, Some(4));
        assert_eq!(u.sessions_invoked, 2);
        assert_eq!(u.invocations, 2);
        assert_eq!(u.last_used_session, Some(SessionId::from("s2")));
        assert_eq!(u.sessions_since_last_use, Some(2));
        let n = skill_usage(&view, &extras, "unused");
        assert_eq!(n.sessions_invoked, 0);
        assert_eq!(n.sessions_since_last_use, Some(4));
        let unknown = skill_usage(&view, &Extras::default(), "release");
        assert_eq!(unknown.sessions_available, None);
        assert_eq!(invoked_skill("Skill", &json!({"skill": "plug:release"})).as_deref(), Some("release"));
        assert_eq!(slash_command("  /compact"), Some("compact"));
        assert_eq!(slash_command("a /x"), None);
        assert_eq!(slash_command("/usr/bin is a path"), None);
    }

    #[test]
    fn library_roundtrip_and_status() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj/.driver/skills");
        let lib = dir.path().join("appdata/library/skills");
        write(&proj.join("release/SKILL.md"), &skill_md("release", "Cut a release."));
        write(&proj.join("release/scripts/bump.ps1"), "Write-Output bump\n");
        assert!(matches!(
            add_from_library(&proj, &lib, "release"),
            Err(SkillError::AlreadyExists(_))
        ));
        let out = promote_skill(&proj, &lib, "release").unwrap();
        assert_eq!(out.changes.len(), 2);
        assert!(lib.join("release/scripts/bump.ps1").is_file());
        let p = read_skill(&proj.join("release"));
        let l = read_skill(&lib.join("release"));
        assert_eq!(library_status(&p, Some(&l)), LibraryStatus::Same);
        assert_eq!(library_status(&p, None), LibraryStatus::NotInLibrary);
        // library changes
        write(&lib.join("release/SKILL.md"), &skill_md("release", "Cut a release (v2)."));
        let l = read_skill(&lib.join("release"));
        assert_eq!(library_status(&p, Some(&l)), LibraryStatus::LibraryNewer);
        // project changes too
        write(&proj.join("release/notes.md"), "n\n");
        let p = read_skill(&proj.join("release"));
        assert_eq!(library_status(&p, Some(&l)), LibraryStatus::Diverged);
        // update from library removes the stale file
        let up = update_from_library(&proj, &lib, "release").unwrap();
        assert!(up.changes.iter().any(|c| c.path == "notes.md" && c.kind == FileChangeKind::Deleted));
        assert!(!proj.join("release/notes.md").exists());
        let p = read_skill(&proj.join("release"));
        assert_eq!(library_status(&p, Some(&l)), LibraryStatus::Same);
        // project changes only
        write(&proj.join("release/SKILL.md"), &skill_md("release", "Cut a release (v3)."));
        let p = read_skill(&proj.join("release"));
        assert_eq!(library_status(&p, Some(&l)), LibraryStatus::ProjectNewer);
        // without a record: differs
        std::fs::remove_file(proj.join("release").join(LIBRARY_RECORD)).unwrap();
        assert_eq!(library_status(&p, Some(&l)), LibraryStatus::Differs);
        // hostile names
        for bad in ["../x", "..", "a/b", "C:\\x", "con"] {
            assert!(matches!(promote_skill(&proj, &lib, bad), Err(SkillError::InvalidName(_))), "{bad}");
        }
    }

    #[test]
    fn inventory_lists_project_and_library() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("p/.driver/skills");
        let lib = dir.path().join("lib");
        write(&proj.join("release/SKILL.md"), &skill_md("release", "Cut a release."));
        write(&proj.join("Bad_Name/SKILL.md"), "no front matter");
        write(&lib.join("pdf/SKILL.md"), &skill_md("pdf", "Fill PDF forms."));
        let mut log = Log::new();
        log.start("s1", "/w");
        log.tool("s1", "t1", "Skill", json!({"skill": "release"}));
        let proposal: Proposal = serde_json::from_value(json!({
            "id": "p1", "created": "2026-11-01T00:00:00Z", "title": "t",
            "target": {"kind": "skill", "name": "release"}, "action": "edit",
            "content": {"type": "patch", "edits": []}, "evidence": [],
            "cost": {"before_tokens": 0, "after_tokens": 0, "delta_tokens": 0},
            "origin": {"type": "automatic", "reason": "x"}, "state": "pending", "fingerprint": "f"
        }))
        .unwrap();
        let extras = Extras::default();
        let inv = skill_inventory(&InventoryInput {
            project_skills: &proj,
            library_skills: Some(&lib),
            events: &log.events,
            extras: &extras,
            proposals: &[proposal],
            estimator: &CharEstimator,
        });
        assert_eq!(inv.len(), 3);
        let r = inv.iter().find(|s| s.name == "release").unwrap();
        assert_eq!(r.scope, SkillScope::Project);
        assert_eq!(r.usage.invocations, 1);
        assert_eq!(r.pending_proposals, ["p1"]);
        assert!(r.standing_tokens > 0 && r.body_tokens > r.standing_tokens / 4);
        assert_eq!(r.library, LibraryStatus::NotInLibrary);
        let b = inv.iter().find(|s| s.name == "Bad_Name").unwrap();
        assert!(!b.problems.is_empty());
        let l = inv.iter().find(|s| s.name == "pdf").unwrap();
        assert_eq!((l.scope, l.library), (SkillScope::Library, LibraryStatus::OnlyInLibrary));
    }

    #[test]
    fn placement_plan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join(".driver/skills/release/SKILL.md"), &skill_md("release", "Cut a release."));
        write(&root.join(".driver/skills/lint/SKILL.md"), &skill_md("lint", "Lint."));
        write(&root.join(".claude/skills/lint/SKILL.md"), "user's own");
        let plan = plan_claude_placement(root, PlacementMode::Copy);
        assert!(plan.iter().any(|a| matches!(a, PlacementAction::Conflict { skill, .. } if skill == "lint")));
        let copy = plan
            .iter()
            .find_map(|a| match a {
                PlacementAction::Copy { skill, source, dest, marker, overwrites_edits } if skill == "release" => {
                    assert!(!overwrites_edits);
                    Some((source.clone(), dest.clone(), marker.clone()))
                }
                _ => None,
            })
            .unwrap();
        // the core carries it out
        mirror_dir(&copy.0, &copy.1).unwrap();
        std::fs::write(copy.1.join(GENERATED_MARKER), &copy.2).unwrap();
        let plan2 = plan_claude_placement(root, PlacementMode::Copy);
        assert!(plan2.iter().any(|a| matches!(a, PlacementAction::Unchanged { skill, .. } if skill == "release")));
        // hand edit of the copy is detected
        write(&copy.1.join("SKILL.md"), "edited");
        let plan3 = plan_claude_placement(root, PlacementMode::Copy);
        assert!(plan3.iter().any(|a| matches!(a, PlacementAction::Copy { overwrites_edits: true, .. })));
        // source removed: the generated copy goes
        std::fs::remove_dir_all(root.join(".driver/skills/release")).unwrap();
        let plan4 = plan_claude_placement(root, PlacementMode::Copy);
        assert!(plan4.iter().any(|a| matches!(a, PlacementAction::Remove { skill, .. } if skill == "release")));
        // reference mode on a fresh skill
        write(&root.join(".driver/skills/docs/SKILL.md"), &skill_md("docs", "Docs."));
        let plan5 = plan_claude_placement(root, PlacementMode::Reference);
        assert!(plan5.iter().any(|a| matches!(a, PlacementAction::Link { skill, .. } if skill == "docs")));
    }
}
