//! Command line and generated config files for one Claude Code process.

use std::path::{Path, PathBuf};

use driver_proto::transport::BRIDGE_SECRET_ENV;
use serde_json::json;

use crate::adapter::SessionSpec;
use crate::error::CoreResult;
use crate::project::write_atomic;
use crate::util;

/// Name of the MCP server the bridge registers as, and the permission tool.
pub const MCP_SERVER_NAME: &str = "driver";
pub const PERMISSION_TOOL: &str = "permission_prompt";

/// `mcp__driver__permission_prompt`.
pub fn permission_tool_flag() -> String {
    format!("mcp__{MCP_SERVER_NAME}__{PERMISSION_TOOL}")
}

/// The generated command line (without the executable) and the files written for it.
#[derive(Clone, Debug)]
pub struct Invocation {
    pub args: Vec<String>,
    pub mcp_config: PathBuf,
    pub settings: Option<PathBuf>,
    /// Runs with `--permission-mode auto` (the classifier option).
    pub classifier: bool,
    /// Why the classifier option was asked for but not used.
    pub notice: Option<String>,
}

/// MCP config that starts `driver-core mcp-bridge` for this session.
pub fn mcp_config(spec: &SessionSpec) -> serde_json::Value {
    json!({
        "mcpServers": {
            MCP_SERVER_NAME: {
                "type": "stdio",
                "command": util::slash(&spec.bridge.exe),
                "args": [
                    "mcp-bridge",
                    "--session", spec.session_id.as_str(),
                    "--socket", spec.bridge.socket,
                ],
                // Per-call wall-clock limit (ms). A permission prompt waits for the
                // user, so allow a day; the bridge also sends progress notifications.
                "timeout": 86_400_000u64,
                // The bridge's credential (the file is user-only, see `build`).
                "env": { BRIDGE_SECRET_ENV: spec.bridge.secret.expose() },
            }
        }
    })
}

fn write_json(path: &Path, v: &serde_json::Value) -> CoreResult<()> {
    write_atomic(path, &serde_json::to_string_pretty(v)?)
}

/// Build the command line. Writes `mcp.json` (and `settings.json` when the agreement
/// compiles to `--settings`) into the session directory: inline JSON on a Windows
/// command line is fragile, files are not.
pub fn build(spec: &SessionSpec) -> CoreResult<Invocation> {
    std::fs::create_dir_all(&spec.session_dir)?;
    let mut args: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
        "--verbose",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    match &spec.resume {
        Some(id) => {
            args.push("--resume".into());
            args.push(id.clone());
            if let Some(at) = spec.resume_at.as_deref().filter(|a| !a.is_empty()) {
                args.push("--resume-session-at".into());
                args.push(at.to_string());
            }
        }
        None => {
            args.push("--session-id".into());
            args.push(spec.session_id.to_string());
        }
    }
    if let Some(m) = spec.model.as_deref().filter(|m| !m.is_empty()) {
        args.push("--model".into());
        args.push(m.to_string());
    }
    if let Some(e) = spec.effort {
        args.push("--effort".into());
        args.push(e.as_str().into());
    }
    if let Some(a) = spec.advisor_model.as_deref().filter(|a| !a.is_empty()) {
        // Turns on the server-side advisor tool (hidden from `--help` in 2.1.x).
        args.push("--advisor".into());
        args.push(a.to_string());
    }

    // Permission flags compiled from the working agreement.
    let compiled = spec
        .compiled
        .backend_args
        .get("claude-code")
        .cloned()
        .unwrap_or_else(|| crate::agreement::claude_args(&spec.compiled));
    let mut settings_json: Option<serde_json::Value> = None;
    let mut it = compiled.into_iter();
    while let Some(a) = it.next() {
        if a == "--settings" {
            if let Some(json_text) = it.next() {
                settings_json = Some(serde_json::from_str(&json_text)?);
            }
        } else {
            args.push(a);
        }
    }

    // The classifier option: auto mode, with every deny and ask the CLI must still
    // enforce (`agreement::claude_classifier_rules`). Rule-based mode when the
    // agreement cannot be expressed that way.
    let mut classifier = false;
    let mut notice = None;
    if spec.permission_classifier {
        match crate::agreement::claude_classifier_rules(
            &spec.compiled,
            &spec.workspace,
            &spec.project_root,
            &spec.app_data,
        ) {
            Ok(extra) => {
                if let Some(i) = args.iter().position(|a| a == "--permission-mode") {
                    if i + 1 < args.len() {
                        args[i + 1] = "auto".into();
                    }
                } else {
                    args.push("--permission-mode".into());
                    args.push("auto".into());
                }
                merge_list(&mut args, "--disallowedTools", extra.deny);
                let s = settings_json.get_or_insert_with(|| json!({ "permissions": { "ask": [] } }));
                let ask = &mut s["permissions"]["ask"];
                if !ask.is_array() {
                    *ask = json!([]);
                }
                let list = ask.as_array_mut().expect("array");
                for a in extra.ask {
                    if !list.iter().any(|v| v == &serde_json::Value::String(a.clone())) {
                        list.push(serde_json::Value::String(a));
                    }
                }
                classifier = true;
            }
            Err(why) => {
                notice = Some(format!(
                    "Claude Code's classifier is off for this process: {why}. Asks go to the Inbox as usual."
                ));
            }
        }
    }

    // Protected app-data paths as absolute CLI rules, merged into `--disallowedTools`.
    let denies = crate::agreement::claude_appdata_denies(&spec.compiled, &spec.app_data);
    merge_list(&mut args, "--disallowedTools", denies);

    let mut settings = None;
    if let Some(v) = &settings_json {
        let p = spec.session_dir.join("settings.json");
        write_json(&p, v)?;
        args.push("--settings".into());
        args.push(util::slash(&p));
        settings = Some(p);
    }

    let mcp = spec.session_dir.join("mcp.json");
    // Holds the bridge secret: user-only like the token file.
    crate::auth::write_private(&mcp, &serde_json::to_string_pretty(&mcp_config(spec))?)?;
    args.push("--mcp-config".into());
    args.push(util::slash(&mcp));
    if !spec.inherit_user_mcp {
        // Only the servers from `--mcp-config`: the user's own (global and project)
        // MCP servers are not started.
        args.push("--strict-mcp-config".into());
    }
    args.push("--permission-prompt-tool".into());
    args.push(permission_tool_flag());

    if let Some(p) = spec
        .append_system_prompt
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        args.push("--append-system-prompt".into());
        args.push(p.to_string());
    }
    Ok(Invocation {
        args,
        mcp_config: mcp,
        settings,
        classifier,
        notice,
    })
}

/// Add `items` to the values of a variadic `flag` (creating it), without duplicates.
fn merge_list(args: &mut Vec<String>, flag: &str, items: Vec<String>) {
    if items.is_empty() {
        return;
    }
    match args.iter().position(|a| a == flag) {
        Some(i) => {
            let end = args[i + 1..]
                .iter()
                .position(|a| a.starts_with("--"))
                .map_or(args.len(), |j| i + 1 + j);
            let fresh: Vec<String> = {
                let mut seen: std::collections::HashSet<&String> = args[i + 1..end].iter().collect();
                items.iter().filter(|s| seen.insert(s)).cloned().collect()
            };
            args.splice(end..end, fresh);
        }
        None => {
            let mut seen = std::collections::HashSet::new();
            let fresh: Vec<String> = items.into_iter().filter(|s| seen.insert(s.clone())).collect();
            args.push(flag.into());
            args.extend(fresh);
        }
    }
}

// ---------------------------------------------------------------------- /btw

/// Tools a side question may use: reading and searching, nothing that changes files
/// or runs commands.
pub const BTW_TOOLS: &str = "Read,Grep,Glob";

/// Appended to the system prompt of a side question.
pub const BTW_SYSTEM_HINT: &str = "The user is asking a quick side question about this \
     conversation. Answer the side question briefly; do not change anything (no edits, no \
     commands), and do not continue the task.";

/// Environment for a session's `claude` process.
///
/// On `--resume` the CLI is told that the user is resuming
/// (`CLAUDE_CODE_RESUME_REASON=user_resume`) and that a turn cut off in the middle (the
/// process died while a tool ran) may be picked up again
/// (`CLAUDE_CODE_RESUME_INTERRUPTED_TURN=1`). The CLI then answers the cut-off turn and
/// the new message in one turn and stamps `resume_reason` on the result. A turn the
/// user interrupted, or a finished one, is not run again.
///
/// The exception is a transcript whose last message is the CLI's own `<synthetic>`
/// assistant row (a failed request: unknown model, API error). With the flag set the
/// CLI re-sends the failed prompt as an extra turn before the new message, so the flag
/// is left out there.
///
/// `MCP_CONNECTION_NONBLOCKING=0` (wait for every MCP server before the first turn) is
/// deliberately not set: it waits for the user's claude.ai connectors too, about 3 s on
/// each resume, and no failed first call to the bridge has been seen without it.
///
/// Without an advisor model the advisor tool is switched off ([`ADVISOR_OFF_ENV`]).
pub fn spawn_env(spec: &SessionSpec) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = advisor_off(spec.advisor_model.as_deref()).into_iter().collect();
    let Some(id) = spec.resume.as_deref() else {
        return env;
    };
    let failed = transcript_path(&spec.workspace, id).is_some_and(|p| ends_in_failed_request(&p));
    if !failed {
        env.push(("CLAUDE_CODE_RESUME_INTERRUPTED_TURN".into(), "1".into()));
        env.push(("CLAUDE_CODE_RESUME_REASON".into(), "user_resume".into()));
    }
    env
}

/// Switches the CLI's advisor tool off for one process. Leaving out `--advisor` is not
/// enough: the CLI then takes the model the user saved with `/advisor` (`advisorModel`
/// in their settings), so "no advisor" in Driver would still consult one. `--settings
/// {"advisorModel": ""}` does not help either: an empty name picks the CLI's default
/// advisor. The process spawner removes an inherited value first, so Driver's choice
/// always decides.
pub const ADVISOR_OFF_ENV: &str = "CLAUDE_CODE_DISABLE_ADVISOR_TOOL";

/// The environment entry that turns the advisor off when `advisor` names no model.
pub fn advisor_off(advisor: Option<&str>) -> Option<(String, String)> {
    advisor.filter(|a| !a.trim().is_empty()).is_none().then(|| (ADVISOR_OFF_ENV.to_string(), "1".to_string()))
}

/// `<config>/projects/<encoded workspace>/<id>.jsonl`, else the first project folder
/// that holds `<id>.jsonl` (the CLI shortens very long folder names).
fn transcript_path(workspace: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    let projects = driver_audit::history::claude_config_dir()?.join("projects");
    let file = format!("{id}.jsonl");
    let ws = workspace.to_string_lossy();
    let ws = ws.strip_prefix(r"\\?\").unwrap_or(&ws);
    let direct = projects
        .join(driver_audit::history::encode_project_path(ws.trim_end_matches(['/', '\\'])))
        .join(&file);
    if direct.is_file() {
        return Some(direct);
    }
    std::fs::read_dir(&projects)
        .ok()?
        .flatten()
        .map(|e| e.path().join(&file))
        .find(|p| p.is_file())
}

/// The transcript's last conversation row (`user` or `assistant`, not a sidechain) is
/// an assistant message with `"model":"<synthetic>"`. Only the tail is read; rows the
/// CLI appends after it (`last-prompt`, `cost-state`, ...) are skipped.
fn ends_in_failed_request(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    for tail in [64 * 1024u64, 1024 * 1024] {
        let start = len.saturating_sub(tail);
        let mut buf = Vec::new();
        if f.seek(SeekFrom::Start(start)).is_err() || f.read_to_end(&mut buf).is_err() {
            return false;
        }
        let text = String::from_utf8_lossy(&buf);
        let mut lines: Vec<&str> = text.lines().collect();
        if start > 0 && !lines.is_empty() {
            lines.remove(0); // cut in the middle
        }
        for line in lines.iter().rev() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let kind = v.get("type").and_then(|t| t.as_str());
            if !matches!(kind, Some("user" | "assistant")) || v.get("isSidechain") == Some(&json!(true)) {
                continue;
            }
            return kind == Some("assistant")
                && v.pointer("/message/model").and_then(|m| m.as_str()) == Some("<synthetic>");
        }
        if start == 0 {
            break;
        }
    }
    false
}

/// Command line for a `/btw` side question: a throwaway fork of the conversation
/// (`--fork-session --no-session-persistence`, so the session's own transcript is not
/// touched and nothing is saved), read-only tools, no MCP servers (so no bridge and no
/// permission prompt tool: anything else is refused), the session's model. The question
/// is sent on stdin as one stream-json user message.
pub fn btw_args(backend_session_id: &str, model: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
        "--verbose",
        "--resume",
        backend_session_id,
        "--fork-session",
        "--no-session-persistence",
        "--tools",
        BTW_TOOLS,
        "--strict-mcp-config",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if let Some(m) = model.filter(|m| !m.is_empty()) {
        args.push("--model".into());
        args.push(m.to_string());
    }
    args.push("--append-system-prompt".into());
    args.push(BTW_SYSTEM_HINT.into());
    args
}

/// Command line for a one-off read-only request (the review guide): a fresh
/// conversation that is not saved (`--no-session-persistence`), the side question's
/// read-only tools, no MCP servers, and `system_hint` added to the system prompt. The
/// prompt is sent on stdin as one stream-json user message.
pub fn one_shot_args(model: Option<&str>, system_hint: &str) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
        "--verbose",
        "--no-session-persistence",
        "--tools",
        BTW_TOOLS,
        "--strict-mcp-config",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if let Some(m) = model.filter(|m| !m.is_empty()) {
        args.push("--model".into());
        args.push(m.to_string());
    }
    if !system_hint.is_empty() {
        args.push("--append-system-prompt".into());
        args.push(system_hint.into());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::BridgeSpec;
    use driver_proto::{Preset, WorkingAgreement};

    fn spec(dir: &Path, preset: Preset, resume: Option<&str>) -> SessionSpec {
        let compiled =
            crate::agreement::compile(&WorkingAgreement::default(), Some(preset), None, None);
        SessionSpec {
            session_id: "11111111-2222-3333-4444-555555555555".into(),
            project_id: "p-1".into(),
            workspace: dir.to_path_buf(),
            model: Some("haiku".into()),
            effort: None,
            advisor_model: None,
            compiled,
            append_system_prompt: Some("Work in the worktree.".into()),
            bridge: BridgeSpec {
                secret: crate::auth::Secret::new("s3cret"),
                exe: PathBuf::from("C:/x/driver-core.exe"),
                socket: "sock".into(),
            },
            session_dir: dir.join("s"),
            app_data: PathBuf::from("C:/data/agentic-driver"),
            resume: resume.map(str::to_string),
            resume_at: None,
            inherit_user_mcp: true,
            permission_classifier: false,
            project_root: dir.to_path_buf(),
        }
    }

    #[test]
    fn failed_request_is_found_at_the_transcript_tail() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        let user = r#"{"type":"user","message":{"role":"user","content":"Reply with ONE"}}"#;
        let failed = r#"{"type":"assistant","message":{"model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"There's an issue with the selected model"}]},"isApiErrorMessage":true}"#;
        let ok = r#"{"type":"assistant","message":{"model":"claude-haiku-5-5","role":"assistant","content":[{"type":"text","text":"ONE"}]}}"#;
        let side = r#"{"type":"assistant","isSidechain":true,"message":{"model":"claude-haiku-5-5","content":[]}}"#;
        let meta = r#"{"type":"last-prompt"}
{"type":"cost-state"}"#;
        let write = |rows: &[&str]| std::fs::write(&p, rows.join("\n") + "\n").unwrap();
        write(&[user, failed, meta]);
        assert!(ends_in_failed_request(&p));
        write(&[user, failed, side, meta]);
        assert!(ends_in_failed_request(&p));
        write(&[user, failed, user, ok, meta]);
        assert!(!ends_in_failed_request(&p));
        write(&[user]);
        assert!(!ends_in_failed_request(&p));
        // a long transcript: only the tail is read, the cut first line is ignored
        let filler = format!(r#"{{"type":"user","message":{{"content":"{}"}}}}"#, "x".repeat(200 * 1024));
        write(&[&filler, user, failed, meta]);
        assert!(ends_in_failed_request(&p));
        assert!(!ends_in_failed_request(&dir.path().join("missing.jsonl")));
    }

    #[test]
    fn resume_sets_resume_env_and_waits_for_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = spawn_env(&spec(dir.path(), Preset::Pair, None));
        assert!(fresh.iter().all(|(k, _)| !k.starts_with("CLAUDE_CODE_RESUME")), "{fresh:?}");
        // no transcript found: resume as interrupted
        let env = spawn_env(&spec(dir.path(), Preset::Pair, Some("no-such-session-0000")));
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("MCP_CONNECTION_NONBLOCKING"), None);
        assert_eq!(get("CLAUDE_CODE_RESUME_INTERRUPTED_TURN"), Some("1"));
        assert_eq!(get("CLAUDE_CODE_RESUME_REASON"), Some("user_resume"));
        assert!(transcript_path(dir.path(), "../x").is_none());
    }

    /// Values of a variadic flag.
    fn values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        match args.iter().position(|a| a == flag) {
            Some(i) => args[i + 1..]
                .iter()
                .take_while(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect(),
            None => Vec::new(),
        }
    }

    fn asks(inv: &Invocation) -> Vec<String> {
        let s: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(inv.settings.as_ref().expect("settings")).unwrap(),
        )
        .unwrap();
        s["permissions"]["ask"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn classifier_is_off_by_default() {
        let d = tempfile::tempdir().unwrap();
        for preset in [Preset::Pair, Preset::Implementer, Preset::Advisor, Preset::Reviewer] {
            let inv = build(&spec(d.path(), preset, None)).unwrap();
            assert!(!inv.classifier);
            assert!(inv.notice.is_none());
            assert!(!values(&inv.args, "--permission-mode").contains(&"auto"));
        }
    }

    #[test]
    fn classifier_implementer_keeps_every_deny_and_ask() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("checkout");
        let mut sp = spec(&d.path().join("wt"), Preset::Implementer, None);
        sp.permission_classifier = true;
        sp.project_root = root.clone();
        // A user deny on a relative path and one on the shell.
        let mut a = WorkingAgreement::default();
        a.rules.push(driver_proto::PermissionRule {
            action: driver_proto::RuleAction::Deny,
            tool: "@edit".into(),
            pattern: Some("secrets/**".into()),
            reason: None,
            source: driver_proto::RuleSource::User,
        });
        a.rules.push(driver_proto::PermissionRule {
            action: driver_proto::RuleAction::Deny,
            tool: "@shell".into(),
            pattern: Some("rm -rf:*".into()),
            reason: None,
            source: driver_proto::RuleSource::User,
        });
        sp.compiled = crate::agreement::compile(&a, Some(Preset::Implementer), None, None);
        let inv = build(&sp).unwrap();
        assert!(inv.classifier);
        assert!(inv.notice.is_none());
        assert_eq!(values(&inv.args, "--permission-mode"), vec!["auto"]);
        assert_eq!(inv.args.iter().filter(|a| *a == "--permission-mode").count(), 1);
        assert_eq!(inv.args.iter().filter(|a| *a == "--disallowedTools").count(), 1);
        let denied = values(&inv.args, "--disallowedTools");
        let root_cli = crate::agreement::claude_abs_path(&root);
        for want in [
            // Rule-mode denies stay.
            "Edit(.driver/project.toml)".to_string(),
            "Bash(*core.token*)".to_string(),
            "Read(//c/data/agentic-driver/core.token)".to_string(),
            "Edit(//c/data/agentic-driver/projects/**)".to_string(),
            "Bash(rm -rf:*)".to_string(),
            "Edit(secrets/**)".to_string(),
            // Classifier extras.
            "PowerShell(*core.token*)".to_string(),
            "PowerShell(rm -rf:*)".to_string(),
            format!("Edit({root_cli}/.driver/project.toml)"),
            format!("Edit({root_cli}/secrets/**)"),
        ] {
            assert!(denied.contains(&want.as_str()), "missing deny {want} in {denied:?}");
        }
        let mut seen = std::collections::HashSet::new();
        assert!(denied.iter().all(|d| seen.insert(*d)), "no duplicate denies");
        let ask = asks(&inv);
        for want in [
            "Bash(git push:*)",
            "PowerShell(git push:*)",
            "Edit",
            "Write",
            "MultiEdit",
            "NotebookEdit",
        ] {
            assert!(ask.iter().any(|a| a == want), "missing ask {want} in {ask:?}");
        }
        // Still routed through the bridge; allows unchanged.
        assert!(inv
            .args
            .join(" ")
            .contains("--permission-prompt-tool mcp__driver__permission_prompt"));
        assert!(values(&inv.args, "--allowedTools").contains(&"Bash(git add:*)"));
    }

    #[test]
    fn classifier_pair_in_checkout() {
        let d = tempfile::tempdir().unwrap();
        let mut sp = spec(d.path(), Preset::Pair, None);
        sp.permission_classifier = true;
        let inv = build(&sp).unwrap();
        assert!(inv.classifier);
        assert_eq!(values(&inv.args, "--permission-mode"), vec!["auto"]);
        // Same root and workspace: no absolute duplicates of relative rules.
        let denied = values(&inv.args, "--disallowedTools");
        assert!(denied.contains(&"Edit(.driver/project.toml)"));
        assert!(!denied.iter().any(|d| d.starts_with("Edit(//") && d.ends_with(".driver/project.toml)")));
        assert!(asks(&inv).iter().any(|a| a == "Edit"));
    }

    #[test]
    fn classifier_falls_back_when_a_deny_cannot_be_expressed() {
        let d = tempfile::tempdir().unwrap();
        let mut sp = spec(d.path(), Preset::Implementer, None);
        sp.permission_classifier = true;
        let mut a = WorkingAgreement::default();
        a.rules.push(driver_proto::PermissionRule {
            action: driver_proto::RuleAction::Deny,
            tool: "@read".into(),
            pattern: Some("src/*.{pem,key}".into()),
            reason: None,
            source: driver_proto::RuleSource::User,
        });
        sp.compiled = crate::agreement::compile(&a, Some(Preset::Implementer), None, None);
        let inv = build(&sp).unwrap();
        assert!(!inv.classifier);
        assert_eq!(values(&inv.args, "--permission-mode"), vec!["acceptEdits"]);
        let n = inv.notice.expect("notice");
        assert!(n.contains("src/*.{pem,key}"), "{n}");
        assert!(n.contains("Inbox"), "{n}");
    }

    #[test]
    fn auto_rejection_is_explained() {
        let e = "Error: option '--permission-mode <mode>' argument 'auto' is invalid. Allowed choices are acceptEdits, bypassPermissions, default, plan.".to_string();
        let m = super::super::process::explain_exit(e.clone());
        assert!(m.starts_with("This Claude Code version does not offer auto mode"));
        assert!(m.ends_with(&e));
        assert_eq!(super::super::process::explain_exit("boom".into()), "boom");
    }

    #[test]
    fn implementer_args() {
        let d = tempfile::tempdir().unwrap();
        let inv = build(&spec(d.path(), Preset::Implementer, None)).unwrap();
        let a = inv.args.join(" ");
        assert!(
            a.starts_with("-p --output-format stream-json --input-format stream-json --verbose")
        );
        assert!(a.contains("--session-id 11111111-2222-3333-4444-555555555555"));
        assert!(a.contains("--model haiku"));
        assert!(a.contains("--permission-mode acceptEdits"));
        assert!(a.contains("--permission-prompt-tool mcp__driver__permission_prompt"));
        assert_eq!(
            inv.args
                .iter()
                .filter(|a| *a == "--disallowedTools")
                .count(),
            1
        );
        let i = inv
            .args
            .iter()
            .position(|a| a == "--disallowedTools")
            .unwrap();
        let denied: Vec<&String> = inv.args[i + 1..]
            .iter()
            .take_while(|a| !a.starts_with("--"))
            .collect();
        assert!(denied.iter().any(|a| *a == "Edit(.driver/project.toml)"));
        assert!(denied
            .iter()
            .any(|a| *a == "Read(//c/data/agentic-driver/core.token)"));
        let mcp: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&inv.mcp_config).unwrap()).unwrap();
        assert_eq!(mcp["mcpServers"]["driver"]["args"][0], "mcp-bridge");
        assert_eq!(
            mcp["mcpServers"]["driver"]["args"][2],
            "11111111-2222-3333-4444-555555555555"
        );
        assert_eq!(
            mcp["mcpServers"]["driver"]["env"]["DRIVER_BRIDGE_SECRET"],
            "s3cret"
        );
        // Remote git commands stay `ask`, compiled into `--settings`.
        let s: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(inv.settings.unwrap()).unwrap()).unwrap();
        assert!(s["permissions"]["ask"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "Bash(git push:*)"));
        assert!(!a.contains("--strict-mcp-config"), "user MCP servers are inherited");
    }

    #[test]
    fn effort_flag_only_when_set() {
        let d = tempfile::tempdir().unwrap();
        let mut sp = spec(d.path(), Preset::Pair, Some("abc"));
        let a = build(&sp).unwrap().args.join(" ");
        assert!(!a.contains("--effort"), "no flag: the CLI's default effort");
        sp.effort = Some(driver_proto::Effort::Xhigh);
        let a = build(&sp).unwrap().args.join(" ");
        assert!(a.contains("--resume abc"));
        assert!(a.contains("--model haiku --effort xhigh"));
    }

    #[test]
    fn no_advisor_switches_the_tool_off() {
        // The CLI would otherwise use the model saved with `/advisor`.
        let dir = tempfile::tempdir().unwrap();
        let mut sp = spec(dir.path(), Preset::Pair, None);
        let off = |env: &[(String, String)]| env.iter().any(|(k, v)| k == ADVISOR_OFF_ENV && v == "1");
        assert!(off(&spawn_env(&sp)), "no advisor: off");
        sp.advisor_model = Some(" ".into());
        assert!(off(&spawn_env(&sp)), "blank advisor: off");
        sp.advisor_model = Some("fable".into());
        assert!(!off(&spawn_env(&sp)), "an advisor is picked: left on");
        sp.resume = Some("no-such-session-0000".into());
        sp.advisor_model = None;
        let env = spawn_env(&sp);
        assert!(off(&env) && env.iter().any(|(k, _)| k == "CLAUDE_CODE_RESUME_REASON"), "{env:?}");
    }

    #[test]
    fn advisor_flag_only_when_set() {
        let d = tempfile::tempdir().unwrap();
        let mut sp = spec(d.path(), Preset::Pair, None);
        let a = build(&sp).unwrap().args.join(" ");
        assert!(!a.contains("--advisor"), "no advisor by default");
        sp.advisor_model = Some(String::new());
        assert!(!build(&sp).unwrap().args.join(" ").contains("--advisor"));
        sp.advisor_model = Some("fable".into());
        let a = build(&sp).unwrap().args.join(" ");
        assert!(a.contains("--model haiku --advisor fable"), "{a}");
    }

    #[test]
    fn strict_mcp_config_when_not_inheriting() {
        let d = tempfile::tempdir().unwrap();
        let mut sp = spec(d.path(), Preset::Advisor, None);
        sp.inherit_user_mcp = false;
        let inv = build(&sp).unwrap();
        let i = inv.args.iter().position(|a| a == "--mcp-config").unwrap();
        assert_eq!(inv.args[i + 2], "--strict-mcp-config");
    }

    #[test]
    fn pair_writes_settings_and_resumes() {
        let d = tempfile::tempdir().unwrap();
        let inv = build(&spec(d.path(), Preset::Pair, Some("abc"))).unwrap();
        let a = inv.args.join(" ");
        assert!(a.contains("--resume abc"));
        assert!(!a.contains("--session-id"));
        assert!(!a.contains("--resume-session-at"));
        assert!(a.contains("--permission-mode default"));
        // "Edit from here": resume at a message.
        let mut sp = spec(d.path(), Preset::Pair, Some("abc"));
        sp.resume_at = Some("4a6f-uuid".into());
        let a = build(&sp).unwrap().args.join(" ");
        assert!(a.contains("--resume abc --resume-session-at 4a6f-uuid"));
        let s: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(inv.settings.unwrap()).unwrap()).unwrap();
        assert!(s["permissions"]["ask"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "Edit"));
    }

    #[test]
    fn one_shots_are_read_only_fresh_and_unsaved() {
        let a = one_shot_args(Some("haiku"), "hint");
        let has = |s: &str| a.iter().any(|x| x == s);
        assert!(has("--no-session-persistence") && has("--strict-mcp-config"));
        assert!(!has("--resume") && !has("--fork-session"));
        let at = |s: &str| a.iter().position(|x| x == s).unwrap();
        assert_eq!(a[at("--tools") + 1], BTW_TOOLS);
        assert_eq!(a[at("--model") + 1], "haiku");
        assert_eq!(a[at("--append-system-prompt") + 1], "hint");
        assert!(!one_shot_args(None, "").iter().any(|x| x == "--model" || x == "--append-system-prompt"));
    }

    #[test]
    fn btw_forks_read_only_without_mcp() {
        let a = btw_args("abc-123", Some("haiku"));
        let pos = |f: &str| a.iter().position(|x| x == f);
        assert_eq!(a[pos("--resume").unwrap() + 1], "abc-123");
        assert!(pos("--fork-session").is_some());
        assert!(pos("--no-session-persistence").is_some());
        assert!(pos("--strict-mcp-config").is_some());
        assert_eq!(a[pos("--tools").unwrap() + 1], "Read,Grep,Glob");
        assert_eq!(a[pos("--model").unwrap() + 1], "haiku");
        assert!(a[pos("--append-system-prompt").unwrap() + 1].contains("do not change anything"));
        for absent in ["--mcp-config", "--permission-prompt-tool", "--session-id", "--settings"] {
            assert!(pos(absent).is_none(), "{absent} in {a:?}");
        }
        assert!(btw_args("x", Some("")).iter().all(|x| x != "--model"));
        assert!(btw_args("x", None).iter().all(|x| x != "--model"));
    }
}
