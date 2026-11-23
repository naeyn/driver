//! Fake external MCP servers for the mock core: one per state (connected, idle from the cache,
//! failed on a missing secret, switched off here, pending an agent's request).
//!
//! Secrets exist only as names here; the mock never keeps a value.

use std::collections::BTreeMap;

use super::types::*;
use super::mcp_secret_names;

fn tool(server: &str, name: &str, summary: &str, est: u32, read_only: bool) -> McpToolInfo {
    McpToolInfo { name: format!("mcp.{server}.{name}"), tool: name.into(), summary: summary.into(), est_tokens: est, read_only }
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// Stable fake fingerprint over the definition (the core hashes it the same way in spirit).
pub fn fingerprint(name: &str, t: &McpTransport) -> String {
    let text = format!("{name}{}", serde_json::to_string(t).unwrap_or_default());
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Every secret the definition references, with whether it is in `set`.
pub fn secrets(t: &McpTransport, set: &std::collections::BTreeSet<String>) -> Vec<McpSecret> {
    mcp_secret_names(t).into_iter().map(|name| McpSecret { set: set.contains(&name), name }).collect()
}

/// Tools a newly connected server offers (the mock has no real server to ask).
pub fn tools_for(server: &str) -> Vec<McpToolInfo> {
    vec![
        tool(server, "search", "Search the service.", 310, true),
        tool(server, "get", "Fetch one item by id.", 240, true),
        tool(server, "create", "Create an item.", 520, false),
    ]
}

/// Secrets the mock keychain starts with (names only).
pub fn secrets_set() -> std::collections::BTreeSet<String> {
    ["GITHUB_TOKEN", "PG_PASSWORD"].iter().map(|s| s.to_string()).collect()
}

#[allow(clippy::too_many_arguments)]
fn info(project_id: &str, name: &str, scope: McpScope, description: &str, transport: McpTransport, enabled: bool, state: McpState, tools: Vec<McpToolInfo>) -> McpServerInfo {
    let est_tokens = tools.iter().map(|t| t.est_tokens).sum();
    McpServerInfo {
        project_id: project_id.into(),
        name: name.into(),
        scope,
        description: description.into(),
        secrets: secrets(&transport, &secrets_set()),
        fingerprint: fingerprint(name, &transport),
        transport,
        enabled,
        state,
        error: None,
        tools,
        tools_cached: false,
        est_tokens,
        calls: 0,
        result_tokens: 0,
        requested_by: None,
        pid: None,
        stderr_tail: None,
        log: None,
        updated: "2026-11-21T15:20:00Z".into(),
    }
}

pub fn servers(project_id: &str, root: &str) -> Vec<McpServerInfo> {
    let mut github = info(
        project_id,
        "github",
        McpScope::Global,
        "Issues, pull requests and code search on GitHub.",
        McpTransport::Http { url: "https://api.githubcopilot.com/mcp/".into(), headers: map(&[("Authorization", "Bearer ${secret:GITHUB_TOKEN}")]) },
        true,
        McpState::Connected,
        vec![
            tool("github", "search_issues", "Search issues and pull requests.", 420, true),
            tool("github", "get_pull_request", "Get a pull request with its files.", 380, true),
            tool("github", "create_issue", "Open an issue.", 510, false),
            tool("github", "add_comment", "Comment on an issue or pull request.", 330, false),
        ],
    );
    github.calls = 12;
    github.result_tokens = 18_400;

    let mut postgres = info(
        project_id,
        "postgres",
        McpScope::Project,
        "Read-only queries against the local app database.",
        McpTransport::Stdio {
            command: "npx".into(),
            args: vec!["-y".into(), "@modelcontextprotocol/server-postgres".into(), "postgresql://app@localhost/app".into()],
            env: map(&[("PGPASSWORD", "${secret:PG_PASSWORD}")]),
            cwd: None,
        },
        true,
        McpState::Idle,
        vec![tool("postgres", "query", "Run a read-only SQL query.", 290, true)],
    );
    postgres.tools_cached = true;
    postgres.calls = 3;
    postgres.result_tokens = 2_100;
    postgres.log = Some(format!(r"{root}\..\agentic-driver\projects\mcp-logs\postgres.log"));

    let mut linear = info(
        project_id,
        "linear",
        McpScope::Project,
        "Linear issues of the team.",
        McpTransport::Stdio { command: "npx".into(), args: vec!["-y".into(), "linear-mcp".into()], env: map(&[("LINEAR_API_KEY", "${secret:LINEAR_API_KEY}")]), cwd: None },
        true,
        McpState::Error,
        Vec::new(),
    );
    linear.error = Some("secret LINEAR_API_KEY is not set (set it in Connections)".into());

    let sentry = info(
        project_id,
        "sentry",
        McpScope::Global,
        "Errors and releases from Sentry.",
        McpTransport::Http { url: "https://mcp.sentry.dev/mcp".into(), headers: map(&[("Authorization", "Bearer ${secret:SENTRY_TOKEN}")]) },
        false,
        McpState::Disabled,
        vec![tool("sentry", "search_issues", "Search Sentry issues.", 450, true), tool("sentry", "get_event", "One event with its stack trace.", 400, true)],
    );

    let mut browser = info(
        project_id,
        "playwright",
        McpScope::Project,
        "Drive a browser to check the web UI after a change.",
        McpTransport::Stdio { command: "npx".into(), args: vec!["-y".into(), "@playwright/mcp@latest".into(), "--headless".into()], env: BTreeMap::new(), cwd: None },
        true,
        McpState::Pending,
        Vec::new(),
    );
    browser.requested_by = Some(driver_proto::SessionId::new("s-3"));

    vec![github, postgres, linear, sentry, browser]
}

/// The inbox request of a pending server (what the user approves).
pub fn request(s: &McpServerInfo) -> Option<McpServerRequest> {
    (s.state == McpState::Pending).then(|| McpServerRequest {
        name: s.name.clone(),
        scope: s.scope,
        description: s.description.clone(),
        transport: s.transport.clone(),
        secrets: s.secrets.clone(),
        fingerprint: s.fingerprint.clone(),
    })
}
