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

    // Permission flags compiled from the working agreement.
    let compiled = spec
        .compiled
        .backend_args
        .get("claude-code")
        .cloned()
        .unwrap_or_else(|| crate::agreement::claude_args(&spec.compiled));
    let mut settings = None;
    let mut it = compiled.into_iter();
    while let Some(a) = it.next() {
        if a == "--settings" {
            if let Some(json_text) = it.next() {
                let v: serde_json::Value = serde_json::from_str(&json_text)?;
                let p = spec.session_dir.join("settings.json");
                write_json(&p, &v)?;
                args.push("--settings".into());
                args.push(util::slash(&p));
                settings = Some(p);
            }
        } else {
            args.push(a);
        }
    }

    // Protected app-data paths as absolute CLI rules, merged into `--disallowedTools`.
    let denies = crate::agreement::claude_appdata_denies(&spec.compiled, &spec.app_data);
    if !denies.is_empty() {
        match args.iter().position(|a| a == "--disallowedTools") {
            Some(i) => {
                let end = args[i + 1..]
                    .iter()
                    .position(|a| a.starts_with("--"))
                    .map_or(args.len(), |j| i + 1 + j);
                args.splice(end..end, denies);
            }
            None => {
                args.push("--disallowedTools".into());
                args.extend(denies);
            }
        }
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
    })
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
            inherit_user_mcp: true,
        }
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
        assert!(a.contains("--permission-mode default"));
        let s: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(inv.settings.unwrap()).unwrap()).unwrap();
        assert!(s["permissions"]["ask"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "Edit"));
    }
}
