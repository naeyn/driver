//! Fake plugins, library entries and panel content for the mock core.
//!
//! Two plugins have real panels (`webgl-demo`, `bridge-test`); their HTML is the fixture pages in
//! `src/panels/fixtures/`. The others cover every plugin state.

use driver_proto::gateway::{LibraryLink, PanelDecl, PluginFile, PluginServer};
use serde_json::{json, Value};

use super::types::*;

pub const WEBGL_URI: &str = "ui://webgl-demo/scene.html";
pub const BRIDGE_URI: &str = "ui://bridge-test/main.html";

/// The domain the bridge-test panel declares (its fetch must work); `example.org` is not
/// declared (its fetch must fail).
pub const BRIDGE_DECLARED: &str = "https://example.com";

fn file(path: &str, size: u64) -> PluginFile {
    // Stable fake FNV hash from the path.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in path.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    PluginFile { path: path.into(), hash: format!("{h:016x}"), size }
}

fn tool(name: &str, description: &str, est: u32, model: bool, app: bool, resource: Option<&str>) -> PluginTool {
    PluginTool {
        name: name.into(),
        description: description.into(),
        est_tokens: est,
        model_visible: model,
        app_visible: app,
        resource_uri: resource.map(Into::into),
    }
}

fn manifest(name: &str, description: &str, command: &str, args: &[&str], panels: &[(&str, &str, &str)], caps: PluginCapabilities) -> PluginManifest {
    PluginManifest {
        name: name.into(),
        description: description.into(),
        server: PluginServer { command: command.into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None },
        panels: panels.iter().map(|(id, title, uri)| PanelDecl { id: (*id).into(), title: (*title).into(), uri: (*uri).into() }).collect(),
        capabilities: caps,
    }
}

fn caps(network: &[&str], paths: &[&str], env: &[&str]) -> PluginCapabilities {
    PluginCapabilities {
        network: network.iter().map(|s| s.to_string()).collect(),
        paths: paths.iter().map(|s| s.to_string()).collect(),
        env: env.iter().map(|s| s.to_string()).collect(),
    }
}

fn info(project_id: &str, root: &str, m: Option<PluginManifest>, name: &str, description: &str, state: PluginState) -> PluginInfo {
    let dir = format!(r"{root}\.driver\plugins\{name}");
    PluginInfo {
        project_id: project_id.into(),
        name: name.into(),
        description: description.into(),
        state,
        manifest: m,
        dir,
        approved: matches!(state, PluginState::Active | PluginState::Failed | PluginState::Disabled | PluginState::Starting),
        changes: Vec::new(),
        tools: Vec::new(),
        error: None,
        stderr_tail: None,
        log: None,
        restarts: 0,
        pid: None,
        fingerprint: format!("fp-{name}-1"),
        files: Vec::new(),
        library: None,
        updated: "2026-11-17T09:12:00Z".into(),
    }
}

pub fn plugins(project_id: &str, root: &str) -> Vec<PluginInfo> {
    let mut out = Vec::new();

    let m = manifest(
        "webgl-demo",
        "Animated 3D scene (WebGL, no CDN) with a WebGPU probe",
        "node",
        &["server/index.mjs"],
        &[("scene", "3D scene", WEBGL_URI)],
        caps(&[], &[], &[]),
    );
    let mut p = info(project_id, root, Some(m), "webgl-demo", "Animated 3D scene (WebGL, no CDN) with a WebGPU probe", PluginState::Active);
    p.tools = vec![
        tool("spin", "Set the rotation speed of the scene; shows it in the 3D panel.", 96, true, true, Some(WEBGL_URI)),
        tool("scene_info", "Describe what the scene shows (mesh count, frame rate).", 64, true, true, None),
    ];
    p.pid = Some(41_288);
    p.files = vec![file("plugin.toml", 312), file("server/index.mjs", 2_904), file("ui/scene.html", 9_850)];
    p.library = Some(LibraryLink { in_library: true, newer: false, library_fingerprint: Some("fp-webgl-demo-1".into()), library_updated: Some("2026-11-02T10:00:00Z".into()) });
    out.push(p);

    let m = manifest(
        "bridge-test",
        "Exercises the panel bridge: tools, drafts, links, blocked fetches and navigation",
        "node",
        &["server.mjs"],
        &[("main", "Bridge test", BRIDGE_URI)],
        caps(&["example.com"], &[], &[]),
    );
    let mut p = info(project_id, root, Some(m), "bridge-test", "Exercises the panel bridge: tools, drafts, links, blocked fetches and navigation", PluginState::Active);
    p.tools = vec![
        tool("echo", "Echo the arguments back (app and model).", 58, true, true, Some(BRIDGE_URI)),
        tool("model_only", "Only the agent may call this; panels are refused.", 41, true, false, None),
        tool("app_only", "Only the panel may call this; the agent never sees it.", 37, false, true, None),
    ];
    p.pid = Some(41_301);
    p.files = vec![file("plugin.toml", 288), file("server.mjs", 3_412), file("ui/main.html", 12_400)];
    out.push(p);

    let m = manifest(
        "ticket-lookup",
        "Looks up Linear tickets mentioned in cards and shows them in a panel",
        "python",
        &["-m", "ticket_lookup"],
        &[("tickets", "Tickets", "ui://ticket-lookup/tickets.html")],
        caps(&["api.linear.app", "uploads.linear.app"], &[r"~\.config\linear"], &["LINEAR_API_KEY"]),
    );
    let mut p = info(project_id, root, Some(m), "ticket-lookup", "Looks up Linear tickets mentioned in cards and shows them in a panel", PluginState::Pending);
    p.files = vec![
        file("plugin.toml", 402),
        file("ticket_lookup/__init__.py", 120),
        file("ticket_lookup/__main__.py", 2_210),
        file("ticket_lookup/linear.py", 4_870),
        file("ui/tickets.html", 6_100),
    ];
    out.push(p);

    let m = manifest(
        "db-browser",
        "Browse the development database",
        "node",
        &["server/index.mjs", "--readonly"],
        &[("tables", "Tables", "ui://db-browser/tables.html")],
        caps(&["db.internal.example"], &[r"C:\ProgramData\pg\certs"], &["DATABASE_URL", "PGPASSWORD"]),
    );
    let mut p = info(project_id, root, Some(m), "db-browser", "Browse the development database", PluginState::Pending);
    p.approved = false;
    p.changes = db_browser_changes();
    p.fingerprint = "fp-db-browser-2".into();
    p.files = vec![file("plugin.toml", 377), file("server/index.mjs", 5_220), file("ui/tables.html", 7_400)];
    out.push(p);

    let m = manifest("screenshot-diff", "Compares UI screenshots between branches", "node", &["dist/server.js"], &[], caps(&[], &[], &[]));
    let mut p = info(project_id, root, Some(m), "screenshot-diff", "Compares UI screenshots between branches", PluginState::Failed);
    p.error = Some("server exited with code 1 during initialize (3 restarts)".into());
    p.restarts = 3;
    p.log = Some(format!(r"{root}\.driver\plugins\screenshot-diff\.log\server.log"));
    p.stderr_tail = Some(
        "node:internal/modules/cjs/loader:1228\n  throw err;\n  ^\n\nError: Cannot find module 'C:\\...\\screenshot-diff\\dist\\server.js'\n    at Module._resolveFilename (node:internal/modules/cjs/loader:1225:15)\n    at Module._load (node:internal/modules/cjs/loader:1051:27)\n  code: 'MODULE_NOT_FOUND',\n  requireStack: []\n\nNode.js v22.11.0".into(),
    );
    p.files = vec![file("plugin.toml", 190), file("src/server.ts", 3_100), file("package.json", 410)];
    out.push(p);

    let m = manifest("release-notes", "Drafts release notes from merged changesets", "node", &["index.mjs"], &[], caps(&[], &[], &[]));
    let mut p = info(project_id, root, Some(m), "release-notes", "Drafts release notes from merged changesets", PluginState::Disabled);
    p.tools = vec![tool("draft_notes", "Draft release notes for a range of merges.", 120, true, false, None)];
    p.files = vec![file("plugin.toml", 160), file("index.mjs", 1_900)];
    p.library = Some(LibraryLink { in_library: true, newer: true, library_fingerprint: Some("fp-release-notes-3".into()), library_updated: Some("2026-11-15T16:40:00Z".into()) });
    out.push(p);

    let mut p = info(project_id, root, None, "broken-plugin", "", PluginState::Invalid);
    p.error = Some("plugin.toml line 4: missing field `server`".into());
    p.files = vec![file("plugin.toml", 61)];
    out.push(p);

    out
}

pub fn db_browser_changes() -> Vec<String> {
    vec![
        "server args: + --readonly".into(),
        "network: + db.internal.example".into(),
        "env: + PGPASSWORD".into(),
        "paths: - C:\\Users\\nikla\\.pgpass".into(),
    ]
}

pub fn activation_request(p: &PluginInfo) -> Option<PluginRequest> {
    Some(PluginRequest {
        name: p.name.clone(),
        dir: p.dir.clone(),
        manifest: p.manifest.clone()?,
        files: p.files.clone(),
        fingerprint: p.fingerprint.clone(),
        changes: p.changes.clone(),
    })
}

pub fn library() -> Vec<LibraryPlugin> {
    let lib = r"C:\Users\nikla\AppData\Local\agentic-driver\library\plugins";
    vec![
        LibraryPlugin {
            name: "webgl-demo".into(),
            description: "Animated 3D scene (WebGL, no CDN) with a WebGPU probe".into(),
            dir: format!(r"{lib}\webgl-demo"),
            manifest: None,
            fingerprint: "fp-webgl-demo-1".into(),
            files: vec![file("plugin.toml", 312), file("server/index.mjs", 2_904), file("ui/scene.html", 9_850)],
            updated: "2026-11-02T10:00:00Z".into(),
            in_project: true,
            newer: false,
        },
        LibraryPlugin {
            name: "release-notes".into(),
            description: "Drafts release notes from merged changesets (now with a preview panel)".into(),
            dir: format!(r"{lib}\release-notes"),
            manifest: None,
            fingerprint: "fp-release-notes-3".into(),
            files: vec![file("plugin.toml", 210), file("index.mjs", 2_400), file("ui/preview.html", 3_000)],
            updated: "2026-11-15T16:40:00Z".into(),
            in_project: true,
            newer: true,
        },
        LibraryPlugin {
            name: "jira-lookup".into(),
            description: "Looks up Jira issues by key".into(),
            dir: format!(r"{lib}\jira-lookup"),
            manifest: None,
            fingerprint: "fp-jira-lookup-1".into(),
            files: vec![file("plugin.toml", 300), file("server.py", 2_000)],
            updated: "2026-10-20T08:00:00Z".into(),
            in_project: false,
            newer: false,
        },
        LibraryPlugin {
            name: "coverage-map".into(),
            description: "Test coverage per file as a treemap panel".into(),
            dir: format!(r"{lib}\coverage-map"),
            manifest: None,
            fingerprint: "fp-coverage-map-1".into(),
            files: vec![file("plugin.toml", 280), file("server.mjs", 2_600), file("ui/map.html", 8_100)],
            updated: "2026-09-30T12:00:00Z".into(),
            in_project: false,
            newer: false,
        },
    ]
}

/// What the mock's code viewer shows for a plugin file.
pub fn file_text(plugin: &str, path: &str) -> String {
    match (plugin, path) {
        (_, "plugin.toml") => match plugin {
            "ticket-lookup" => "name = \"ticket-lookup\"\ndescription = \"Looks up Linear tickets mentioned in cards and shows them in a panel\"\n\n[server]\ncommand = \"python\"\nargs = [\"-m\", \"ticket_lookup\"]\n\n[[panels]]\nid = \"tickets\"\ntitle = \"Tickets\"\nuri = \"ui://ticket-lookup/tickets.html\"\n\n[capabilities]\nnetwork = [\"api.linear.app\", \"uploads.linear.app\"]\npaths = [\"~/.config/linear\"]\nenv = [\"LINEAR_API_KEY\"]\n".into(),
            "db-browser" => "name = \"db-browser\"\ndescription = \"Browse the development database\"\n\n[server]\ncommand = \"node\"\nargs = [\"server/index.mjs\", \"--readonly\"]\n\n[[panels]]\nid = \"tables\"\ntitle = \"Tables\"\nuri = \"ui://db-browser/tables.html\"\n\n[capabilities]\nnetwork = [\"db.internal.example\"]\npaths = ['C:\\ProgramData\\pg\\certs']\nenv = [\"DATABASE_URL\", \"PGPASSWORD\"]\n".into(),
            _ => format!("name = \"{plugin}\"\n\n[server]\ncommand = \"node\"\nargs = [\"server.mjs\"]\n"),
        },
        ("ticket-lookup", "ticket_lookup/linear.py") => "\"\"\"Minimal Linear GraphQL client.\"\"\"\nimport json\nimport os\nimport urllib.request\n\nAPI = \"https://api.linear.app/graphql\"\n\n\ndef issue(key: str) -> dict:\n    query = {\"query\": \"query($id: String!) { issue(id: $id) { identifier title state { name } url } }\", \"variables\": {\"id\": key}}\n    req = urllib.request.Request(API, data=json.dumps(query).encode(), headers={\n        \"Authorization\": os.environ[\"LINEAR_API_KEY\"],\n        \"Content-Type\": \"application/json\",\n    })\n    with urllib.request.urlopen(req, timeout=10) as r:\n        return json.load(r)[\"data\"][\"issue\"]\n".into(),
        ("ticket-lookup", "ticket_lookup/__main__.py") => "from mcp.server.fastmcp import FastMCP\n\nfrom .linear import issue\n\nmcp = FastMCP(\"ticket-lookup\")\n\n\n@mcp.tool(meta={\"ui\": {\"resourceUri\": \"ui://ticket-lookup/tickets.html\"}})\ndef lookup(key: str) -> dict:\n    \"\"\"Look up a Linear ticket by key, e.g. ENG-123.\"\"\"\n    return issue(key)\n\n\nif __name__ == \"__main__\":\n    mcp.run()\n".into(),
        (_, p) if p.ends_with(".html") => "<!doctype html>\n<html>\n<head><meta charset=\"utf-8\"><title>panel</title></head>\n<body>\n  <div id=\"app\"></div>\n  <script type=\"module\">\n    // MCP Apps view: talks to the host over postMessage (JSON-RPC).\n  </script>\n</body>\n</html>\n".into(),
        (_, p) => format!("// {p}\n// (mock file content)\nexport function main() {{\n  return 42;\n}}\n"),
    }
}

/// Mock MCP `CallToolResult` for a panel tool call.
pub fn call_result(text: String, structured: Value) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "structuredContent": structured, "isError": false })
}
