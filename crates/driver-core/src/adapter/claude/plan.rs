//! Plan limits (`usage.limits`): a short-lived `claude -p` process in stream-json mode is
//! asked `initialize`, then `get_usage`, and killed. No user message is sent, so no model
//! call is made. The CLI answers from its own login; the core never reads credentials or
//! calls the service itself.
//!
//! The answer carries `rate_limits.limits[]` (kind, percent, resets_at, severity, scope)
//! and, on older versions, only `rate_limits.five_hour` / `seven_day` with
//! `utilization`. Every field is optional; unknown ones are ignored.

use std::path::Path;
use std::time::Duration;

use driver_proto::methods::{PlanLimit, UsageLimits};
use driver_proto::BackendId;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::error::{CoreError, CoreResult};
use crate::util;

/// How long the whole exchange may take.
pub const PLAN_TIMEOUT: Duration = Duration::from_secs(25);

/// Ask the CLI at `bin` for the account's plan limits.
pub async fn fetch(bin: &Path) -> CoreResult<UsageLimits> {
    let response = tokio::time::timeout(PLAN_TIMEOUT, ask(bin))
        .await
        .map_err(|_| CoreError::backend("Claude Code did not report its usage in time"))??;
    Ok(parse(&response, util::now()))
}

/// Run the exchange; returns the `get_usage` response object.
async fn ask(bin: &Path) -> CoreResult<Value> {
    // A neutral folder: no project settings, hooks or MCP servers are picked up.
    let cwd = std::env::temp_dir();
    let mut cmd = util::tokio_command(bin);
    cmd.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--strict-mcp-config",
        "--no-session-persistence",
        "--model",
        "haiku",
    ])
    .current_dir(&cwd)
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null())
    .env_remove("CLAUDECODE")
    .env_remove("CLAUDE_CODE_ENTRYPOINT")
    .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| CoreError::backend(format!("cannot start {}: {e}", bin.display())))?;
    let mut stdin = child.stdin.take().ok_or_else(|| CoreError::backend("no stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| CoreError::backend("no stdout"))?;
    let mut lines = BufReader::new(stdout).lines();
    let result = async {
        for (id, subtype) in [("init", "initialize"), ("usage", "get_usage")] {
            let line = format!(
                "{}\n",
                json!({"type": "control_request", "request_id": id, "request": {"subtype": subtype}})
            );
            stdin
                .write_all(line.as_bytes())
                .await
                .map_err(|e| CoreError::backend(format!("Claude Code closed its input: {e}")))?;
            stdin.flush().await.ok();
            loop {
                let Some(l) = lines
                    .next_line()
                    .await
                    .map_err(|e| CoreError::backend(e.to_string()))?
                else {
                    return Err(CoreError::backend("Claude Code exited before reporting its usage"));
                };
                let Ok(v) = serde_json::from_str::<Value>(&l) else { continue };
                let r = &v["response"];
                if v["type"] != "control_response" || r["request_id"] != id {
                    continue;
                }
                if r["subtype"] == "error" {
                    let why = r["error"].as_str().unwrap_or("an error").to_string();
                    return Err(CoreError::backend(format!("Claude Code cannot report usage: {why}")));
                }
                if id == "usage" {
                    return Ok(r["response"].clone());
                }
                break;
            }
        }
        Err(CoreError::backend("no usage response"))
    }
    .await;
    let _ = child.start_kill();
    result
}

/// The `get_usage` response as [`UsageLimits`] (`fetched_at`: when it was asked).
pub fn parse(r: &Value, fetched_at: String) -> UsageLimits {
    let plan = r["subscription_type"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let mut out = UsageLimits {
        backend: BackendId::claude_code(),
        available: false,
        reason: None,
        plan,
        limits: Vec::new(),
        fetched_at,
    };
    let rl = &r["rate_limits"];
    if r["rate_limits_available"] == false || !rl.is_object() {
        out.reason = Some(
            "Claude Code reports no plan limits for this login (an API key or another provider has none)".into(),
        );
        return out;
    }
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    if let Some(list) = rl["limits"].as_array().filter(|l| !l.is_empty()) {
        for l in list {
            let Some(percent) = l["percent"].as_f64().or_else(|| l["utilization"].as_f64()) else {
                continue;
            };
            let kind = text(&l["kind"]).unwrap_or_else(|| "limit".into());
            let model = text(&l["scope"]["model"]["display_name"]);
            out.limits.push(PlanLimit {
                label: label(&kind, model.as_deref()),
                kind,
                percent: percent.clamp(0.0, 100.0),
                resets_at: text(&l["resets_at"]),
                severity: text(&l["severity"]),
            });
        }
    } else {
        // Older versions: the named windows only.
        for (key, kind) in [
            ("five_hour", "session"),
            ("seven_day", "weekly_all"),
            ("seven_day_opus", "weekly_opus"),
            ("seven_day_sonnet", "weekly_sonnet"),
        ] {
            let w = &rl[key];
            let Some(percent) = w["utilization"].as_f64() else { continue };
            out.limits.push(PlanLimit {
                label: label(kind, None),
                kind: kind.into(),
                percent: percent.clamp(0.0, 100.0),
                resets_at: text(&w["resets_at"]),
                severity: None,
            });
        }
    }
    out.available = !out.limits.is_empty();
    if !out.available {
        out.reason = Some("Claude Code reported no limits".into());
    }
    out
}

/// A limit's name for people.
fn label(kind: &str, model: Option<&str>) -> String {
    match (kind, model) {
        ("session", _) => "Current session".into(),
        ("weekly_all", _) => "This week, all models".into(),
        ("weekly_opus", _) => "This week, Opus".into(),
        ("weekly_sonnet", _) => "This week, Sonnet".into(),
        (_, Some(m)) if kind.starts_with("weekly") => format!("This week, {m}"),
        (_, Some(m)) => format!("{}, {m}", kind.replace('_', " ")),
        _ => kind.replace('_', " "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude/get-usage.json");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        v["response"]["response"].clone()
    }

    #[test]
    fn limits_are_read_from_the_list() {
        let u = parse(&fixture(), "t".into());
        assert!(u.available);
        assert_eq!(u.plan.as_deref(), Some("max"));
        let rows: Vec<(&str, &str, f64)> =
            u.limits.iter().map(|l| (l.kind.as_str(), l.label.as_str(), l.percent)).collect();
        assert_eq!(
            rows,
            [
                ("session", "Current session", 37.0),
                ("weekly_all", "This week, all models", 12.0),
                ("weekly_scoped", "This week, Fable", 3.0),
            ]
        );
        assert_eq!(u.limits[0].resets_at.as_deref(), Some("2026-01-15T17:50:00.303392+00:00"));
        assert_eq!(u.limits[0].severity.as_deref(), Some("normal"));
    }

    #[test]
    fn older_answers_and_api_keys() {
        let mut r = fixture();
        r["rate_limits"]["limits"] = Value::Null;
        let u = parse(&r, "t".into());
        let kinds: Vec<&str> = u.limits.iter().map(|l| l.kind.as_str()).collect();
        assert_eq!(kinds, ["session", "weekly_all"]);
        assert_eq!(u.limits[1].percent, 12.0);

        let u = parse(&json!({"subscription_type": null, "rate_limits_available": false, "rate_limits": null}), "t".into());
        assert!(!u.available && u.reason.is_some() && u.limits.is_empty());
        let u = parse(&json!({}), "t".into());
        assert!(!u.available);
    }

    /// Asks the installed CLI (no model call). Run with `--ignored`.
    #[tokio::test]
    #[ignore]
    async fn real_cli_reports_limits() {
        let bin = super::super::ClaudeAdapter::new(None).bin().expect("claude installed");
        let u = fetch(&bin).await.unwrap();
        println!("{u:?}");
        assert!(u.available, "{u:?}");
    }
}
