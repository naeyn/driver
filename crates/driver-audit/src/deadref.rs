//! Dead references in guidelines, skills, checks and the manual guide: paths, links,
//! commands and script arguments that point at something the repository no longer
//! has.
//!
//! The false-positive rate matters more than recall: a reference is only reported
//! when it is clearly meant to exist and clearly does not.
//!
//! What is read:
//! * Markdown links and images (`[x](docs/a.md)`), reference definitions;
//! * code spans: a command when the first word is a runner (`cargo`, `npm`, `make`,
//!   `just`, an interpreter, `./script`), else a path when it has no spaces;
//! * prose words with a `/` and a file extension (`see docs/setup.md`);
//! * fenced blocks tagged as shell (`sh`, `bash`, `console`, `powershell`, `pwsh`,
//!   `ps1`, `cmd`, `bat`, `zsh`, …): command lines, prompts stripped; untagged fences
//!   only for lines starting with a known runner; other fences (code, output) never;
//! * scripts (checks, skill scripts): quoted string literals with a `/` and an
//!   extension, on lines that do not test for existence or create files.
//!
//! What is never reported:
//! * URLs, absolute paths, home paths, anything with wildcards, template or variable
//!   syntax (`* ? { } < > $ %`), ellipses, spaces;
//! * placeholders (`path/to/…`, `foo`, `bar`, `example`, `your-…`, `my-…`, single
//!   letters, ALLCAPS names) and build, dependency or VCS directories (`target`,
//!   `node_modules`, `dist`, `.git`, …);
//! * logs, temporary and backup files, `.env*` and `*.local.*` files (usually
//!   untracked);
//! * lines that talk about creating, generating, moving or removing files, examples
//!   (`e.g.`, `for example`, `such as`), optional or historic things (`if present`,
//!   `no longer`, `deprecated`, `formerly`, …);
//! * lines marked `driver:allow-missing` (the marker also covers the next line);
//! * bare file names without a directory (`README.md`) unless written `./README.md`
//!   or as a link;
//! * paths whose first directory exists neither at the repository root nor next to
//!   the document (unless written `./…` or as a link): they are probably not paths of
//!   this repository (`feature/x`, `origin/main`, `application/json`);
//! * commands run after a `cd` in the same block, or with `-C`, `--prefix`,
//!   `--filter`, `-f` and similar (they run elsewhere); runners whose definitions
//!   cannot be read completely (Makefiles with `include` or pattern rules,
//!   justfiles with `import`/`mod`, unparsable manifests).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use driver_proto::audit::{InstructionRef, ReferenceKind};

use crate::commands::{split_simple, words};
use crate::fsutil::{self, RepoIndex, SKIP_DIRS};
use crate::instructions::{DocFile, InstructionSet, CHECKS_CONFIG_PATH};
use crate::text;

/// Put this on a line (or the line before) to allow a missing reference there.
pub const ALLOW_MARKER: &str = "driver:allow-missing";

/// How a file is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextMode {
    /// Markdown.
    Prose,
    /// A script: only quoted string literals.
    Script,
}

/// A reference found in a text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mention {
    Path {
        text: String,
        line: u32,
        kind: ReferenceKind,
        /// Written `./x`, `../x` or as a link: certainly meant as a path.
        explicit: bool,
    },
    Command {
        text: String,
        line: u32,
        /// A `cd` earlier in the same block: the command runs elsewhere.
        relocated: bool,
    },
}

const SHELL_LANGS: &[&str] = &[
    "sh", "bash", "shell", "console", "shell-session", "shellsession", "terminal", "zsh",
    "powershell", "pwsh", "ps1", "ps", "posh", "cmd", "bat", "batch", "bat-script", "dos",
];
/// Fences whose non-prompt lines are output.
const PROMPT_ONLY_LANGS: &[&str] = &["console", "shell-session", "shellsession", "terminal"];
const RUNNERS: &[&str] = &["cargo", "npm", "pnpm", "yarn", "bun", "make", "just"];
const INTERPRETERS: &[&str] = &[
    "python", "python3", "py", "node", "bash", "sh", "zsh", "pwsh", "powershell", "deno",
    "tsx", "ts-node", "ruby", "perl",
];
const SCRIPT_EXTS: &[&str] = &[
    "sh", "ps1", "py", "js", "mjs", "cjs", "ts", "cmd", "bat", "rb", "pl",
];
const SKIP_EXTS: &[&str] = &[
    "log", "tmp", "temp", "bak", "orig", "swp", "swo", "rej", "pid", "sock", "cache",
];
const PLACEHOLDERS: &[&str] = &[
    "foo", "bar", "baz", "qux", "quux", "example", "xxx", "yyy", "zzz", "xyz", "abc", "file",
    "dir", "directory", "folder", "name", "something", "whatever", "placeholder", "myfile",
    "myproject", "project-name", "filename", "dirname", "some", "path",
];
/// Words that make a line about creating, moving, removing or hypothetical files.
const CONTEXT_WORDS: &[&str] = &[
    "create", "creates", "created", "creating", "generate", "generates", "generated",
    "generating", "rename", "renamed", "renames", "moved", "delete", "deleted", "deletes",
    "removed", "deprecated", "formerly", "previously", "optional", "optionally", "output",
    "outputs", "ignored", "gitignore", "gitignored", "untracked", "download", "downloads",
    "downloaded", "temporary", "writes", "written", "produce", "produces", "produced",
    "emit", "emits", "hypothetical", "placeholder", "new", "eg", "scaffold", "scaffolds",
];
const CONTEXT_PHRASES: &[&str] = &[
    "e.g.", "add a ", "add an ", "will be", "would be", "for example", "such as",
    "if present", "if it exists", "if exists", "when present", "instead of", "no longer",
    "used to", "not committed", "do not commit", "don't commit", "never commit",
    "does not exist", "doesn't exist", "is missing",
];
/// Script lines with these test for existence or write files.
const SCRIPT_SKIP: &[&str] = &[
    "test-path", "exists", "isfile", "is_file", "isdir", "is_dir", "mkdir", "new-item",
    "out-file", "set-content", "add-content", "write", "create", "touch", "copy", "move",
    "remove", "rm ", "del ", "rename", "-e ", "-f ", "-d ", ">", "tmp", "temp", "glob",
    "if [", "[[", "try", "unlink", "open(",
];

fn has_context_word(line: &str) -> bool {
    let l = line.to_lowercase();
    if CONTEXT_PHRASES.iter().any(|p| l.contains(p)) {
        return true;
    }
    l.split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .any(|w| CONTEXT_WORDS.contains(&w))
}

// ---------------------------------------------------------------------------
// extraction

/// Find references in a text (LF or CRLF).
pub fn extract_mentions(text: &str, mode: TextMode) -> Vec<Mention> {
    let lf = text.replace("\r\n", "\n");
    match mode {
        TextMode::Prose => prose_mentions(&lf),
        TextMode::Script => script_mentions(&lf),
    }
}

fn allowed_lines(lines: &[&str]) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    for (i, l) in lines.iter().enumerate() {
        if l.contains(ALLOW_MARKER) {
            out.insert(i);
            out.insert(i + 1);
        }
    }
    out
}

struct Fence {
    ch: char,
    len: usize,
    lang: String,
    relocated: bool,
}

fn fence_open(line: &str) -> Option<(char, usize, String)> {
    let t = line.trim_start();
    let ch = t.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let len = t.chars().take_while(|c| *c == ch).count();
    if len < 3 {
        return None;
    }
    let info = t[len..].trim();
    if ch == '`' && info.contains('`') {
        return None;
    }
    let lang = info
        .split(|c: char| c.is_whitespace() || c == ',' || c == '{' || c == '}')
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .trim_start_matches('.')
        .to_ascii_lowercase();
    Some((ch, len, lang))
}

fn fence_close(line: &str, f: &Fence) -> bool {
    let t = line.trim();
    t.len() >= f.len && t.chars().all(|c| c == f.ch)
}

/// Strip a shell prompt; `None` when the line has none.
fn strip_prompt(line: &str) -> Option<&str> {
    let t = line.trim_start();
    for p in ["$ ", "% ", "> ", "❯ ", "PS> "] {
        if let Some(r) = t.strip_prefix(p) {
            return Some(r);
        }
    }
    if t == "$" || t == "PS>" {
        return Some("");
    }
    // `PS C:\repo> cmd`
    if let Some(r) = t.strip_prefix("PS ") {
        if let Some(i) = r.find("> ") {
            return Some(&r[i + 2..]);
        }
    }
    // `C:\repo> cmd`
    let b = t.as_bytes();
    if b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
        if let Some(i) = t.find('>') {
            return Some(t[i + 1..].trim_start());
        }
    }
    None
}

fn first_word(cmd: &str) -> String {
    let ws = words(cmd);
    let mut i = 0;
    while i < ws.len() && is_env_assignment(&ws[i]) {
        i += 1;
    }
    ws.get(i)
        .map(|w| w.trim_start_matches('\u{1}').to_string())
        .unwrap_or_default()
}

fn program(w: &str) -> String {
    let b = w.rsplit(['/', '\\']).next().unwrap_or(w).to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat"] {
        if let Some(s) = b.strip_suffix(ext) {
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    b
}

fn ext_of(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() || ext.len() > 8 {
        return None;
    }
    if !ext.bytes().all(|b| b.is_ascii_alphanumeric()) || !ext.bytes().any(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

fn is_script_path_word(w: &str) -> bool {
    let w = w.trim_start_matches('\u{1}');
    (w.starts_with("./") || w.starts_with(".\\") || w.contains('/') || w.contains('\\'))
        && ext_of(w.rsplit(['/', '\\']).next().unwrap_or(w))
            .is_some_and(|e| SCRIPT_EXTS.contains(&e.as_str()))
}

/// Does a command line start with something whose references we can check?
fn is_checkable_command(cmd: &str) -> bool {
    let fw = first_word(cmd);
    let p = program(&fw);
    RUNNERS.contains(&p.as_str()) || INTERPRETERS.contains(&p.as_str()) || is_script_path_word(&fw)
}

fn has_cd(cmd: &str) -> bool {
    split_simple(cmd).iter().any(|s| {
        let p = program(&first_word(s));
        matches!(p.as_str(), "cd" | "pushd" | "set-location" | "sl" | "chdir")
    })
}

fn prose_mentions(text: &str) -> Vec<Mention> {
    let mut out = Vec::new();
    let skip_until = match text::split_front_matter(text) {
        Ok((Some(_), body)) => text::line_of(text, text.len() - body.len()) as usize - 1,
        _ => 0,
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let allowed = allowed_lines(&lines);
    let mut fence: Option<Fence> = None;
    let mut in_comment = false;
    let mut i = 0;
    while i < lines.len() {
        let idx = i;
        let raw = lines[i];
        i += 1;
        let line_no = (idx + 1) as u32;
        if idx < skip_until {
            continue;
        }
        if let Some(f) = &mut fence {
            if fence_close(raw, f) {
                fence = None;
                continue;
            }
            if allowed.contains(&idx) {
                continue;
            }
            let shell = SHELL_LANGS.contains(&f.lang.as_str());
            if !shell && !f.lang.is_empty() {
                continue;
            }
            // join continuation lines (`\`, PowerShell backtick, cmd `^`)
            let mut cmd = raw.trim_end().to_string();
            while (cmd.ends_with(" \\") || cmd.ends_with(" `") || cmd.ends_with(" ^"))
                && i < lines.len()
                && !fence_close(lines[i], f)
            {
                cmd.truncate(cmd.len() - 1);
                cmd.push_str(lines[i].trim());
                i += 1;
            }
            let prompt_only = PROMPT_ONLY_LANGS.contains(&f.lang.as_str());
            let cmd = match strip_prompt(&cmd) {
                Some(c) => c.to_string(),
                None if prompt_only => continue,
                None => cmd,
            };
            let t = cmd.trim();
            if t.is_empty()
                || t.starts_with('#')
                || t.starts_with("::")
                || t.to_ascii_lowercase().starts_with("rem ")
            {
                continue;
            }
            if !shell && !is_checkable_command(t) {
                continue;
            }
            if has_context_word(t) && !shell {
                continue;
            }
            let relocated = f.relocated;
            if has_cd(t) {
                f.relocated = true;
            }
            out.push(Mention::Command {
                text: t.to_string(),
                line: line_no,
                relocated,
            });
            continue;
        }
        if let Some((ch, len, lang)) = fence_open(raw) {
            fence = Some(Fence {
                ch,
                len,
                lang,
                relocated: false,
            });
            continue;
        }
        // HTML comments
        let mut line = String::new();
        let mut rest = raw;
        loop {
            if in_comment {
                match rest.find("-->") {
                    Some(e) => {
                        rest = &rest[e + 3..];
                        in_comment = false;
                    }
                    None => break,
                }
            } else {
                match rest.find("<!--") {
                    Some(s) => {
                        line.push_str(&rest[..s]);
                        line.push(' ');
                        rest = &rest[s + 4..];
                        in_comment = true;
                    }
                    None => {
                        line.push_str(rest);
                        break;
                    }
                }
            }
        }
        if allowed.contains(&idx) || line.trim().is_empty() || has_context_word(&line) {
            continue;
        }
        inline_mentions(&line, line_no, &mut out);
    }
    out
}

/// Code spans, links and path-like words of one Markdown line.
fn inline_mentions(line: &str, line_no: u32, out: &mut Vec<Mention>) {
    // reference definition `[id]: target`
    let t = line.trim_start();
    if t.starts_with('[') && !t.starts_with("[^") {
        if let Some(close) = t.find("]:") {
            let target = t[close + 2..].split_whitespace().next().unwrap_or("");
            push_link(target, line_no, out);
            return;
        }
    }
    // code spans out; the rest is prose
    let mut prose = String::with_capacity(line.len());
    let chars: Vec<char> = line.chars().collect();
    let mut k = 0;
    while k < chars.len() {
        if chars[k] == '`' {
            let run = chars[k..].iter().take_while(|c| **c == '`').count();
            // find a closing run of the same length
            let mut j = k + run;
            let mut found = None;
            while j < chars.len() {
                if chars[j] == '`' {
                    let r2 = chars[j..].iter().take_while(|c| **c == '`').count();
                    if r2 == run {
                        found = Some(j);
                        break;
                    }
                    j += r2;
                } else {
                    j += 1;
                }
            }
            if let Some(end) = found {
                let span: String = chars[k + run..end].iter().collect();
                code_span(span.trim(), line_no, out);
                prose.push(' ');
                k = end + run;
                continue;
            }
            prose.extend(&chars[k..k + run]);
            k += run;
            continue;
        }
        prose.push(chars[k]);
        k += 1;
    }
    // links and images: `](target)`
    let mut cleaned = String::with_capacity(prose.len());
    let mut rest = prose.as_str();
    while let Some(p) = rest.find("](") {
        cleaned.push_str(&rest[..p]);
        let after = &rest[p + 2..];
        let (target, consumed) = if let Some(a) = after.strip_prefix('<') {
            match a.find('>') {
                Some(e) => (&a[..e], e + 2),
                None => ("", 0),
            }
        } else {
            let end = after
                .find(|c: char| c == ')' || c.is_whitespace())
                .unwrap_or(after.len());
            (&after[..end], end)
        };
        push_link(target, line_no, out);
        let close = after[consumed..].find(')').map(|x| consumed + x + 1).unwrap_or(consumed);
        rest = &after[close..];
        cleaned.push(' ');
    }
    cleaned.push_str(rest);
    // autolinks `<https://…>` are URLs: dropped by the path filter
    for w in cleaned.split(|c: char| c.is_whitespace() || c == '|') {
        let w = w
            .trim_start_matches(['(', '[', '"', '\'', '*', '_', '<', '{'])
            .trim_end_matches([')', ']', '.', ',', ';', ':', '!', '?', '"', '\'', '*', '_', '>', '}']);
        if !w.contains('/') && !w.contains('\\') {
            continue;
        }
        let last = w.rsplit(['/', '\\']).next().unwrap_or(w);
        if ext_of(last).is_none() {
            continue;
        }
        out.push(Mention::Path {
            text: w.to_string(),
            line: line_no,
            kind: ReferenceKind::Path,
            explicit: w.starts_with("./") || w.starts_with("../"),
        });
    }
}

fn push_link(target: &str, line_no: u32, out: &mut Vec<Mention>) {
    let t = target.trim();
    if t.is_empty() || t.starts_with('#') || has_scheme(t) {
        return;
    }
    let t = t.split(['#', '?']).next().unwrap_or("");
    if t.is_empty() {
        return;
    }
    let t = t.replace("%20", " ");
    out.push(Mention::Path {
        text: t,
        line: line_no,
        kind: ReferenceKind::Link,
        explicit: true,
    });
}

fn has_scheme(t: &str) -> bool {
    match t.find(':') {
        Some(i) if i > 0 => {
            let s = &t[..i];
            s.as_bytes()[0].is_ascii_alphabetic()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'.' || b == b'-')
        }
        _ => false,
    }
}

fn code_span(span: &str, line_no: u32, out: &mut Vec<Mention>) {
    if span.is_empty() {
        return;
    }
    let cmd = strip_prompt(span).unwrap_or(span).trim();
    if cmd.contains(char::is_whitespace) {
        if is_checkable_command(cmd) {
            out.push(Mention::Command {
                text: cmd.to_string(),
                line: line_no,
                relocated: false,
            });
        }
        return;
    }
    if is_script_path_word(cmd) && (cmd.starts_with("./") || cmd.starts_with(".\\")) {
        // `./scripts/build.sh` alone: a script to run, i.e. a path
    }
    out.push(Mention::Path {
        text: cmd.to_string(),
        line: line_no,
        kind: ReferenceKind::Path,
        explicit: cmd.starts_with("./") || cmd.starts_with("../") || cmd.starts_with(".\\"),
    });
}

fn script_mentions(text: &str) -> Vec<Mention> {
    let mut out = Vec::new();
    let lines: Vec<&str> = text.split('\n').collect();
    let allowed = allowed_lines(&lines);
    for (idx, raw) in lines.iter().enumerate() {
        if allowed.contains(&idx) {
            continue;
        }
        let t = raw.trim();
        let lower = t.to_ascii_lowercase();
        if t.is_empty()
            || t.starts_with('#')
            || t.starts_with("//")
            || t.starts_with("::")
            || lower.starts_with("rem ")
            || SCRIPT_SKIP.iter().any(|s| lower.contains(s))
            || has_context_word(t)
        {
            continue;
        }
        let chars: Vec<char> = t.chars().collect();
        let mut k = 0;
        while k < chars.len() {
            let q = chars[k];
            if q != '"' && q != '\'' {
                k += 1;
                continue;
            }
            let Some(len) = chars[k + 1..].iter().position(|c| *c == q) else { break };
            let lit: String = chars[k + 1..k + 1 + len].iter().collect();
            k += len + 2;
            if !(lit.contains('/') || lit.contains('\\'))
                || lit.contains(['$', '{', '%', '*', '?', ' '])
            {
                continue; // interpolated, globs, messages
            }
            let last = lit.rsplit(['/', '\\']).next().unwrap_or(&lit);
            if ext_of(last).is_none() {
                continue;
            }
            out.push(Mention::Path {
                explicit: lit.starts_with("./") || lit.starts_with(".\\"),
                text: lit,
                line: (idx + 1) as u32,
                kind: ReferenceKind::Script,
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// path cleaning and resolution

/// A cleaned path reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanPath {
    /// `/` separators, `./` and trailing `/` removed, `..` kept.
    pub path: String,
    pub explicit: bool,
    /// Written with a trailing `/`.
    pub dir: bool,
}

fn is_placeholder(comp: &str) -> bool {
    let lower = comp.to_ascii_lowercase();
    let stem = lower.split('.').next().unwrap_or("");
    if stem.chars().count() <= 1 && comp != ".." {
        return true;
    }
    if PLACEHOLDERS.contains(&stem) {
        return true;
    }
    if ["your-", "your_", "my-", "my_", "some-", "some_", "<"]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        return true;
    }
    // NAME, PROJECT_ROOT
    !comp.contains('.')
        && comp.len() >= 2
        && comp.bytes().all(|b| b.is_ascii_uppercase() || b == b'_' || b.is_ascii_digit())
        && comp.bytes().any(|b| b.is_ascii_uppercase())
}

/// Clean a path reference; `None` when it is not something to check.
pub fn clean_path(raw: &str) -> Option<CleanPath> {
    let mut t = raw.trim().trim_matches(['<', '>']).replace('\\', "/");
    if t.is_empty() || t.contains("://") || t.starts_with("www.") || has_scheme(&t) {
        return None;
    }
    if t.starts_with('/') || t.starts_with('~') {
        return None;
    }
    if t.contains("...") || t.contains('…') {
        return None;
    }
    const BAD: &[char] = &[
        '*', '?', '[', ']', '{', '}', '<', '>', '$', '%', '|', '^', '"', '\'', '`', '=', ',',
        '@', '!', ';', '(', ')', '&', '+', '#',
    ];
    // `#L42` anchors and `:42` line suffixes
    if let Some(i) = t.find("#L") {
        t.truncate(i);
    }
    while let Some((head, tail)) = t.rsplit_once(':') {
        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            t = head.to_string();
        } else {
            break;
        }
    }
    if t.contains(BAD) || t.contains(char::is_whitespace) || t.contains(':') {
        return None;
    }
    let explicit = t.starts_with("./") || t.starts_with("../");
    let dir = t.ends_with('/');
    let parts: Vec<&str> = t
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.is_empty() {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    if lower.contains("path/to") {
        return None;
    }
    for p in &parts {
        if *p == ".." {
            continue;
        }
        if SKIP_DIRS.contains(p) || p.starts_with("target-") || is_placeholder(p) {
            return None;
        }
    }
    let last = parts[parts.len() - 1];
    let ll = last.to_ascii_lowercase();
    if ll.starts_with(".env") || ll.contains(".local.") || ll.ends_with(".local") {
        return None;
    }
    if let Some(e) = ext_of(last) {
        if SKIP_EXTS.contains(&e.as_str()) {
            return None;
        }
    }
    Some(CleanPath {
        path: parts.join("/"),
        explicit,
        dir,
    })
}

/// How a path reference resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
    Exists(String),
    /// Missing, and clearly meant to exist.
    Missing {
        /// Repository-relative path tried (root-relative unless `./`, `../` or a link).
        tried: String,
        /// Only the capitalisation differs (works on Windows, not elsewhere).
        case_variant: Option<String>,
    },
    /// Missing, but not clearly a path of this repository.
    Unknown,
}

fn join_rel(base: &str, p: &str) -> Option<String> {
    if base.is_empty() {
        fsutil::normalize_rel(p)
    } else {
        fsutil::normalize_rel(&format!("{base}/{p}"))
    }
}

/// Resolve a cleaned path against the repository: relative to the document's
/// folder, then to the repository root. Links and `./` paths resolve relative to
/// the document only.
pub fn resolve(repo: &RepoIndex, base_dir: &str, p: &CleanPath, link: bool) -> Resolution {
    let mut cands: Vec<String> = Vec::new();
    if let Some(c) = join_rel(base_dir, &p.path) {
        cands.push(c);
    }
    if !(p.explicit || link) || base_dir.is_empty() {
        if let Some(c) = fsutil::normalize_rel(&p.path) {
            if !cands.contains(&c) {
                cands.push(c);
            }
        }
    }
    // a link from a Markdown file may also be root-relative in practice
    if link && !p.explicit {
        if let Some(c) = fsutil::normalize_rel(&p.path) {
            if !cands.contains(&c) {
                cands.push(c);
            }
        }
    }
    cands.retain(|c| !c.is_empty());
    if cands.is_empty() {
        return Resolution::Unknown; // climbs out of the repository
    }
    for c in &cands {
        if repo.exists(c) {
            return Resolution::Exists(c.clone());
        }
    }
    let first = p.path.split('/').next().unwrap_or("");
    let anchored = p.explicit
        || link
        || (first != ".."
            && p.path.contains('/')
            && (repo.has_dir(first) || join_rel(base_dir, first).is_some_and(|d| repo.has_dir(&d))));
    if !anchored {
        return Resolution::Unknown;
    }
    let case_variant = cands
        .iter()
        .find_map(|c| repo.case_variant(c).map(str::to_string));
    let tried = if p.explicit || link {
        cands[0].clone()
    } else {
        cands.last().cloned().unwrap_or_default()
    };
    Resolution::Missing {
        tried,
        case_variant,
    }
}

/// A likely new location: same file name elsewhere (at most three candidates; the
/// one sharing the longest directory prefix wins).
pub fn suggest(repo: &RepoIndex, missing: &str) -> Option<String> {
    let name = missing.rsplit('/').next()?;
    ext_of(name)?;
    let found = repo.files_named(name);
    if found.is_empty() || found.len() > 3 {
        return None;
    }
    let score = |f: &str| {
        f.split('/')
            .zip(missing.split('/'))
            .take_while(|(a, b)| a == b)
            .count()
    };
    found
        .iter()
        .max_by(|a, b| score(a).cmp(&score(b)).then_with(|| b.cmp(a)))
        .cloned()
}

// ---------------------------------------------------------------------------
// repository facts for commands

/// What runners can run in this repository. `None`: unknown, nothing is reported.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepoFacts {
    /// Workspace packages plus every package in `Cargo.lock`.
    pub cargo_packages: Option<BTreeSet<String>>,
    pub cargo_bins: Option<BTreeSet<String>>,
    /// Scripts of every `package.json` (outside `node_modules`).
    pub npm_scripts: Option<BTreeSet<String>>,
    /// Targets of the root Makefile.
    pub make_targets: Option<BTreeSet<String>>,
    /// Recipes and aliases of the root justfile.
    pub just_recipes: Option<BTreeSet<String>>,
}

const MAX_MANIFESTS: usize = 500;

fn cargo_norm(s: &str) -> String {
    s.replace('_', "-").to_ascii_lowercase()
}

impl RepoFacts {
    /// Read manifests under `root` (files listed by `repo`).
    pub fn scan(root: &Path, repo: &RepoIndex) -> RepoFacts {
        let read = |rel: &str| std::fs::read_to_string(fsutil::join_parts(root, &rel.split('/').map(str::to_string).collect::<Vec<_>>())).ok();
        RepoFacts::from_reader(repo, read)
    }

    /// Like [`RepoFacts::scan`] with a custom reader (tests, other storage).
    pub fn from_reader<F: Fn(&str) -> Option<String>>(repo: &RepoIndex, read: F) -> RepoFacts {
        let mut f = RepoFacts::default();
        // cargo
        let manifests: Vec<String> = repo.files_named("Cargo.toml").iter().take(MAX_MANIFESTS).cloned().collect();
        if !manifests.is_empty() {
            let mut packages = BTreeSet::new();
            let mut bins = BTreeSet::new();
            let mut ok = true;
            for m in &manifests {
                let Some(t) = read(m) else {
                    ok = false;
                    continue;
                };
                let Ok(v) = t.parse::<toml::Table>() else {
                    ok = false;
                    continue;
                };
                let dir = m.strip_suffix("Cargo.toml").unwrap_or("").trim_end_matches('/');
                let pre = if dir.is_empty() { String::new() } else { format!("{dir}/") };
                if let Some(name) = v
                    .get("package")
                    .and_then(|p| p.get("name"))
                    .and_then(|n| n.as_str())
                {
                    packages.insert(cargo_norm(name));
                    if repo.has_file(&format!("{pre}src/main.rs")) {
                        bins.insert(cargo_norm(name));
                    }
                }
                if let Some(arr) = v.get("bin").and_then(|b| b.as_array()) {
                    for b in arr {
                        if let Some(n) = b.get("name").and_then(|n| n.as_str()) {
                            bins.insert(cargo_norm(n));
                        }
                    }
                }
                let bin_dir = format!("{pre}src/bin/");
                for file in repo.files() {
                    if let Some(rest) = file.strip_prefix(&bin_dir) {
                        if let Some(stem) = rest.strip_suffix(".rs") {
                            if !stem.contains('/') {
                                bins.insert(cargo_norm(stem));
                            }
                        } else if let Some(d) = rest.strip_suffix("/main.rs") {
                            if !d.contains('/') {
                                bins.insert(cargo_norm(d));
                            }
                        }
                    }
                }
            }
            if let Some(lock) = read("Cargo.lock") {
                for l in lock.lines() {
                    if let Some(n) = l.strip_prefix("name = \"") {
                        packages.insert(cargo_norm(n.trim_end_matches('"')));
                    }
                }
            }
            if ok {
                f.cargo_packages = Some(packages);
                f.cargo_bins = Some(bins);
            }
        }
        // npm
        let pkgs: Vec<String> = repo.files_named("package.json").iter().take(MAX_MANIFESTS).cloned().collect();
        if !pkgs.is_empty() {
            let mut scripts = BTreeSet::new();
            let mut ok = true;
            for p in &pkgs {
                match read(p).and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) {
                    Some(v) => {
                        if let Some(o) = v.get("scripts").and_then(|s| s.as_object()) {
                            scripts.extend(o.keys().cloned());
                        }
                    }
                    None => ok = false,
                }
            }
            if ok {
                f.npm_scripts = Some(scripts);
            }
        }
        // make
        for name in ["GNUmakefile", "makefile", "Makefile"] {
            if repo.has_file(name) {
                f.make_targets = read(name).and_then(|t| parse_make_targets(&t));
                break;
            }
        }
        for name in ["justfile", "Justfile", ".justfile", "JUSTFILE"] {
            if repo.has_file(name) {
                f.just_recipes = read(name).and_then(|t| parse_just_recipes(&t));
                break;
            }
        }
        f
    }
}

/// Explicit targets of a Makefile; `None` when they cannot be known (includes,
/// pattern rules, computed targets).
pub fn parse_make_targets(text: &str) -> Option<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for line in text.lines() {
        if line.starts_with('\t') || line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let l = line.trim_end();
        let first = l.split_whitespace().next().unwrap_or("");
        if matches!(first, "include" | "-include" | "sinclude") {
            return None;
        }
        let Some(i) = l.find(':') else { continue };
        let head = &l[..i];
        let after = &l[i + 1..];
        if after.starts_with('=') || head.contains('=') {
            continue;
        }
        if head.contains('%') || head.contains('$') {
            return None;
        }
        if line.starts_with(' ') {
            continue;
        }
        for t in head.split_whitespace() {
            out.insert(t.to_string());
        }
    }
    Some(out)
}

/// Recipes and aliases of a justfile; `None` with `import` or `mod`.
pub fn parse_just_recipes(text: &str) -> Option<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for line in text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') || l.starts_with('[') {
            continue;
        }
        let first = l.split_whitespace().next().unwrap_or("");
        if matches!(first, "import" | "import?" | "mod" | "mod?") {
            return None;
        }
        if first == "alias" {
            if let Some(n) = l.split_whitespace().nth(1) {
                out.insert(n.to_string());
            }
            continue;
        }
        if matches!(first, "set" | "export") || l.contains(":=") {
            continue;
        }
        if let Some(i) = l.find(':') {
            let head = l[..i].trim();
            if let Some(name) = head.split_whitespace().next() {
                let name = name.trim_start_matches('@');
                if !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    out.insert(name.to_string());
                }
            }
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// command checks

fn is_env_assignment(w: &str) -> bool {
    match w.split_once('=') {
        Some((k, _)) => {
            !k.is_empty()
                && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !k.as_bytes()[0].is_ascii_digit()
        }
        None => false,
    }
}

/// A problem with one command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandProblem {
    pub reference: String,
    pub kind: ReferenceKind,
    pub reason: String,
    pub suggestion: Option<String>,
}

const CARGO_SUBS: &[&str] = &[
    "build", "b", "test", "t", "run", "r", "check", "c", "clippy", "bench", "nextest", "rustc",
];
const ELSEWHERE_FLAGS: &[&str] = &[
    "-C", "--prefix", "--cwd", "--dir", "--filter", "-F", "--workspace", "-w", "--workspaces",
    "-ws", "-r", "--recursive", "-f", "--file", "--makefile", "--directory", "--justfile",
    "-d", "--working-directory", "--manifest-path", "--global", "-g",
];

fn plain(w: &str) -> &str {
    w.trim_start_matches('\u{1}')
}

fn value_ok(v: &str) -> bool {
    !v.is_empty()
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b':')
}

/// Check one command line (all its simple commands).
pub fn check_command(
    line: &str,
    relocated: bool,
    facts: &RepoFacts,
    repo: &RepoIndex,
    base_dir: &str,
) -> Vec<CommandProblem> {
    let mut out = Vec::new();
    let mut relocated = relocated;
    for simple in split_simple(line) {
        let ws = words(&simple);
        let mut i = 0;
        while i < ws.len()
            && (is_env_assignment(&ws[i])
                || matches!(ws[i].as_str(), "sudo" | "time" | "nohup" | "command" | "exec" | "call" | "&"))
        {
            i += 1;
        }
        let Some(pw) = ws.get(i) else { continue };
        let prog = program(plain(pw));
        let args: Vec<&str> = ws[i + 1..].iter().map(String::as_str).collect();
        let reference = text::clip(&simple, 160);
        if matches!(prog.as_str(), "cd" | "pushd" | "set-location" | "sl" | "chdir") {
            relocated = true;
            continue;
        }
        let elsewhere = args.iter().any(|a| {
            let n = plain(a).split('=').next().unwrap_or("");
            ELSEWHERE_FLAGS.contains(&n)
        });
        match prog.as_str() {
            "cargo" => {
                if elsewhere {
                    continue;
                }
                let sub = args
                    .iter()
                    .map(|a| plain(a))
                    .find(|a| !a.starts_with('-') && !a.starts_with('+'));
                if !sub.is_some_and(|s| CARGO_SUBS.contains(&s)) {
                    continue;
                }
                let mut k = 0;
                while k < args.len() {
                    let a = plain(args[k]);
                    k += 1;
                    if a == "--" {
                        break;
                    }
                    let (flag, val) = if let Some(v) = a.strip_prefix("--package=") {
                        ("p", Some(v.to_string()))
                    } else if let Some(v) = a.strip_prefix("--bin=") {
                        ("bin", Some(v.to_string()))
                    } else if a == "-p" || a == "--package" {
                        ("p", args.get(k).map(|v| plain(v).to_string()))
                    } else if a == "--bin" {
                        ("bin", args.get(k).map(|v| plain(v).to_string()))
                    } else if a.len() > 2 && a.starts_with("-p") && !a.starts_with("--") {
                        ("p", Some(a[2..].to_string()))
                    } else {
                        continue;
                    };
                    let Some(v) = val else { continue };
                    if !value_ok(&v) || v.contains(':') {
                        continue;
                    }
                    let (set, what) = if flag == "p" {
                        (&facts.cargo_packages, "Cargo package")
                    } else {
                        (&facts.cargo_bins, "Cargo binary")
                    };
                    if let Some(set) = set {
                        if !set.contains(&cargo_norm(&v)) {
                            out.push(CommandProblem {
                                reference: reference.clone(),
                                kind: ReferenceKind::Command,
                                reason: format!("no {what} named `{v}`"),
                                suggestion: None,
                            });
                        }
                    }
                }
            }
            "npm" | "pnpm" | "yarn" | "bun" => {
                if relocated || elsewhere {
                    continue;
                }
                let pos: Vec<&str> = args
                    .iter()
                    .map(|a| plain(a))
                    .filter(|a| !a.starts_with('-'))
                    .collect();
                if !matches!(pos.first(), Some(&"run") | Some(&"run-script")) {
                    continue;
                }
                let Some(script) = pos.get(1) else { continue };
                if !value_ok(script) {
                    continue;
                }
                if prog == "bun" && script.contains('.') {
                    continue; // `bun run file.ts`
                }
                if let Some(set) = &facts.npm_scripts {
                    if !set.contains(*script) {
                        out.push(CommandProblem {
                            reference: reference.clone(),
                            kind: ReferenceKind::Command,
                            reason: format!("no package.json script named `{script}`"),
                            suggestion: None,
                        });
                    }
                }
            }
            "make" | "gmake" | "mingw32-make" => {
                if relocated || elsewhere {
                    continue;
                }
                let Some(set) = &facts.make_targets else { continue };
                let mut skip_next = false;
                for a in &args {
                    let a = plain(a);
                    if skip_next {
                        skip_next = false;
                        continue;
                    }
                    if matches!(a, "-j" | "-l" | "-o" | "-W" | "-I") {
                        skip_next = true;
                        continue;
                    }
                    if a.starts_with('-') || a.contains('=') || a.bytes().all(|b| b.is_ascii_digit()) {
                        continue;
                    }
                    if !value_ok(a) {
                        continue;
                    }
                    if !set.contains(a) {
                        out.push(CommandProblem {
                            reference: reference.clone(),
                            kind: ReferenceKind::Command,
                            reason: format!("the Makefile has no target `{a}`"),
                            suggestion: None,
                        });
                    }
                }
            }
            "just" => {
                if relocated || elsewhere {
                    continue;
                }
                let Some(set) = &facts.just_recipes else { continue };
                let Some(first) = args.first().map(|a| plain(a)) else { continue };
                if first.starts_with('-') || first.contains("::") || !value_ok(first) {
                    continue;
                }
                if !set.contains(first) {
                    out.push(CommandProblem {
                        reference: reference.clone(),
                        kind: ReferenceKind::Command,
                        reason: format!("the justfile has no recipe `{first}`"),
                        suggestion: None,
                    });
                }
            }
            p if INTERPRETERS.contains(&p) => {
                if relocated {
                    continue;
                }
                let ps = p == "pwsh" || p == "powershell";
                let mut script: Option<&str> = None;
                let mut k = 0;
                while k < args.len() {
                    let raw = args[k];
                    let a = plain(raw);
                    k += 1;
                    let la = a.to_ascii_lowercase();
                    if ps && (la == "-file" || la == "-f") {
                        script = args.get(k).map(|v| plain(v));
                        break;
                    }
                    if matches!(la.as_str(), "-c" | "-m" | "-e" | "-p" | "--eval" | "--print" | "-command" | "-encodedcommand" | "-ec") {
                        break;
                    }
                    if a.starts_with('-') {
                        continue;
                    }
                    script = Some(a);
                    break;
                }
                if let Some(s) = script {
                    check_script_path(s, repo, base_dir, &mut out);
                }
            }
            _ => {
                if relocated {
                    continue;
                }
                let w = plain(pw);
                if is_script_path_word(w) {
                    check_script_path(w, repo, base_dir, &mut out);
                }
            }
        }
    }
    out
}

fn check_script_path(s: &str, repo: &RepoIndex, base_dir: &str, out: &mut Vec<CommandProblem>) {
    if !(s.contains('/') || s.contains('\\')) {
        return; // bare names are not checked
    }
    let last = s.rsplit(['/', '\\']).next().unwrap_or(s);
    if ext_of(last).is_none() {
        return;
    }
    let Some(cp) = clean_path(s) else { return };
    // commands run from the repository root unless `./` says "next to me"
    let base = if cp.explicit { "" } else { base_dir };
    if let Resolution::Missing { tried, case_variant } = resolve(repo, base, &cp, false) {
        let suggestion = case_variant.clone().or_else(|| suggest(repo, &tried));
        out.push(CommandProblem {
            reference: cp.path.clone(),
            kind: ReferenceKind::Script,
            reason: match case_variant {
                Some(v) => format!("only `{v}` exists (different capitalisation)"),
                None => format!("script `{tried}` not found"),
            },
            suggestion,
        });
    }
}

// ---------------------------------------------------------------------------
// the scan

/// A dead reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeadRef {
    /// The instruction the file belongs to.
    pub owner: InstructionRef,
    /// File naming the reference (repository-relative).
    pub file: String,
    pub line: u32,
    pub reference: String,
    pub kind: ReferenceKind,
    pub reason: String,
    pub suggestion: Option<String>,
}

impl DeadRef {
    /// Stable id: file and reference (not the line, so edits above do not change it).
    pub fn id(&self) -> String {
        text::short_id(&["dead", &self.file, &self.reference])
    }
}

/// Dead references of one file.
pub fn dead_refs_in(
    owner: &InstructionRef,
    file: &DocFile,
    repo: &RepoIndex,
    facts: &RepoFacts,
) -> Vec<DeadRef> {
    let mut out: Vec<DeadRef> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for m in extract_mentions(&file.text, file.mode) {
        match m {
            Mention::Path {
                text,
                line,
                kind,
                explicit,
            } => {
                let Some(mut cp) = clean_path(&text) else { continue };
                cp.explicit |= explicit;
                let link = kind == ReferenceKind::Link;
                // scripts run from the workspace root
                let base = if kind == ReferenceKind::Script && !cp.explicit {
                    ""
                } else {
                    file.base_dir.as_str()
                };
                if let Resolution::Missing { tried, case_variant } = resolve(repo, base, &cp, link) {
                    if !seen.insert(cp.path.clone()) {
                        continue;
                    }
                    let suggestion = case_variant.clone().or_else(|| suggest(repo, &tried));
                    out.push(DeadRef {
                        owner: owner.clone(),
                        file: file.path.clone(),
                        line,
                        reference: text.clone(),
                        kind,
                        reason: match case_variant {
                            Some(v) => format!("only `{v}` exists (different capitalisation)"),
                            None if cp.dir => format!("directory `{tried}` not found"),
                            None => format!("`{tried}` not found"),
                        },
                        suggestion,
                    });
                }
            }
            Mention::Command {
                text,
                line,
                relocated,
            } => {
                for p in check_command(&text, relocated, facts, repo, &file.base_dir) {
                    if !seen.insert(p.reference.clone()) {
                        continue;
                    }
                    out.push(DeadRef {
                        owner: owner.clone(),
                        file: file.path.clone(),
                        line,
                        reference: p.reference,
                        kind: p.kind,
                        reason: p.reason,
                        suggestion: p.suggestion,
                    });
                }
            }
        }
    }
    out
}

/// Dead references in every instruction file, plus `checks.toml` entries whose file
/// is gone. Sorted by file and line.
pub fn find_dead_references(set: &InstructionSet, repo: &RepoIndex, facts: &RepoFacts) -> Vec<DeadRef> {
    let mut out = Vec::new();
    for d in &set.docs {
        let owner = d.reference();
        for f in &d.files {
            out.extend(dead_refs_in(&owner, f, repo, facts));
        }
    }
    if let Some(t) = &set.checks_toml {
        let cfg = crate::checks::parse_checks_toml(t);
        let present: BTreeMap<&str, ()> = set
            .docs
            .iter()
            .filter(|d| d.kind == driver_proto::audit::InstructionKind::Check)
            .map(|d| (d.name.as_str(), ()))
            .collect();
        for e in &cfg.entries {
            if present.contains_key(e.file.as_str()) {
                continue;
            }
            let needle = format!("\"{}\"", e.file);
            let line = t
                .find(&needle)
                .map(|o| text::line_of(t, o))
                .unwrap_or(1);
            out.push(DeadRef {
                owner: InstructionRef {
                    kind: driver_proto::audit::InstructionKind::Check,
                    name: e.file.clone(),
                },
                file: CHECKS_CONFIG_PATH.to_string(),
                line,
                reference: e.file.clone(),
                kind: ReferenceKind::Path,
                reason: format!("checks.toml lists `{}`, which is not in .driver/checks/", e.file),
                suggestion: None,
            });
        }
    }
    out.sort_by(|a, b| a.file.cmp(&b.file).then(a.line.cmp(&b.line)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> RepoIndex {
        RepoIndex::from_files([
            "Cargo.toml",
            "Cargo.lock",
            "package.json",
            "Makefile",
            "README.md",
            "crates/driver-core/Cargo.toml",
            "crates/driver-core/src/main.rs",
            "crates/driver-core/src/rpc.rs",
            "crates/driver-proto/Cargo.toml",
            "crates/driver-proto/src/lib.rs",
            "docs/ARCHITECTURE.md",
            "docs/errors.md",
            "scripts/check.ps1",
            "config/default.toml",
            "src/Widget.tsx",
            "src/new_module.rs",
            ".driver/guidelines/rust.md",
            ".driver/skills/release/SKILL.md",
            ".driver/skills/release/scripts/bump.py",
            "web/package.json",
        ])
    }

    fn facts() -> RepoFacts {
        let files: BTreeMap<&str, &str> = [
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            ("crates/driver-core/Cargo.toml", "[package]\nname = \"driver-core\"\n\n[[bin]]\nname = \"driver\"\npath = \"src/main.rs\"\n"),
            ("crates/driver-proto/Cargo.toml", "[package]\nname = \"driver_proto\"\n"),
            ("Cargo.lock", "[[package]]\nname = \"serde\"\nversion = \"1\"\n"),
            ("package.json", "{\"scripts\": {\"build\": \"vite build\", \"test:unit\": \"vitest\"}}"),
            ("web/package.json", "{\"scripts\": {\"dev\": \"vite\"}}"),
            ("Makefile", ".PHONY: lint test\nlint:\n\tcargo clippy\ntest: lint\n\tcargo test\nVERSION := 1\n"),
        ]
        .into_iter()
        .collect();
        RepoFacts::from_reader(&repo(), |p| files.get(p).map(|s| s.to_string()))
    }

    fn dead(text: &str) -> Vec<DeadRef> {
        let owner = InstructionRef {
            kind: driver_proto::audit::InstructionKind::Guideline,
            name: "rust".into(),
        };
        let f = DocFile {
            path: ".driver/guidelines/rust.md".into(),
            base_dir: ".driver/guidelines".into(),
            text: text.into(),
            mode: TextMode::Prose,
        };
        dead_refs_in(&owner, &f, &repo(), &facts())
    }

    fn refs(text: &str) -> Vec<String> {
        dead(text).into_iter().map(|d| d.reference).collect()
    }

    #[test]
    fn facts_are_read() {
        let f = facts();
        let p = f.cargo_packages.unwrap();
        assert!(p.contains("driver-core") && p.contains("driver-proto") && p.contains("serde"));
        assert!(f.cargo_bins.unwrap().contains("driver"));
        let s = f.npm_scripts.unwrap();
        assert!(s.contains("build") && s.contains("dev") && s.contains("test:unit"));
        let m = f.make_targets.unwrap();
        assert!(m.contains("lint") && m.contains("test") && !m.contains("VERSION"));
        assert_eq!(parse_make_targets("include x.mk\nall:\n"), None);
        assert_eq!(parse_make_targets("%.o: %.c\n\tcc\n"), None);
        let j = parse_just_recipes("set shell := [\"pwsh\"]\nalias t := test\n\n# Run tests\ntest *args:\n  cargo test\n@lint:\n  cargo clippy\nbuild target='x': lint\n").unwrap();
        assert_eq!(j.into_iter().collect::<Vec<_>>(), ["build", "lint", "t", "test"]);
        assert_eq!(parse_just_recipes("import 'x.just'\n"), None);
    }

    #[test]
    fn realistic_guideline_has_few_findings() {
        let text = r#"---
title: Rust conventions
applies_to: ["crates/**/*.rs"]
---
# Rust conventions

- Run `cargo test -p driver-core` before handing back; `cargo test -p driver_proto` too.
- Errors go through `thiserror`; see [the error guide](../../docs/errors.md) and [setup](docs/setup.md).
- Keep protocol types in `crates/driver-proto/src/` and never in `crates/driver-core/src/rpc.rs`.
- Generated files such as `src/generated/schema.rs` are created by `build.rs`.
- Logs are written to `logs/driver.log`.
- Use placeholders like `path/to/file.rs` or `foo/bar.rs` in examples.
- For example, `src/other_module.rs` would hold a new module.
- The old `crates/driver-legacy/` crate was removed.
- Config lives in `config/settings.toml`.
- See https://example.com/docs/x.md and <https://github.com/a/b/blob/main/c.rs>.
- Branches are named `feature/short-name`; the remote is `origin/main`.
- Content types: `application/json`, `text/plain`.
- User config: `$HOME/.config/x.toml`, `~/.claude/settings.json`, `C:\Users\me\x.txt`.
- Globs: `src/*.rs`, `src/{a,b}.rs`, `crates/**`.
- Enable `serde/derive`; never commit `.env.local` or `config/secrets.local.json`.
- The file `scripts/gone.ps1` no longer exists.
- Line refs like `crates/driver-core/src/main.rs:42` are fine, and so is crates/driver-core/src/rpc.rs.
- Missing on purpose: `docs/planned.md` <!-- driver:allow-missing -->
<!-- an old note about `docs/old.md` -->
- The widget is in `src/widget.tsx`.
- `README.md` and `MISSING.md` are bare names.
- Version 1.2.3 and ratio 1/2.5 and and/or.
- ![diagram](docs/img/arch.png "Architecture")
- Prose path docs/ARCHITECTURE.md exists, prose path docs/missing.md does not.

```bash
cargo test -p driver-core
cargo test -p driver-gone
cargo build --bin driver
npm run build
npm run nonexistent
make lint
make deploy
./scripts/check.ps1
pwsh -NoProfile -File scripts/missing.ps1
cd web && npm run dev
npm run also-not-checked-after-cd
```

```console
$ cargo run -p ghost-in-console
Compiling src/output.rs
error: something in crates/x/y.rs
```

```rust
let p = "src/not_real.rs";
```

```
cargo build -p ghost-crate
some output line src/output2.rs
```
"#;
        let mut got = refs(text);
        got.sort();
        let mut want = vec![
            "docs/setup.md",
            "config/settings.toml",
            "src/widget.tsx",
            "docs/img/arch.png",
            "docs/missing.md",
            "cargo test -p driver-gone",
            "npm run nonexistent",
            "make deploy",
            "scripts/missing.ps1",
            "cargo run -p ghost-in-console",
            "cargo build -p ghost-crate",
        ];
        want.sort();
        assert_eq!(got, want, "{:#?}", dead(text));
        let d = dead(text);
        let widget = d.iter().find(|x| x.reference == "src/widget.tsx").unwrap();
        assert_eq!(widget.suggestion.as_deref(), Some("src/Widget.tsx"));
        let cfg = d.iter().find(|x| x.reference == "config/settings.toml").unwrap();
        assert_eq!(cfg.line, 15);
        assert_eq!(cfg.kind, ReferenceKind::Path);
        let link = d.iter().find(|x| x.reference == "docs/setup.md").unwrap();
        assert_eq!(link.kind, ReferenceKind::Link);
    }

    #[test]
    fn prose_without_references_is_quiet() {
        let text = "# Working style\n\nKeep functions small. Prefer composition over inheritance.\n\
            Write tests first when fixing a bug (red/green). Use the read/write lock carefully.\n\
            Answer in English or German. The client/server split is described in the README.\n\
            Numbers like 3/4 or 50/50 are not paths. TCP/IP, I/O, CI/CD, UTF-8.\n";
        assert!(refs(text).is_empty(), "{:?}", dead(text));
    }

    #[test]
    fn skill_relative_references() {
        let owner = InstructionRef {
            kind: driver_proto::audit::InstructionKind::Skill,
            name: "release".into(),
        };
        let f = DocFile {
            path: ".driver/skills/release/SKILL.md".into(),
            base_dir: ".driver/skills/release".into(),
            text: "---\nname: release\ndescription: Cut a release\n---\nRun `python scripts/bump.py` then see [notes](./NOTES.md) and `scripts/missing.py`.\n".into(),
            mode: TextMode::Prose,
        };
        let d = dead_refs_in(&owner, &f, &repo(), &facts());
        let mut r: Vec<_> = d.iter().map(|x| x.reference.as_str()).collect();
        r.sort();
        assert_eq!(r, ["./NOTES.md", "scripts/missing.py"], "{d:#?}");
    }

    #[test]
    fn scripts_only_quoted_literals() {
        let text = "$files = Get-Content $env:DRIVER_CHANGED_FILES\n\
            $cfg = Get-Content 'config/default.toml'\n\
            $old = Get-Content \"config/legacy.toml\"\n\
            if (Test-Path 'config/optional.toml') { }\n\
            New-Item -ItemType File 'reports/out.txt'\n\
            # 'config/commented.toml'\n\
            $x = \"$PSScriptRoot/../lib/x.ps1\"\n\
            Write-Output 'see docs/none.md'\n";
        let ms = extract_mentions(text, TextMode::Script);
        let lits: Vec<_> = ms
            .iter()
            .map(|m| match m {
                Mention::Path { text, .. } => text.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(lits, ["config/default.toml", "config/legacy.toml"]);
    }

    #[test]
    fn clean_path_rules() {
        assert_eq!(clean_path("src\\app.rs").unwrap().path, "src/app.rs");
        assert_eq!(clean_path("./src/app.rs:12:3").unwrap().path, "src/app.rs");
        assert_eq!(clean_path("src/app.rs#L10").unwrap().path, "src/app.rs");
        assert!(clean_path("./src/app.rs").unwrap().explicit);
        assert!(clean_path("docs/").unwrap().dir);
        for bad in [
            "https://x.y/z.md", "/etc/hosts", "~/x.md", "C:/x/y.md", "src/*.rs", "a/b.rs",
            "path/to/x.rs", "your-project/x.rs", "NAME/x.md", "logs/app.log", "node_modules/x/y.js",
            "target/debug/x.exe", ".env", "x/.env.production", "src/...", "x y/z.md", "$HOME/x.md",
        ] {
            assert!(clean_path(bad).is_none(), "{bad}");
        }
    }

    /// Read-only smoke test on this repository's own documentation: prints findings
    /// for a manual false-positive review (`cargo test -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn smoke_on_this_repository() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let repo = RepoIndex::scan(&root);
        let facts = RepoFacts::scan(&root, &repo);
        let mut docs: Vec<String> = repo
            .files()
            .filter(|f| f.ends_with(".md") && !f.starts_with("shell/node_modules"))
            .map(str::to_string)
            .collect();
        docs.sort();
        let owner = InstructionRef {
            kind: driver_proto::audit::InstructionKind::ManualGuide,
            name: "manual".into(),
        };
        let mut n = 0;
        let (mut exists, mut unknown, mut cmds) = (0, Vec::new(), 0);
        for d in docs {
            let text = std::fs::read_to_string(root.join(&d)).unwrap_or_default();
            let base = d.rsplit_once('/').map(|(b, _)| b.to_string()).unwrap_or_default();
            for m in extract_mentions(&text, TextMode::Prose) {
                match m {
                    Mention::Path { text, kind, .. } => {
                        if let Some(cp) = clean_path(&text) {
                            match resolve(&repo, &base, &cp, kind == ReferenceKind::Link) {
                                Resolution::Exists(_) => exists += 1,
                                Resolution::Unknown => unknown.push(text),
                                Resolution::Missing { .. } => {}
                            }
                        }
                    }
                    Mention::Command { .. } => cmds += 1,
                }
            }
            let f = DocFile {
                path: d.clone(),
                base_dir: base,
                text: text.replace("\r\n", "\n"),
                mode: TextMode::Prose,
            };
            for x in dead_refs_in(&owner, &f, &repo, &facts) {
                n += 1;
                println!("{}:{} {:?} {} -- {}", x.file, x.line, x.kind, x.reference, x.reason);
            }
        }
        println!(
            "{n} findings in {} files; {exists} existing paths, {cmds} commands, unknown: {unknown:?}",
            repo.file_count()
        );
    }

    #[test]
    fn crlf_and_front_matter_lines() {
        let text = "---\r\ntitle: x\r\n---\r\nLine `config/nope.toml`\r\n";
        let d = dead(text);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].line, 4);
        assert_eq!(d[0].id(), dead(&text.replace("Line", "Moved down\r\nLine"))[0].id());
    }
}
