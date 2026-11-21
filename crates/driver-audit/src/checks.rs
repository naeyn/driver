//! Checks: scripts in `.driver/checks/`, discovered by extension, optionally
//! described in `.driver/checks/checks.toml`, run with the user's rights.
//!
//! Interpreters by extension:
//! * `.ps1` → `pwsh` (else Windows PowerShell) `-NoLogo -NoProfile -NonInteractive
//!   -ExecutionPolicy Bypass -File <script>`
//! * `.sh` → Git Bash on Windows (`<git>/bin/bash.exe`, never `System32\bash.exe`,
//!   which is WSL), `bash` elsewhere
//! * `.py` → `python` (the Microsoft Store stub in `WindowsApps` is skipped; then the
//!   `py -3` launcher), `python3`/`python` elsewhere
//! * `.js`, `.mjs`, `.cjs` → `node`
//! * `.cmd`, `.bat` → `cmd.exe /D /S /C ""<script>""`, Windows only
//!
//! Runner: working directory = the workspace; stdin is null; no console window
//! (Windows `CREATE_NO_WINDOW`); every check runs in its own job object (Windows) or
//! process group (unix), so a timeout kills the whole tree, and whatever the script
//! leaves running is killed when it exits; stdout and stderr are capped (the tail is
//! kept); at most `parallelism` checks run at once; results come back in discovery
//! order (file name). Environment: `DRIVER_CHANGED_FILES` (path of a UTF-8 file, one
//! repository-relative path per line; unset when the caller has no list),
//! `DRIVER_BASE`, `DRIVER_HEAD` (commits, when known), `DRIVER_CHECK_NAME`,
//! `DRIVER_WORKSPACE`.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use driver_proto::audit::{AuditSettings, CheckInfo, CheckResult, CheckStatus};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Deserialize;

use crate::{fsutil, redact, text};

pub const CHECKS_DIR: &str = ".driver/checks";
pub const CHECKS_CONFIG: &str = "checks.toml";
/// Extensions that are checks.
pub const CHECK_EXTENSIONS: &[&str] = &["ps1", "sh", "py", "js", "mjs", "cjs", "cmd", "bat"];
/// Extensions refused outright (binaries and script hosts we do not run).
pub const REFUSED_EXTENSIONS: &[&str] = &[
    "exe", "com", "scr", "dll", "msi", "msp", "lnk", "url", "vbs", "vbe", "jse", "wsf", "wsh",
    "hta", "cpl", "jar", "pif", "reg", "appx", "msix", "ps1xml", "psc1", "app", "bin", "so",
    "dylib", "elf", "run", "out",
];
pub const MAX_TIMEOUT_SECS: u32 = 3600;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Interpreter {
    PowerShell,
    Bash,
    Python,
    Node,
    Cmd,
}

impl Interpreter {
    /// By file extension (case-insensitive).
    pub fn for_file(file: &str) -> Option<Interpreter> {
        let ext = file.rsplit_once('.')?.1.to_ascii_lowercase();
        match ext.as_str() {
            "ps1" => Some(Interpreter::PowerShell),
            "sh" => Some(Interpreter::Bash),
            "py" => Some(Interpreter::Python),
            "js" | "mjs" | "cjs" => Some(Interpreter::Node),
            "cmd" | "bat" => Some(Interpreter::Cmd),
            _ => None,
        }
    }

    pub fn family(self) -> &'static str {
        match self {
            Interpreter::PowerShell => "powershell",
            Interpreter::Bash => "bash",
            Interpreter::Python => "python",
            Interpreter::Node => "node",
            Interpreter::Cmd => "cmd",
        }
    }
}

/// Validate a check file name (proposals, configuration): a safe component with a
/// supported extension.
pub fn validate_check_name(name: &str) -> Result<Interpreter, String> {
    fsutil::validate_component(name)?;
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if REFUSED_EXTENSIONS.contains(&ext.as_str()) {
        return Err(format!("{name:?}: .{ext} files are never run as checks"));
    }
    if name.split('.').count() > 2 {
        return Err(format!("{name:?}: a check name has exactly one extension"));
    }
    Interpreter::for_file(name).ok_or_else(|| {
        format!(
            "{name:?}: a check must end in one of {}",
            CHECK_EXTENSIONS
                .iter()
                .map(|e| format!(".{e}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

// ---------------------------------------------------------------------------
// configuration

/// One `[[check]]` entry of `checks.toml`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct CheckEntry {
    /// File name in `.driver/checks/`.
    pub file: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// The rule the check enforces, in words (used to find prose rules it replaces).
    #[serde(default)]
    pub rule: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u32>,
    /// Run only when a changed file matches one of these globs.
    #[serde(default)]
    pub applies_to: Vec<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(flatten)]
    pub unknown: BTreeMap<String, toml::Value>,
}

fn yes() -> bool {
    true
}

/// Parsed `checks.toml`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChecksConfig {
    pub entries: Vec<CheckEntry>,
    pub problems: Vec<String>,
}

/// Parse `checks.toml`. Never fails: problems are listed, usable entries kept.
pub fn parse_checks_toml(text: &str) -> ChecksConfig {
    let mut cfg = ChecksConfig::default();
    let table: toml::Table = match text.parse() {
        Ok(t) => t,
        Err(e) => {
            cfg.problems
                .push(format!("checks.toml: {}", text::one_line(&e.to_string())));
            return cfg;
        }
    };
    for (k, v) in table {
        if k != "check" {
            cfg.problems
                .push(format!("checks.toml: unknown key {k:?} (expected [[check]] tables)"));
            continue;
        }
        let toml::Value::Array(items) = v else {
            cfg.problems
                .push("checks.toml: `check` must be an array of tables ([[check]])".into());
            continue;
        };
        for (i, item) in items.into_iter().enumerate() {
            match item.try_into::<CheckEntry>() {
                Ok(e) => {
                    for k in e.unknown.keys() {
                        cfg.problems.push(format!(
                            "checks.toml: check {:?}: unknown key {k:?}",
                            e.file
                        ));
                    }
                    if let Err(err) = validate_check_name(&e.file) {
                        cfg.problems.push(format!("checks.toml: {err}"));
                        continue;
                    }
                    if cfg.entries.iter().any(|x| x.file == e.file) {
                        cfg.problems
                            .push(format!("checks.toml: {:?} is listed twice", e.file));
                        continue;
                    }
                    cfg.entries.push(e);
                }
                Err(err) => cfg.problems.push(format!(
                    "checks.toml: check #{}: {}",
                    i + 1,
                    text::one_line(&err.to_string())
                )),
            }
        }
    }
    cfg
}

// ---------------------------------------------------------------------------
// discovery

/// A discovered check, ready to run.
#[derive(Clone, Debug)]
pub struct CheckDef {
    pub info: CheckInfo,
    /// Absolute script path.
    pub path: PathBuf,
    pub interpreter: Option<Interpreter>,
    pub enabled: bool,
    pub timeout: Duration,
    applies: Option<GlobSet>,
}

impl CheckDef {
    /// Does the check apply to this change? `None` (no list): always.
    pub fn applies_to(&self, changed: Option<&[String]>) -> bool {
        match (&self.applies, changed) {
            (Some(set), Some(files)) => files.iter().any(|f| set.is_match(f)),
            _ => true,
        }
    }
}

/// Result of [`discover_checks`].
#[derive(Clone, Debug, Default)]
pub struct Discovery {
    pub checks: Vec<CheckDef>,
    /// Configuration problems not tied to one check.
    pub problems: Vec<String>,
    /// Text of `checks.toml`, when present.
    pub config_text: Option<String>,
}

fn build_globs(globs: &[String], problems: &mut Vec<String>) -> Option<GlobSet> {
    if globs.is_empty() {
        return None;
    }
    let mut b = GlobSetBuilder::new();
    let mut n = 0;
    for g in globs {
        match Glob::new(g) {
            Ok(g) => {
                b.add(g);
                n += 1;
            }
            Err(e) => problems.push(format!("applies_to {g:?}: {e}")),
        }
    }
    if n == 0 {
        return None;
    }
    b.build().ok()
}

/// Discover the checks of a project (`<project_root>/.driver/checks/`).
pub fn discover_checks(project_root: &Path, default_timeout_secs: u32) -> Discovery {
    discover_in(&project_root.join(CHECKS_DIR), default_timeout_secs)
}

/// Discover the checks in a directory (not recursive: sub-folders hold helpers).
pub fn discover_in(dir: &Path, default_timeout_secs: u32) -> Discovery {
    let mut d = Discovery::default();
    let Ok(rd) = std::fs::read_dir(dir) else { return d };
    let mut files: Vec<String> = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == CHECKS_CONFIG {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(e.path()) else { continue };
        if meta.is_dir() && !fsutil::is_link(&meta) {
            continue;
        }
        let ext = name
            .rsplit_once('.')
            .map(|(_, x)| x.to_ascii_lowercase())
            .unwrap_or_default();
        if REFUSED_EXTENSIONS.contains(&ext.as_str()) {
            d.problems.push(format!("{name}: .{ext} files are never run as checks"));
            continue;
        }
        if !CHECK_EXTENSIONS.contains(&ext.as_str()) {
            continue; // documentation, data, helper modules
        }
        if fsutil::is_link(&meta) {
            d.problems
                .push(format!("{name}: is a link; checks must be regular files (not run)"));
            continue;
        }
        files.push(name);
    }
    files.sort();
    let config = match std::fs::read_to_string(dir.join(CHECKS_CONFIG)) {
        Ok(t) => {
            let c = parse_checks_toml(&t);
            d.config_text = Some(t);
            c
        }
        Err(_) => ChecksConfig::default(),
    };
    d.problems.extend(config.problems.iter().cloned());
    for e in &config.entries {
        if !files.contains(&e.file) {
            d.problems.push(format!(
                "checks.toml: {:?} does not exist in .driver/checks/",
                e.file
            ));
        }
    }
    for file in files {
        let entry = config.entries.iter().find(|e| e.file == file);
        let mut problems = Vec::new();
        if let Err(e) = fsutil::validate_component(&file) {
            problems.push(e);
        }
        let interpreter = Interpreter::for_file(&file);
        if interpreter == Some(Interpreter::Cmd) && !cfg!(windows) {
            problems.push(".cmd/.bat checks run on Windows only".into());
        }
        let timeout_secs = entry
            .and_then(|e| e.timeout_secs)
            .unwrap_or(default_timeout_secs)
            .clamp(1, MAX_TIMEOUT_SECS);
        let applies_to = entry.map(|e| e.applies_to.clone()).unwrap_or_default();
        let applies = build_globs(&applies_to, &mut problems);
        let stem = file.rsplit_once('.').map(|(s, _)| s).unwrap_or(&file);
        d.checks.push(CheckDef {
            info: CheckInfo {
                name: entry
                    .and_then(|e| e.name.clone())
                    .unwrap_or_else(|| stem.to_string()),
                file: file.clone(),
                description: entry.and_then(|e| e.description.clone()),
                rule: entry.and_then(|e| e.rule.clone()),
                interpreter: interpreter.map(|i| i.family().to_string()),
                timeout_secs,
                applies_to,
                problems,
            },
            path: dir.join(&file),
            interpreter,
            enabled: entry.map(|e| e.enabled).unwrap_or(true),
            timeout: Duration::from_secs(u64::from(timeout_secs)),
            applies,
        });
    }
    d
}

// ---------------------------------------------------------------------------
// interpreters

/// A program on `PATH` (Windows: `<name>.exe`).
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let file = if cfg!(windows) && !name.contains('.') {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    std::env::split_paths(&path)
        .map(|d| d.join(&file))
        .find(|p| p.is_file())
}

#[cfg(windows)]
fn git_bash() -> Option<PathBuf> {
    if let Some(git) = find_on_path("git") {
        for anc in git.ancestors().skip(1).take(3) {
            let b = anc.join("bin").join("bash.exe");
            if b.is_file() {
                return Some(b);
            }
        }
    }
    for var in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(v) = std::env::var_os(var) {
            let b = PathBuf::from(v).join("Git").join("bin").join("bash.exe");
            if b.is_file() {
                return Some(b);
            }
        }
    }
    let local = std::env::var_os("LOCALAPPDATA")?;
    let b = PathBuf::from(local)
        .join("Programs")
        .join("Git")
        .join("bin")
        .join("bash.exe");
    b.is_file().then_some(b)
}

/// The interpreter program and the arguments before the script path.
pub fn resolve_interpreter(i: Interpreter) -> Result<(PathBuf, Vec<String>), String> {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    match i {
        Interpreter::PowerShell => {
            let args = s(&[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ]);
            if let Some(p) = find_on_path("pwsh") {
                return Ok((p, args));
            }
            #[cfg(windows)]
            {
                if let Some(root) = std::env::var_os("SystemRoot") {
                    let p = PathBuf::from(root)
                        .join("System32")
                        .join("WindowsPowerShell")
                        .join("v1.0")
                        .join("powershell.exe");
                    if p.is_file() {
                        return Ok((p, args));
                    }
                }
                if let Some(p) = find_on_path("powershell") {
                    return Ok((p, args));
                }
            }
            Err("PowerShell (pwsh) was not found".into())
        }
        Interpreter::Bash => {
            #[cfg(windows)]
            {
                git_bash()
                    .map(|p| (p, s(&["--noprofile", "--norc"])))
                    .ok_or_else(|| "Git Bash was not found (install Git for Windows)".into())
            }
            #[cfg(not(windows))]
            {
                find_on_path("bash")
                    .map(|p| (p, s(&["--noprofile", "--norc"])))
                    .ok_or_else(|| "bash was not found".into())
            }
        }
        Interpreter::Python => {
            #[cfg(windows)]
            {
                let path = std::env::var_os("PATH").unwrap_or_default();
                for d in std::env::split_paths(&path) {
                    let p = d.join("python.exe");
                    let stub = d
                        .to_string_lossy()
                        .to_ascii_lowercase()
                        .contains("windowsapps");
                    if p.is_file() && !stub {
                        return Ok((p, Vec::new()));
                    }
                }
                find_on_path("py")
                    .map(|p| (p, s(&["-3"])))
                    .ok_or_else(|| "Python was not found".into())
            }
            #[cfg(not(windows))]
            {
                find_on_path("python3")
                    .or_else(|| find_on_path("python"))
                    .map(|p| (p, Vec::new()))
                    .ok_or_else(|| "Python was not found".into())
            }
        }
        Interpreter::Node => find_on_path("node")
            .map(|p| (p, Vec::new()))
            .ok_or_else(|| "Node.js (node) was not found".into()),
        Interpreter::Cmd => {
            #[cfg(windows)]
            {
                let p = std::env::var_os("ComSpec")
                    .map(PathBuf::from)
                    .filter(|p| p.is_file())
                    .or_else(|| {
                        std::env::var_os("SystemRoot")
                            .map(|r| PathBuf::from(r).join("System32").join("cmd.exe"))
                    })
                    .ok_or("cmd.exe was not found")?;
                // /S: cmd strips exactly the outer quotes of what follows /C, so a
                // quoted script path may hold spaces, `(`, `)`, `&` or `^`.
                Ok((p, s(&["/D", "/S", "/C"])))
            }
            #[cfg(not(windows))]
            {
                Err(".cmd/.bat checks run on Windows only".into())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// running

/// How to run checks.
#[derive(Clone, Debug)]
pub struct RunOptions<'a> {
    /// Working directory.
    pub workspace: &'a Path,
    /// Changed files (repository-relative). `None`: unknown; every check runs and
    /// `DRIVER_CHANGED_FILES` is not set.
    pub changed_files: Option<&'a [String]>,
    pub base: Option<&'a str>,
    pub head: Option<&'a str>,
    pub parallelism: usize,
    /// Bytes kept per stream (the tail).
    pub output_cap: usize,
    /// Set to stop: running checks are killed and reported as errors.
    pub cancel: Option<&'a AtomicBool>,
}

impl<'a> RunOptions<'a> {
    pub fn new(workspace: &'a Path, settings: &AuditSettings) -> RunOptions<'a> {
        RunOptions {
            workspace,
            changed_files: None,
            base: None,
            head: None,
            parallelism: settings.check_parallelism.max(1) as usize,
            output_cap: (settings.check_output_cap_bytes as usize).max(1024),
            cancel: None,
        }
    }
}

/// Run checks; results in the order of `checks`.
pub fn run_checks(checks: &[CheckDef], opts: &RunOptions<'_>) -> Vec<CheckResult> {
    // the changed-file list lives until every check finished
    let list = match opts.changed_files {
        Some(files) => match write_list(files) {
            Ok(f) => Some(f),
            Err(e) => {
                return checks
                    .iter()
                    .map(|c| error_result(c, format!("cannot write the changed-file list: {e}"), 0))
                    .collect();
            }
        },
        None => None,
    };
    let list_path = list.as_ref().map(|f| f.path().to_path_buf());
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<CheckResult>>> = Mutex::new(vec![None; checks.len()]);
    let workers = opts.parallelism.clamp(1, 32).min(checks.len().max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= checks.len() {
                    break;
                }
                let r = run_one(&checks[i], opts, list_path.as_deref());
                if let Ok(mut g) = results.lock() {
                    g[i] = Some(r);
                }
            });
        }
    });
    drop(list);
    results
        .into_inner()
        .unwrap_or_default()
        .into_iter()
        .zip(checks)
        .map(|(r, c)| r.unwrap_or_else(|| error_result(c, "the check did not run".into(), 0)))
        .collect()
}

fn write_list(files: &[String]) -> std::io::Result<tempfile::NamedTempFile> {
    use std::io::Write;
    let mut f = tempfile::Builder::new()
        .prefix("driver-changed-")
        .suffix(".txt")
        .tempfile()?;
    for p in files {
        f.write_all(p.replace('\\', "/").as_bytes())?;
        f.write_all(b"\n")?;
    }
    f.flush()?;
    Ok(f)
}

fn base_result(c: &CheckDef, status: CheckStatus, message: String, ms: u64) -> CheckResult {
    CheckResult {
        name: c.info.name.clone(),
        file: c.info.file.clone(),
        rule: c.info.rule.clone(),
        status,
        exit_code: None,
        duration_ms: ms,
        message,
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        truncated: false,
    }
}

fn error_result(c: &CheckDef, message: String, ms: u64) -> CheckResult {
    base_result(c, CheckStatus::Error, message, ms)
}

/// The script argument: relative to the workspace when it lies inside (no spaces or
/// special characters from the workspace path reach `cmd.exe`), else absolute.
fn script_arg(path: &Path, workspace: &Path, i: Interpreter) -> String {
    let s = match path.strip_prefix(workspace) {
        Ok(rel) => rel.to_string_lossy().into_owned(),
        Err(_) => path.to_string_lossy().into_owned(),
    };
    match i {
        Interpreter::Bash => s.replace('\\', "/"),
        Interpreter::Cmd if cfg!(windows) => s.replace('/', "\\"),
        _ => s,
    }
}

/// Run one check (see the module docs).
pub fn run_check(check: &CheckDef, opts: &RunOptions<'_>, changed_list: Option<&Path>) -> CheckResult {
    run_one(check, opts, changed_list)
}

fn run_one(c: &CheckDef, opts: &RunOptions<'_>, list: Option<&Path>) -> CheckResult {
    let start = Instant::now();
    if !c.enabled {
        return base_result(c, CheckStatus::Skipped, "disabled in checks.toml".into(), 0);
    }
    if !c.applies_to(opts.changed_files) {
        return base_result(
            c,
            CheckStatus::Skipped,
            "no changed file matches applies_to".into(),
            0,
        );
    }
    if opts.cancel.is_some_and(|f| f.load(Ordering::SeqCst)) {
        return error_result(c, "cancelled".into(), 0);
    }
    let Some(interp) = c.interpreter else {
        return error_result(c, "unsupported file type".into(), 0);
    };
    let (prog, args) = match resolve_interpreter(interp) {
        Ok(x) => x,
        Err(e) => return error_result(c, e, 0),
    };
    let script = script_arg(&c.path, opts.workspace, interp);
    let mut cmd = Command::new(&prog);
    cmd.args(&args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
        if interp == Interpreter::Cmd {
            // cmd.exe does its own parsing; pass the script quoted, verbatim, inside
            // the outer quotes that /S strips
            cmd.raw_arg(format!("\"\"{script}\"\""));
        } else {
            cmd.arg(&script);
        }
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        cmd.arg(&script);
    }
    cmd.current_dir(opts.workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("DRIVER_CHECK_NAME", &c.info.name)
        .env("DRIVER_WORKSPACE", opts.workspace);
    match list {
        Some(p) => {
            cmd.env("DRIVER_CHANGED_FILES", p);
        }
        None => {
            cmd.env_remove("DRIVER_CHANGED_FILES");
        }
    }
    for (k, v) in [("DRIVER_BASE", opts.base), ("DRIVER_HEAD", opts.head)] {
        match v {
            Some(v) => {
                cmd.env(k, v);
            }
            None => {
                cmd.env_remove(k);
            }
        }
    }
    let mut child = match cmd.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            return error_result(
                c,
                format!("cannot start {}: {e}", prog.display()),
                start.elapsed().as_millis() as u64,
            )
        }
    };
    let mut tree = tree::Tree::attach(&child);
    let out_rx = spawn_reader(child.stdout.take(), opts.output_cap);
    let err_rx = spawn_reader(child.stderr.take(), opts.output_cap);
    let deadline = start + c.timeout;
    let mut timed_out = false;
    let mut cancelled = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(_) => break None,
        }
        if opts.cancel.is_some_and(|f| f.load(Ordering::SeqCst)) {
            cancelled = true;
        } else if Instant::now() >= deadline {
            timed_out = true;
        }
        if timed_out || cancelled {
            tree.kill();
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // whatever the script left running goes too, so the pipes close
    tree.kill();
    let grace = Duration::from_secs(2);
    let (out, out_total) = out_rx.recv_timeout(grace).unwrap_or_default();
    let (err, err_total) = err_rx.recv_timeout(grace).unwrap_or_default();
    let ms = start.elapsed().as_millis() as u64;
    let stdout_tail = redact::redacted(&String::from_utf8_lossy(&out));
    let stderr_tail = redact::redacted(&String::from_utf8_lossy(&err));
    let truncated = out_total > out.len() as u64 || err_total > err.len() as u64;
    let (st, code, message) = if cancelled {
        (CheckStatus::Error, None, "cancelled".to_string())
    } else if timed_out {
        (
            CheckStatus::TimedOut,
            None,
            format!("timed out after {} s", c.timeout.as_secs()),
        )
    } else {
        match status {
            Some(s) if s.success() => (
                CheckStatus::Passed,
                s.code(),
                last_lines(&stdout_tail, &stderr_tail, false),
            ),
            Some(s) => (
                CheckStatus::Failed,
                s.code(),
                last_lines(&stdout_tail, &stderr_tail, true),
            ),
            None => (CheckStatus::Error, None, "lost track of the process".into()),
        }
    };
    CheckResult {
        name: c.info.name.clone(),
        file: c.info.file.clone(),
        rule: c.info.rule.clone(),
        status: st,
        exit_code: code,
        duration_ms: ms,
        message,
        stdout_tail,
        stderr_tail,
        truncated,
    }
}

/// Run a one-line shell command in `workspace` with the check runner (job object or
/// process group, timeout, capped output): `cmd.exe` on Windows, `bash` elsewhere. The
/// command goes into a temporary script; `name` labels the result. Used for the
/// project's worktree setup command.
pub fn run_command(name: &str, command: &str, workspace: &Path, timeout: Duration, output_cap: usize) -> CheckResult {
    let (interp, suffix, body) = if cfg!(windows) {
        (Interpreter::Cmd, ".cmd", format!("@echo off\r\n{}\r\n", command.trim()))
    } else {
        (Interpreter::Bash, ".sh", format!("{}\n", command.trim()))
    };
    let def = |path: PathBuf| CheckDef {
        info: CheckInfo {
            name: name.to_string(),
            file: name.to_string(),
            description: None,
            rule: None,
            interpreter: Some(interp.family().to_string()),
            timeout_secs: timeout.as_secs() as u32,
            applies_to: Vec::new(),
            problems: Vec::new(),
        },
        path,
        interpreter: Some(interp),
        enabled: true,
        timeout,
        applies: None,
    };
    let file = tempfile::Builder::new()
        .prefix("driver-setup-")
        .suffix(suffix)
        .tempfile()
        .and_then(|mut f| {
            use std::io::Write;
            f.write_all(body.as_bytes())?;
            f.flush()?;
            Ok(f.into_temp_path())
        });
    let file = match file {
        Ok(f) => f,
        Err(e) => return error_result(&def(PathBuf::new()), format!("cannot write the command script: {e}"), 0),
    };
    let opts = RunOptions {
        workspace,
        changed_files: None,
        base: None,
        head: None,
        parallelism: 1,
        output_cap: output_cap.max(1024),
        cancel: None,
    };
    run_one(&def(file.to_path_buf()), &opts, None)
}

/// The last non-empty lines (at most 5 lines, 400 bytes); stderr first on failure.
fn last_lines(stdout: &str, stderr: &str, failed: bool) -> String {
    let pick = if failed && !stderr.trim().is_empty() {
        stderr
    } else if !stdout.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    let lines: Vec<&str> = pick
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let tail = lines[lines.len().saturating_sub(5)..].join("\n");
    text::tail_bytes(&tail, 400).to_string()
}

fn spawn_reader<R: Read + Send + 'static>(r: Option<R>, cap: usize) -> mpsc::Receiver<(Vec<u8>, u64)> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf: Vec<u8> = Vec::new();
        let mut total = 0u64;
        if let Some(mut r) = r {
            let mut chunk = [0u8; 8192];
            loop {
                match r.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        total += n as u64;
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() > cap.saturating_mul(2) {
                            buf.drain(..buf.len() - cap);
                        }
                    }
                }
            }
        }
        if buf.len() > cap {
            buf.drain(..buf.len() - cap);
        }
        let _ = tx.send((buf, total));
    });
    rx
}

mod tree {
    //! Kill a check's whole process tree.

    pub struct Tree {
        #[cfg(windows)]
        job: Option<win::Job>,
        #[cfg(unix)]
        pgid: Option<i32>,
    }

    impl Tree {
        pub fn attach(child: &std::process::Child) -> Tree {
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawHandle;
                let job = win::Job::new()
                    .ok()
                    .filter(|j| j.assign(child.as_raw_handle()).is_ok());
                Tree { job }
            }
            #[cfg(unix)]
            {
                Tree {
                    pgid: Some(child.id() as i32),
                }
            }
            #[cfg(not(any(windows, unix)))]
            {
                let _ = child;
                Tree {}
            }
        }

        pub fn kill(&mut self) {
            #[cfg(windows)]
            if let Some(job) = self.job.take() {
                job.terminate();
            }
            #[cfg(unix)]
            if let Some(pgid) = self.pgid.take() {
                if pgid > 1 {
                    // SAFETY: plain syscall; a negative pid addresses the process group.
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                }
            }
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            self.kill();
        }
    }

    #[cfg(windows)]
    mod win {
        use std::ffi::c_void;

        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        pub struct Job(HANDLE);

        // SAFETY: a job handle is a kernel object handle usable from any thread.
        unsafe impl Send for Job {}
        unsafe impl Sync for Job {}

        impl Job {
            pub fn new() -> std::io::Result<Job> {
                // SAFETY: FFI with null attributes and name; result checked.
                let h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
                if h.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                let job = Job(h);
                // SAFETY: zeroed POD struct, then the one flag we need.
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
                    unsafe { std::mem::zeroed() };
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                // SAFETY: valid handle and correctly sized struct.
                let ok = unsafe {
                    SetInformationJobObject(
                        job.0,
                        JobObjectExtendedLimitInformation,
                        &info as *const _ as *const c_void,
                        std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    )
                };
                if ok == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(job)
            }

            pub fn assign(&self, process: *mut c_void) -> std::io::Result<()> {
                // SAFETY: both handles are valid for the duration of the call.
                let ok = unsafe { AssignProcessToJobObject(self.0, process as HANDLE) };
                if ok == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            }

            pub fn terminate(self) {
                // SAFETY: valid handle; Drop closes it afterwards.
                unsafe {
                    TerminateJobObject(self.0, 1);
                }
            }
        }

        impl Drop for Job {
            fn drop(&mut self) {
                // SAFETY: we own the handle; KILL_ON_JOB_CLOSE ends what is left.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, t: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, t).unwrap();
    }

    /// A platform script: `.cmd` on Windows, `.sh` elsewhere.
    fn script(dir: &Path, stem: &str, win: &str, unix: &str) -> String {
        if cfg!(windows) {
            let f = format!("{stem}.cmd");
            write(&dir.join(&f), &format!("@echo off\r\n{}\r\n", win.replace('\n', "\r\n")));
            f
        } else {
            let f = format!("{stem}.sh");
            write(&dir.join(&f), &format!("{unix}\n"));
            f
        }
    }

    #[test]
    fn names_and_extensions() {
        assert_eq!(validate_check_name("no-todo.ps1"), Ok(Interpreter::PowerShell));
        assert_eq!(validate_check_name("lint.MJS"), Ok(Interpreter::Node));
        for bad in ["evil.exe", "x.vbs", "readme.md", "noext", "../x.ps1", "a.b.ps1", "con.ps1", "x.ps1 "] {
            assert!(validate_check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn config_parsing() {
        let c = parse_checks_toml(
            r#"
[[check]]
file = "no-todo.ps1"
name = "No TODOs"
rule = "Never leave TODO comments in src/"
timeout_secs = 30
applies_to = ["src/**"]

[[check]]
file = "lint.sh"
colour = "red"

[[check]]
file = "../escape.ps1"

[[check]]
name = "missing file key"
"#,
        );
        assert_eq!(c.entries.len(), 2);
        assert_eq!(c.entries[0].rule.as_deref(), Some("Never leave TODO comments in src/"));
        assert_eq!(c.problems.len(), 3, "{:?}", c.problems);
        let broken = parse_checks_toml("[[check]\nfile=");
        assert_eq!(broken.problems.len(), 1);
        assert!(broken.entries.is_empty());
    }

    #[test]
    fn discovery() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(CHECKS_DIR);
        write(&dir.join("b.ps1"), "exit 0");
        write(&dir.join("a.py"), "print(1)");
        write(&dir.join("README.md"), "docs");
        write(&dir.join("tool.exe"), "MZ");
        write(&dir.join("lib/helper.ps1"), "");
        write(
            &dir.join(CHECKS_CONFIG),
            "[[check]]\nfile = \"b.ps1\"\nname = \"Bee\"\ntimeout_secs = 99999\napplies_to = [\"src/**/*.rs\"]\n\n[[check]]\nfile = \"gone.sh\"\n",
        );
        let disc = discover_checks(d.path(), 120);
        let files: Vec<_> = disc.checks.iter().map(|c| c.info.file.as_str()).collect();
        assert_eq!(files, ["a.py", "b.ps1"]);
        let b = &disc.checks[1];
        assert_eq!(b.info.name, "Bee");
        assert_eq!(b.info.timeout_secs, MAX_TIMEOUT_SECS);
        assert_eq!(b.info.interpreter.as_deref(), Some("powershell"));
        assert!(b.applies_to(Some(&["src/x/y.rs".to_string()])));
        assert!(!b.applies_to(Some(&["docs/a.md".to_string()])));
        assert!(b.applies_to(None));
        assert_eq!(disc.checks[0].info.name, "a");
        assert_eq!(disc.checks[0].info.timeout_secs, 120);
        assert!(disc.problems.iter().any(|p| p.contains("tool.exe")));
        assert!(disc.problems.iter().any(|p| p.contains("gone.sh")));
        assert!(disc.config_text.is_some());
    }

    fn opts(ws: &Path) -> RunOptions<'_> {
        RunOptions::new(ws, &AuditSettings::default())
    }

    #[test]
    fn runs_pass_fail_env_and_order() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        let dir = ws.join(CHECKS_DIR);
        script(&dir, "c-ok", "echo all good", "echo all good");
        script(
            &dir,
            "a-fail",
            "echo checking\necho src/a.rs:3: TODO found 1>&2\nexit /b 3",
            "echo checking\necho 'src/a.rs:3: TODO found' >&2\nexit 3",
        );
        script(
            &dir,
            "b-env",
            "type \"%DRIVER_CHANGED_FILES%\"\necho base=%DRIVER_BASE% head=%DRIVER_HEAD% name=%DRIVER_CHECK_NAME%\necho cwd=%CD%",
            "cat \"$DRIVER_CHANGED_FILES\"\necho base=$DRIVER_BASE head=$DRIVER_HEAD name=$DRIVER_CHECK_NAME\necho cwd=$(pwd)",
        );
        let disc = discover_checks(ws, 60);
        assert_eq!(disc.checks.len(), 3);
        let changed = vec!["src/a.rs".to_string(), "docs/x.md".to_string()];
        let mut o = opts(ws);
        o.changed_files = Some(&changed);
        o.base = Some("abc123");
        o.head = Some("def456");
        o.parallelism = 3;
        let r = run_checks(&disc.checks, &o);
        let names: Vec<_> = r.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["a-fail", "b-env", "c-ok"]);
        assert_eq!(r[0].status, CheckStatus::Failed);
        assert_eq!(r[0].exit_code, Some(3));
        assert_eq!(r[0].message, "src/a.rs:3: TODO found");
        assert_eq!(r[1].status, CheckStatus::Passed, "{r:?}");
        assert!(r[1].stdout_tail.contains("src/a.rs") && r[1].stdout_tail.contains("docs/x.md"));
        assert!(r[1].stdout_tail.contains("base=abc123 head=def456 name=b-env"));
        let cwd_line = r[1].stdout_tail.lines().find(|l| l.starts_with("cwd=")).unwrap();
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap();
        assert_eq!(canon(Path::new(cwd_line[4..].trim())), canon(ws));
        assert_eq!(r[2].status, CheckStatus::Passed);
        assert_eq!(r[2].message, "all good");
    }

    #[test]
    fn timeout_kills_the_tree() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        let dir = ws.join(CHECKS_DIR);
        let f = script(&dir, "slow", "ping -n 30 127.0.0.1 > NUL", "sleep 30 &\nsleep 30");
        write(&dir.join(CHECKS_CONFIG), &format!("[[check]]\nfile = \"{f}\"\ntimeout_secs = 1\n"));
        let disc = discover_checks(ws, 60);
        let t = Instant::now();
        let r = run_checks(&disc.checks, &opts(ws));
        assert_eq!(r[0].status, CheckStatus::TimedOut);
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    }

    #[test]
    fn output_is_capped_and_skips_apply() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        let dir = ws.join(CHECKS_DIR);
        let f = script(
            &dir,
            "noisy",
            "for /L %%i in (1,1,3000) do @echo line %%i",
            "for i in $(seq 1 3000); do echo line $i; done",
        );
        let g = script(&dir, "rust-only", "exit /b 1", "exit 1");
        write(
            &dir.join(CHECKS_CONFIG),
            &format!("[[check]]\nfile = \"{g}\"\napplies_to = [\"**/*.rs\"]\n\n[[check]]\nfile = \"{f}\"\n"),
        );
        let disc = discover_checks(ws, 60);
        let mut o = opts(ws);
        o.output_cap = 1024;
        let changed = vec!["README.md".to_string()];
        o.changed_files = Some(&changed);
        let r = run_checks(&disc.checks, &o);
        let noisy = r.iter().find(|x| x.file == f).unwrap();
        assert_eq!(noisy.status, CheckStatus::Passed);
        assert!(noisy.truncated);
        assert!(noisy.stdout_tail.len() <= 1024);
        assert!(noisy.stdout_tail.trim_end().ends_with("line 3000"));
        let skipped = r.iter().find(|x| x.file == g).unwrap();
        assert_eq!(skipped.status, CheckStatus::Skipped);
    }

    #[test]
    fn powershell_check_runs_when_available() {
        if resolve_interpreter(Interpreter::PowerShell).is_err() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        write(
            &ws.join(CHECKS_DIR).join("ps.ps1"),
            "Write-Output \"files=$(Get-Content $env:DRIVER_CHANGED_FILES -Raw)\"\nexit 4\n",
        );
        let disc = discover_checks(ws, 60);
        let changed = vec!["a/b.txt".to_string()];
        let mut o = opts(ws);
        o.changed_files = Some(&changed);
        let r = run_checks(&disc.checks, &o);
        assert_eq!(r[0].status, CheckStatus::Failed, "{r:?}");
        assert_eq!(r[0].exit_code, Some(4));
        assert!(r[0].stdout_tail.contains("files=a/b.txt"));
    }

    /// The core runs the user's checkout's scripts in a worktree: the script path is
    /// absolute then, and may contain characters cmd.exe treats specially.
    #[test]
    fn scripts_outside_the_workspace_with_awkward_paths() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("my checkout (old) & co");
        let ws = d.path().join("wt");
        std::fs::create_dir_all(&ws).unwrap();
        script(&root.join(CHECKS_DIR), "ok", "echo cwd=%CD%", "echo cwd=$(pwd)");
        script(&root.join(CHECKS_DIR), "no", "exit /b 2", "exit 2");
        let disc = discover_checks(&root, 60);
        assert_eq!(disc.checks.len(), 2, "{:?}", disc.problems);
        let r = run_checks(&disc.checks, &opts(&ws));
        assert_eq!(r[0].name, "no");
        assert_eq!(r[0].exit_code, Some(2), "{r:?}");
        assert_eq!(r[1].status, CheckStatus::Passed, "{r:?}");
        let cwd = r[1].stdout_tail.lines().find(|l| l.starts_with("cwd=")).unwrap();
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap();
        assert_eq!(canon(Path::new(cwd[4..].trim())), canon(&ws));
    }

    #[test]
    fn missing_interpreter_or_cancel_is_an_error_not_a_pass() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        let f = script(&ws.join(CHECKS_DIR), "x", "exit /b 0", "exit 0");
        let disc = discover_checks(ws, 60);
        let flag = AtomicBool::new(true);
        let mut o = opts(ws);
        o.cancel = Some(&flag);
        let r = run_checks(&disc.checks, &o);
        assert_eq!(r[0].status, CheckStatus::Error);
        assert_eq!(r[0].file, f);
        let mut def = disc.checks[0].clone();
        def.interpreter = None;
        let r = run_checks(&[def], &opts(ws));
        assert_eq!(r[0].status, CheckStatus::Error);
    }

    #[test]
    fn run_command_runs_in_the_workspace() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("marker.txt"), "here").unwrap();
        let cmd = if cfg!(windows) { "type marker.txt && echo done" } else { "cat marker.txt && echo done" };
        let r = run_command("setup", cmd, d.path(), Duration::from_secs(30), 4096);
        assert_eq!(r.status, CheckStatus::Passed, "{r:?}");
        assert!(r.stdout_tail.contains("here") && r.stdout_tail.contains("done"), "{r:?}");
        let r = run_command("setup", "exit 3", d.path(), Duration::from_secs(30), 4096);
        assert_eq!(r.status, CheckStatus::Failed);
        assert_eq!(r.exit_code, Some(3));
    }
}
