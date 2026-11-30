//! Claude Code adapter: one long-lived `claude -p` process per live session, speaking
//! stream-json on stdin/stdout. See `docs/claude-adapter-notes.md` for the observed
//! wire behaviour this module relies on.

pub mod args;
pub mod plan;
pub mod process;
pub mod stream;

use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use driver_proto::{BackendCapabilities, BackendId, BackendInfo};

use crate::adapter::{BackendAdapter, OneShot, SessionSpec, SideAnswer, SideQuestion, StartedSession};
use crate::error::{CoreError, CoreResult};
use crate::util;

/// Environment variable that overrides the `claude` executable.
pub const CLAUDE_BIN_ENV: &str = "DRIVER_CLAUDE_BIN";

/// The Claude Code backend.
pub struct ClaudeAdapter {
    bin: Mutex<Option<PathBuf>>,
    version: Mutex<Option<String>>,
    /// Last answer of `claude auth status` (`None`: not asked yet or unknown).
    logged_in: Mutex<Option<bool>>,
    /// The executable was given explicitly (tests): never look elsewhere.
    explicit: bool,
}

impl ClaudeAdapter {
    /// `bin`: explicit executable; otherwise `DRIVER_CLAUDE_BIN`, then `PATH`, then the
    /// installers' default locations.
    pub fn new(bin: Option<PathBuf>) -> ClaudeAdapter {
        let explicit = bin.is_some();
        let bin = bin.or_else(resolve);
        ClaudeAdapter {
            bin: Mutex::new(bin),
            version: Mutex::new(None),
            logged_in: Mutex::new(None),
            explicit,
        }
    }

    pub fn bin(&self) -> Option<PathBuf> {
        self.bin.lock().unwrap().clone()
    }

    /// Ask `claude auth status --json` (about 0.2 s). `None` when it cannot tell.
    async fn check_login(&self) -> Option<bool> {
        if AUTH_ENV
            .iter()
            .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
        {
            return None;
        }
        let bin = self.bin()?;
        let mut cmd = util::tokio_command(&bin);
        cmd.args(["auth", "status", "--json"])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(std::time::Duration::from_secs(15), cmd.output()).await {
            Ok(Ok(out)) => {
                let r = parse_auth_status(&String::from_utf8_lossy(&out.stdout));
                if r.is_none() {
                    tracing::debug!("claude auth status: no login state in its output");
                }
                r
            }
            Ok(Err(e)) => {
                tracing::warn!("cannot run claude auth status: {e}");
                None
            }
            Err(_) => {
                tracing::warn!("claude auth status timed out");
                None
            }
        }
    }
}

fn env_bin() -> Option<PathBuf> {
    std::env::var_os(CLAUDE_BIN_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `DRIVER_CLAUDE_BIN` when set (used as is), else `PATH`, else the default install
/// locations (so an installation made after the core started is found too).
fn resolve() -> Option<PathBuf> {
    env_bin().or_else(find_on_path).or_else(find_installed)
}

const NAMES: &[&str] = if cfg!(windows) {
    &["claude.exe", "claude.cmd", "claude.bat"]
} else {
    &["claude"]
};

/// Look for `claude` on `PATH` (`claude.exe`, then `claude.cmd` on Windows).
pub fn find_on_path() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for n in NAMES {
            let p = dir.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// Default locations of the native installer (`~/.local/bin`) and of a global npm
/// install (`%APPDATA%\npm` on Windows).
fn find_installed() -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
        dirs.push(PathBuf::from(home).join(".local").join("bin"));
    }
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            dirs.push(PathBuf::from(appdata).join("npm"));
        }
    }
    dirs.iter()
        .flat_map(|d| NAMES.iter().map(move |n| d.join(n)))
        .find(|p| p.is_file())
}

/// What to tell the user when `claude` cannot be found or run.
pub fn not_found_message() -> String {
    match env_bin() {
        Some(p) => format!(
            "Claude Code was not found at {} ({CLAUDE_BIN_ENV}). Fix or remove {CLAUDE_BIN_ENV} and restart Agentic Driver, then start the session again.",
            p.display()
        ),
        None => "Claude Code (`claude`) was not found on this machine. Install Claude Code, check that `claude --version` works in a terminal, then start the session again. If it is installed somewhere unusual, set DRIVER_CLAUDE_BIN to its full path and restart Agentic Driver.".to_string(),
    }
}

/// Claude Code's own text when it has no credentials, e.g.
/// `Not logged in · Please run /login` or `Invalid API key · Please run /login`.
pub fn is_login_error(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains("please run /login")
        || t.contains("not logged in")
        || t.contains("invalid api key")
        || t.contains("oauth token has expired")
}

/// Why a session cannot start (or resume) while `claude auth status` says it is not
/// logged in.
pub fn login_required_message() -> String {
    "Claude Code is not logged in. Run `claude` in a terminal and log in with /login (or set ANTHROPIC_API_KEY before starting Agentic Driver), then try again.".to_string()
}

/// Credentials Claude Code takes from the environment, or a third-party provider:
/// `claude auth status` may not account for them, so the login check is skipped.
const AUTH_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

/// `loggedIn` from `claude auth status --json`; `None` when the output is not that
/// (an older Claude Code) or a non-Anthropic provider is configured.
pub fn parse_auth_status(stdout: &str) -> Option<bool> {
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    if v
        .get("apiProvider")
        .and_then(|p| p.as_str())
        .is_some_and(|p| p != "firstParty")
    {
        return None;
    }
    v.get("loggedIn")?.as_bool()
}

/// Turn a login error into something the user can act on.
pub fn login_message(original: &str) -> String {
    format!(
        "Claude Code is not logged in. Run `claude` in a terminal and log in with /login (or set ANTHROPIC_API_KEY), then resume this session. Claude Code said: {}",
        util::one_line(original, 200)
    )
}

pub fn capabilities() -> BackendCapabilities {
    BackendCapabilities {
        resume: true,
        interrupt: true,
        send_while_running: true,
        permission_routing: true,
        permission_rules: true,
        subagents: true,
        usage: true,
        cost: true,
        model_selection: true,
        effort_selection: true,
        advisor_selection: true,
        system_prompt: true,
        plans: true,
        notes: vec![
            "Permission prompts go through the driver MCP bridge (--permission-prompt-tool)."
                .into(),
            "Cost is Claude Code's client-side estimate.".into(),
            "The user's own Claude Code allow rules still apply in addition to the agreement."
                .into(),
        ],
    }
}

#[async_trait]
impl BackendAdapter for ClaudeAdapter {
    fn id(&self) -> BackendId {
        BackendId::claude_code()
    }

    fn info(&self) -> BackendInfo {
        let available = self.bin().is_some();
        BackendInfo {
            id: self.id(),
            name: "Claude Code".into(),
            available,
            problem: (available && *self.logged_in.lock().unwrap() == Some(false))
                .then(login_required_message),
            version: self.version.lock().unwrap().clone(),
            capabilities: capabilities(),
            models: vec!["haiku".into(), "sonnet".into(), "opus".into(), "fable".into()],
            efforts: driver_proto::Effort::ALL.to_vec(),
            // Claude Code's advisor candidates; it rejects an advisor that is not
            // stronger than the session's model.
            advisor_models: vec!["sonnet".into(), "opus".into(), "fable".into()],
        }
    }

    fn unavailable_reason(&self) -> String {
        not_found_message()
    }

    async fn check_ready(&self) -> Option<String> {
        let logged_in = self.check_login().await;
        *self.logged_in.lock().unwrap() = logged_in;
        (logged_in == Some(false)).then(login_required_message)
    }

    async fn probe(&self) {
        if self.bin().is_none() && !self.explicit {
            // Installed since the last look?
            *self.bin.lock().unwrap() = resolve();
        }
        let Some(bin) = self.bin() else { return };
        let mut cmd = util::tokio_command(&bin);
        cmd.arg("--version")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(std::time::Duration::from_secs(20), cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => {
                let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
                // "2.1.302 (Claude Code)"
                let v = v.split_whitespace().next().unwrap_or("").to_string();
                *self.version.lock().unwrap() = Some(v);
            }
            Ok(Ok(out)) => {
                tracing::warn!(
                    "claude --version failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(Err(e)) => {
                tracing::warn!("cannot run {}: {e}", bin.display());
                *self.bin.lock().unwrap() = None;
            }
            Err(_) => tracing::warn!("claude --version timed out"),
        }
    }

    async fn start(&self, spec: SessionSpec) -> CoreResult<StartedSession> {
        let bin = self
            .bin()
            .ok_or_else(|| CoreError::backend(not_found_message()))?;
        let inv = args::build(&spec)?;
        let env = args::spawn_env(&spec);
        let mut started = process::spawn(&bin, inv.args, &spec.workspace, env).await?;
        started.classifier = inv.classifier;
        if let Some(reason) = inv.notice {
            started
                .notices
                .push(driver_proto::EventData::ClassifierInactive { reason });
        }
        Ok(started)
    }

    fn answers_side_questions(&self) -> bool {
        true
    }

    async fn side_question(&self, q: SideQuestion) -> CoreResult<SideAnswer> {
        let bin = self
            .bin()
            .ok_or_else(|| CoreError::backend(not_found_message()))?;
        let argv = args::btw_args(&q.backend_session_id, q.model.as_deref());
        // A side answer never consults the advisor.
        let env = args::advisor_off(None).into_iter().collect();
        let started = process::spawn(&bin, argv, &q.workspace, env).await?;
        crate::adapter::collect_side_answer(started, &q.question, q.timeout)
            .await
            .map_err(|e| {
                let msg = e.to_string();
                if is_login_error(&msg) {
                    CoreError::backend(login_message(&msg))
                } else {
                    e
                }
            })
    }

    fn answers_one_shots(&self) -> bool {
        true
    }

    fn reports_plan_limits(&self) -> bool {
        true
    }

    async fn plan_limits(&self) -> CoreResult<driver_proto::methods::UsageLimits> {
        let bin = self
            .bin()
            .ok_or_else(|| CoreError::backend(not_found_message()))?;
        plan::fetch(&bin).await
    }

    async fn one_shot(&self, q: OneShot) -> CoreResult<SideAnswer> {
        let bin = self
            .bin()
            .ok_or_else(|| CoreError::backend(not_found_message()))?;
        let argv = args::one_shot_args(q.model.as_deref(), &q.system_hint);
        let env = args::advisor_off(None).into_iter().collect();
        let started = process::spawn(&bin, argv, &q.workspace, env).await?;
        crate::adapter::collect_side_answer(started, &q.prompt, q.timeout)
            .await
            .map_err(|e| {
                let msg = e.to_string();
                if is_login_error(&msg) {
                    CoreError::backend(login_message(&msg))
                } else {
                    e
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_status_is_read_from_its_json() {
        // Claude Code 2.1.302 without credentials (exit code 1).
        let out = r#"{
  "loggedIn": false,
  "authMethod": "none",
  "apiProvider": "firstParty",
  "analyticsDisabled": false
}"#;
        assert_eq!(parse_auth_status(out), Some(false));
        assert_eq!(
            parse_auth_status(r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}"#),
            Some(true)
        );
        // A third-party provider, an older CLI's usage text, nothing at all: unknown.
        assert_eq!(parse_auth_status(r#"{"loggedIn":false,"apiProvider":"bedrock"}"#), None);
        assert_eq!(parse_auth_status("error: unknown command 'auth'"), None);
        assert_eq!(parse_auth_status(""), None);
        assert!(login_required_message().contains("/login"));
    }
}
