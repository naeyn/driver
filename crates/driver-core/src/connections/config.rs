//! Where server definitions live, and what a project sees.
//!
//! Both files are in app data, not in the checkout: a definition runs a command or
//! sends credentials, and `.driver/` is writable by the agents.
//!
//! ```toml
//! # <appdata>/connections.toml (global; edited by hand or in Connections)
//! [mcp.github]
//! description = "GitHub"
//! [mcp.github.transport]
//! type = "http"
//! url = "https://api.githubcopilot.com/mcp/"
//! headers = { Authorization = "Bearer ${secret:GITHUB_TOKEN}" }
//!
//! # <appdata>/projects/<id>/connections.toml (this project; tamper-checked)
//! [globals]
//! github = false            # switch a global server off here (or on)
//! [mcp.files]
//! [mcp.files.transport]
//! type = "stdio"
//! command = "npx"
//! args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
//! ```
//!
//! A project server with the name of a global one shadows it. The project file is
//! tamper-checked like the plugin approvals (a copy and its hash in the event store; a
//! file changed behind the core's back is replaced by that copy, with an inbox notice),
//! because agent-added servers wait in it for approval. The global file is not: it is
//! the user's file outside every project.

use std::collections::BTreeMap;
use std::sync::Mutex;

use driver_proto::{McpScope, McpSecret, McpTransport, SessionId};
use serde::{Deserialize, Serialize};

use crate::app::{hash, App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::{inbox, project, secrets, util};

const KV_JSON: &str = "mcp.connections.json";
const KV_HASH: &str = "mcp.connections.hash";

/// Serializes read-modify-write of both files.
pub static FILES: Mutex<()> = Mutex::new(());

fn yes() -> bool {
    true
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One `[mcp.<name>]` table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Secret names an agent declared on top of the `${secret:..}` references.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    /// Added by an agent; waits for the user's approval.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<SessionId>,
    pub transport: McpTransport,
}

impl Entry {
    pub fn new(transport: McpTransport) -> Entry {
        Entry {
            description: String::new(),
            enabled: true,
            secrets: Vec::new(),
            pending: false,
            requested_by: None,
            transport,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct File {
    /// Project file only: global servers switched on or off in this project.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub globals: BTreeMap<String, bool>,
    #[serde(default)]
    pub mcp: BTreeMap<String, Entry>,
}

pub fn parse(text: &str) -> Result<File, String> {
    toml::from_str(text).map_err(|e| e.to_string())
}

pub fn render(f: &File) -> CoreResult<String> {
    toml::to_string(f).map_err(|e| CoreError::invalid_params(format!("cannot write connections: {e}")))
}

/// A server as one project sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct Server {
    pub name: String,
    pub scope: McpScope,
    pub entry: Entry,
    /// On in this project.
    pub enabled: bool,
}

impl Server {
    /// Every secret the definition needs: `${secret:..}` in env and header values,
    /// then declared ones.
    pub fn secret_names(&self) -> Vec<String> {
        let mut v = secret_names(&self.entry.transport);
        for s in &self.entry.secrets {
            if !v.contains(s) {
                v.push(s.clone());
            }
        }
        v
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.entry.transport, &self.secret_names())
    }

    pub fn secrets(&self) -> Vec<McpSecret> {
        self.secret_names()
            .into_iter()
            .map(|name| McpSecret {
                set: secrets::store().exists(&name).unwrap_or(false),
                name,
            })
            .collect()
    }
}

pub fn secret_names(t: &McpTransport) -> Vec<String> {
    let values: Vec<&String> = match t {
        McpTransport::Stdio { env, .. } => env.values().collect(),
        McpTransport::Http { headers, .. } => headers.values().collect(),
    };
    let mut v: Vec<String> = Vec::new();
    for val in values {
        for n in secrets::references(val) {
            if !v.contains(&n) {
                v.push(n);
            }
        }
    }
    v
}

/// Hash over what the user approves: the transport as written (placeholders, not
/// values) and the secret names.
pub fn fingerprint(t: &McpTransport, secret_names: &[String]) -> String {
    let text = serde_json::json!({"transport": t, "secrets": secret_names}).to_string();
    hash(&text)
}

/// Lowercase letters, digits, `-`, `_`; 1 to 64 characters, starting with a letter or
/// digit.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && n
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn valid_header(n: &str) -> bool {
    !n.is_empty()
        && n
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c))
}

/// Check a definition before saving it.
pub fn validate(name: &str, t: &McpTransport, declared: &[String]) -> CoreResult<()> {
    if !valid_name(name) {
        return Err(CoreError::invalid_params(format!(
            "invalid server name {name:?}: lowercase letters, digits, - and _ (at most 64)"
        )));
    }
    let no_secret = |what: &str, s: &str| -> CoreResult<()> {
        if s.contains("${secret:") {
            return Err(CoreError::invalid_params(format!(
                "{what} cannot use ${{secret:..}}; secrets go in env or header values"
            )));
        }
        Ok(())
    };
    let check_value = |what: &str, v: &str| -> CoreResult<()> {
        secrets::resolve(v, &|_| Ok(Some(String::new())))
            .map(|_| ())
            .map_err(|e| CoreError::invalid_params(format!("{what}: {e}")))
    };
    match t {
        McpTransport::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            if command.trim().is_empty() {
                return Err(CoreError::invalid_params("the command is empty"));
            }
            no_secret("the command", command)?;
            for a in args {
                no_secret("an argument", a)?;
            }
            if let Some(c) = cwd {
                no_secret("the working directory", c)?;
            }
            for (k, v) in env {
                if k.is_empty() || k.contains('=') || k.contains('\0') {
                    return Err(CoreError::invalid_params(format!(
                        "invalid environment variable name {k:?}"
                    )));
                }
                check_value(&format!("env {k}"), v)?;
            }
        }
        McpTransport::Http { url, headers } => {
            let u = url.trim();
            if !(u.starts_with("https://") || u.starts_with("http://")) {
                return Err(CoreError::invalid_params(
                    "the URL must start with https:// or http://",
                ));
            }
            no_secret("the URL", u)?;
            for (k, v) in headers {
                if !valid_header(k) {
                    return Err(CoreError::invalid_params(format!("invalid header name {k:?}")));
                }
                if v.contains('\r') || v.contains('\n') {
                    return Err(CoreError::invalid_params(format!(
                        "header {k}: line breaks are not allowed"
                    )));
                }
                check_value(&format!("header {k}"), v)?;
            }
        }
    }
    for s in declared {
        if !secrets::valid_name(s) {
            return Err(CoreError::invalid_params(format!("invalid secret name {s:?}")));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// files

/// The global file. A missing file is empty; an invalid one is an error.
pub fn load_global(app: &App) -> CoreResult<File> {
    let path = app.paths.connections_global();
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text).map_err(|e| {
            CoreError::invalid_state(format!("{} is not valid: {e}", util::slash(&path)))
        }),
        Err(_) => Ok(File::default()),
    }
}

pub fn save_global(app: &App, f: &File) -> CoreResult<()> {
    let text = render(f)?;
    project::write_atomic(&app.paths.connections_global(), &text)
}

/// The project file, tamper-checked.
pub fn load_project(app: &App, p: &ProjectCtx) -> File {
    let path = app.paths.connections_file(&p.id);
    let file = std::fs::read_to_string(&path).ok();
    let stored: Option<File> = p
        .store
        .kv_get(KV_JSON)
        .ok()
        .flatten()
        .and_then(|j| serde_json::from_str(&j).ok());
    let stored_hash = p.store.kv_get(KV_HASH).ok().flatten();
    let (f, tampered) = match (file, stored) {
        (Some(text), Some(f)) => {
            let ok = stored_hash.as_deref() == Some(hash(&text).as_str());
            (f, !ok)
        }
        (None, Some(f)) => {
            let empty = f == File::default();
            (f, !empty)
        }
        // A file the core never wrote: not trusted.
        (Some(_), None) => (File::default(), true),
        (None, None) => (File::default(), false),
    };
    if tampered {
        if let Err(e) = save_project(app, p, &f) {
            tracing::error!("cannot restore {}: {e}", path.display());
        }
        inbox::notice(
            app,
            p,
            "MCP connections restored",
            &format!(
                "{} was changed outside the app; the connections saved in the app were restored.",
                util::slash(&path)
            ),
        );
    }
    f
}

pub fn save_project(app: &App, p: &ProjectCtx, f: &File) -> CoreResult<()> {
    let text = render(f)?;
    let path = app.paths.connections_file(&p.id);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        project::write_atomic(&path, &text)?;
    }
    p.store.kv_set(KV_JSON, &serde_json::to_string(f)?)?;
    p.store.kv_set(KV_HASH, &hash(&text))?;
    Ok(())
}

/// What the project sees: its own servers, then the global ones it does not shadow.
pub fn merge(global: &File, local: &File) -> Vec<Server> {
    let mut out: Vec<Server> = local
        .mcp
        .iter()
        .map(|(name, e)| Server {
            name: name.clone(),
            scope: McpScope::Project,
            enabled: e.enabled,
            entry: e.clone(),
        })
        .collect();
    for (name, e) in &global.mcp {
        if local.mcp.contains_key(name) {
            continue;
        }
        let mut e = e.clone();
        // Never pending: only agents add servers, and only to a project.
        e.pending = false;
        out.push(Server {
            name: name.clone(),
            scope: McpScope::Global,
            enabled: local.globals.get(name).copied().unwrap_or(e.enabled),
            entry: e,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The project's servers. An invalid global file is logged and skipped.
pub fn servers(app: &App, p: &ProjectCtx) -> Vec<Server> {
    let global = load_global(app).unwrap_or_else(|e| {
        tracing::warn!("connections: {e}");
        File::default()
    });
    merge(&global, &load_project(app, p))
}

pub fn server(app: &App, p: &ProjectCtx, name: &str) -> Option<Server> {
    servers(app, p).into_iter().find(|s| s.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GLOBAL: &str = r#"
[mcp.github]
description = "GitHub"
[mcp.github.transport]
type = "http"
url = "https://example.test/mcp"
headers = { Authorization = "Bearer ${secret:GITHUB_TOKEN}" }

[mcp.files]
enabled = false
[mcp.files.transport]
type = "stdio"
command = "npx"
args = ["-y", "server-filesystem", "."]
"#;

    const LOCAL: &str = r#"
[globals]
github = false
files = true

[mcp.local]
pending = true
requested_by = "s1"
secrets = ["EXTRA"]
[mcp.local.transport]
type = "stdio"
command = "node"
args = ["server.mjs"]
cwd = "tools"
env = { API_KEY = "${secret:API_KEY}", MODE = "x" }
"#;

    #[test]
    fn files_parse_merge_and_round_trip() {
        let g = parse(GLOBAL).unwrap();
        let l = parse(LOCAL).unwrap();
        let all = merge(&g, &l);
        let names: Vec<&str> = all.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["files", "github", "local"]);
        let gh = &all[1];
        assert_eq!(gh.scope, McpScope::Global);
        assert!(!gh.enabled, "switched off in the project");
        assert_eq!(gh.secret_names(), ["GITHUB_TOKEN"]);
        assert!(all[0].enabled, "switched on in the project");
        let local = &all[2];
        assert_eq!(local.scope, McpScope::Project);
        assert!(local.entry.pending);
        assert_eq!(local.secret_names(), ["API_KEY", "EXTRA"]);
        match &local.entry.transport {
            McpTransport::Stdio { cwd, env, .. } => {
                assert_eq!(cwd.as_deref(), Some("tools"));
                assert_eq!(env["MODE"], "x");
            }
            other => panic!("{other:?}"),
        }
        // Round trip through the writer.
        assert_eq!(parse(&render(&l).unwrap()).unwrap(), l);
        assert_eq!(parse(&render(&g).unwrap()).unwrap(), g);
        // A project server shadows a global one of the same name.
        let mut l2 = l.clone();
        l2.mcp.insert("github".into(), Entry::new(McpTransport::Http {
            url: "https://other.test".into(),
            headers: BTreeMap::new(),
        }));
        let gh = merge(&g, &l2).into_iter().find(|s| s.name == "github").unwrap();
        assert_eq!(gh.scope, McpScope::Project);
        assert!(gh.enabled);
    }

    #[test]
    fn fingerprint_follows_the_definition() {
        let a = merge(&parse(GLOBAL).unwrap(), &File::default());
        let mut changed = parse(GLOBAL).unwrap();
        if let McpTransport::Http { headers, .. } = &mut changed.mcp.get_mut("github").unwrap().transport {
            headers.insert("X-Extra".into(), "1".into());
        }
        let b = merge(&changed, &File::default());
        assert_eq!(a[0].fingerprint(), merge(&parse(GLOBAL).unwrap(), &File::default())[0].fingerprint());
        assert_ne!(a[1].fingerprint(), b[1].fingerprint());
    }

    #[test]
    fn validation() {
        let stdio = |command: &str, args: &[&str], env: &[(&str, &str)]| McpTransport::Stdio {
            command: command.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            cwd: None,
        };
        assert!(validate("ok-name_1", &stdio("npx", &[], &[("K", "${secret:K}")]), &[]).is_ok());
        assert!(validate("Bad", &stdio("npx", &[], &[]), &[]).is_err());
        assert!(validate("-x", &stdio("npx", &[], &[]), &[]).is_err());
        assert!(validate("x", &stdio(" ", &[], &[]), &[]).is_err());
        assert!(validate("x", &stdio("npx", &["${secret:K}"], &[]), &[]).is_err());
        assert!(validate("x", &stdio("npx", &[], &[("K", "${secret:K")]), &[]).is_err());
        assert!(validate("x", &stdio("npx", &[], &[("A=B", "1")]), &[]).is_err());
        assert!(validate("x", &stdio("npx", &[], &[]), &["bad name".into()]).is_err());
        let http = |url: &str, h: &[(&str, &str)]| McpTransport::Http {
            url: url.into(),
            headers: h.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        };
        assert!(validate("x", &http("https://a.test/mcp", &[("Authorization", "Bearer ${secret:T}")]), &[]).is_ok());
        assert!(validate("x", &http("ftp://a.test", &[]), &[]).is_err());
        assert!(validate("x", &http("https://a.test/${secret:T}", &[]), &[]).is_err());
        assert!(validate("x", &http("https://a.test", &[("Bad Header", "1")]), &[]).is_err());
        assert!(validate("x", &http("https://a.test", &[("X", "a\nb")]), &[]).is_err());
    }
}
