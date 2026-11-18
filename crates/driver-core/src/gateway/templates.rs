//! Plugin templates for `plugin.scaffold`: a hand-written stdio MCP server in Node
//! (no npm packages) or Python (standard library only), with two example tools and,
//! optionally, a `ui://` panel (an MCP Apps view in `ui/main.html`).

use serde_json::json;

/// Language of a scaffolded server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Template {
    Node,
    Python,
}

impl Template {
    pub fn parse(s: &str) -> Option<Template> {
        match s.trim().to_ascii_lowercase().as_str() {
            "node" | "js" | "javascript" => Some(Template::Node),
            "python" | "py" => Some(Template::Python),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Template::Node => "node",
            Template::Python => "python",
        }
    }
    /// Program and server file.
    fn command(self) -> (&'static str, &'static str) {
        match self {
            Template::Node => ("node", "server.mjs"),
            Template::Python => (
                if cfg!(windows) { "python" } else { "python3" },
                "server.py",
            ),
        }
    }
}

pub struct Scaffold {
    pub name: String,
    pub description: String,
    pub template: Template,
    pub panel: bool,
}

/// URI of the scaffolded panel.
pub fn panel_uri(name: &str) -> String {
    format!("ui://{name}/main.html")
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

fn manifest(s: &Scaffold) -> String {
    let (cmd, file) = s.template.command();
    let mut t = format!(
        "# Agentic Driver plugin. See docs/plugins.md.\n# A change of [server] or [capabilities] needs the user's approval again;\n# code edits restart the server.\nname = {}\ndescription = {}\n\n[server]\ncommand = {}\nargs = [{}]\n",
        toml_str(&s.name),
        toml_str(&s.description),
        toml_str(cmd),
        toml_str(file),
    );
    if s.panel {
        t.push_str(&format!(
            "\n[[panels]]\nid = \"main\"\ntitle = {}\nuri = {}\n",
            toml_str(&s.name),
            toml_str(&panel_uri(&s.name)),
        ));
    }
    t.push_str("\n[capabilities]\nnetwork = []  # domains the panel may connect to\npaths = []    # paths outside the project the server uses\nenv = []      # environment variables the server needs\n");
    t
}

const NODE: &str = r#"// MCP server over stdio: one JSON-RPC message per line. No npm packages.
// Tools: add an entry to TOOLS. Logs go to stderr (never stdout).
import { readFileSync } from "node:fs";
import { createInterface } from "node:readline";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const NAME = __NAME__;
const PANEL_URI = __PANEL_URI__; // null: no panel
const HERE = dirname(fileURLToPath(import.meta.url));
const APP_MIME = "text/html;profile=mcp-app";
const ui = PANEL_URI ? { ui: { resourceUri: PANEL_URI } } : undefined;

const TOOLS = [
  {
    name: "hello",
    description: "Greet someone by name.",
    inputSchema: { type: "object", properties: { name: { type: "string" } } },
    annotations: { readOnlyHint: true },
    _meta: ui,
    run: (args) => `Hello, ${args.name || "world"}!`,
  },
  {
    name: "time",
    description: "The current local date and time.",
    inputSchema: { type: "object", properties: {} },
    annotations: { readOnlyHint: true },
    _meta: ui,
    run: () => new Date().toString(),
  },
];

function resources() {
  return PANEL_URI ? [{ uri: PANEL_URI, name: "main", title: NAME, mimeType: APP_MIME }] : [];
}

function handle(method, params) {
  switch (method) {
    case "initialize":
      return {
        protocolVersion: params.protocolVersion || "2025-06-18",
        capabilities: { tools: {}, resources: {} },
        serverInfo: { name: NAME, version: "0.1.0" },
      };
    case "ping":
      return {};
    case "tools/list":
      return { tools: TOOLS.map(({ run, ...t }) => t) };
    case "tools/call": {
      const tool = TOOLS.find((t) => t.name === params.name);
      if (!tool) throw { code: -32602, message: `unknown tool ${params.name}` };
      const text = String(tool.run(params.arguments || {}));
      return { content: [{ type: "text", text }], structuredContent: { text } };
    }
    case "resources/list":
      return { resources: resources() };
    case "resources/read": {
      if (params.uri !== PANEL_URI) throw { code: -32002, message: `unknown resource ${params.uri}` };
      const html = readFileSync(join(HERE, "ui", "main.html"), "utf8");
      return {
        contents: [{
          uri: PANEL_URI, mimeType: APP_MIME, text: html,
          _meta: { ui: { csp: { connectDomains: [], resourceDomains: [] }, prefersBorder: true } },
        }],
      };
    }
    default:
      throw { code: -32601, message: `method not found: ${method}` };
  }
}

function send(msg) {
  process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...msg }) + "\n");
}

createInterface({ input: process.stdin }).on("line", (line) => {
  if (!line.trim()) return;
  let msg;
  try { msg = JSON.parse(line); } catch { return send({ id: null, error: { code: -32700, message: "parse error" } }); }
  if (msg.id === undefined || msg.id === null) return; // notification
  try {
    send({ id: msg.id, result: handle(msg.method, msg.params || {}) });
  } catch (e) {
    send({ id: msg.id, error: { code: e.code || -32603, message: e.message || String(e) } });
  }
});
process.stdin.on("end", () => process.exit(0));
console.error(`${NAME}: ready`);
"#;

const PYTHON: &str = r#"# MCP server over stdio: one JSON-RPC message per line. Standard library only.
# Tools: add an entry to TOOLS. Logs go to stderr (never stdout).
import datetime
import json
import os
import sys

NAME = __NAME__
PANEL_URI = __PANEL_URI__  # None: no panel
HERE = os.path.dirname(os.path.abspath(__file__))
APP_MIME = "text/html;profile=mcp-app"
UI = {"ui": {"resourceUri": PANEL_URI}} if PANEL_URI else None


class RpcError(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


TOOLS = [
    {
        "name": "hello",
        "description": "Greet someone by name.",
        "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}}},
        "annotations": {"readOnlyHint": True},
        "run": lambda args: "Hello, %s!" % (args.get("name") or "world"),
    },
    {
        "name": "time",
        "description": "The current local date and time.",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True},
        "run": lambda args: datetime.datetime.now().astimezone().isoformat(),
    },
]


def listed(tool):
    t = {k: v for k, v in tool.items() if k != "run"}
    if UI:
        t["_meta"] = UI
    return t


def handle(method, params):
    if method == "initialize":
        return {
            "protocolVersion": params.get("protocolVersion") or "2025-06-18",
            "capabilities": {"tools": {}, "resources": {}},
            "serverInfo": {"name": NAME, "version": "0.1.0"},
        }
    if method == "ping":
        return {}
    if method == "tools/list":
        return {"tools": [listed(t) for t in TOOLS]}
    if method == "tools/call":
        tool = next((t for t in TOOLS if t["name"] == params.get("name")), None)
        if tool is None:
            raise RpcError(-32602, "unknown tool %s" % params.get("name"))
        text = str(tool["run"](params.get("arguments") or {}))
        return {"content": [{"type": "text", "text": text}], "structuredContent": {"text": text}}
    if method == "resources/list":
        if not PANEL_URI:
            return {"resources": []}
        return {"resources": [{"uri": PANEL_URI, "name": "main", "title": NAME, "mimeType": APP_MIME}]}
    if method == "resources/read":
        if params.get("uri") != PANEL_URI:
            raise RpcError(-32002, "unknown resource %s" % params.get("uri"))
        with open(os.path.join(HERE, "ui", "main.html"), encoding="utf-8") as f:
            html = f.read()
        meta = {"ui": {"csp": {"connectDomains": [], "resourceDomains": []}, "prefersBorder": True}}
        return {"contents": [{"uri": PANEL_URI, "mimeType": APP_MIME, "text": html, "_meta": meta}]}
    raise RpcError(-32601, "method not found: %s" % method)


def send(msg):
    msg["jsonrpc"] = "2.0"
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def main():
    print("%s: ready" % NAME, file=sys.stderr, flush=True)
    for line in sys.stdin:
        if not line.strip():
            continue
        try:
            msg = json.loads(line)
        except ValueError:
            send({"id": None, "error": {"code": -32700, "message": "parse error"}})
            continue
        if msg.get("id") is None:
            continue  # notification
        try:
            send({"id": msg["id"], "result": handle(msg.get("method"), msg.get("params") or {})})
        except RpcError as e:
            send({"id": msg["id"], "error": {"code": e.code, "message": str(e)}})
        except Exception as e:  # noqa: BLE001
            send({"id": msg["id"], "error": {"code": -32603, "message": str(e)}})


if __name__ == "__main__":
    main()
"#;

const PANEL_HTML: &str = r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>__TITLE__</title>
<style>
  body { font: 13px system-ui, sans-serif; margin: 12px; color: #222; background: #fff; }
  @media (prefers-color-scheme: dark) { body { color: #ddd; background: #1e1e1e; } }
  button { margin-right: 6px; }
  pre { white-space: pre-wrap; }
</style>
</head>
<body>
<h3>__TITLE__</h3>
<button id="time">What time is it?</button>
<button id="draft">Draft a message</button>
<pre id="out">Waiting for a tool result...</pre>
<script>
// MCP Apps view: JSON-RPC 2.0 with the host over postMessage (see docs/plugins.md).
let nextId = 1;
const pending = new Map();
function request(method, params) {
  const id = nextId++;
  parent.postMessage({ jsonrpc: "2.0", id, method, params }, "*");
  return new Promise((resolve, reject) => pending.set(id, { resolve, reject }));
}
function notify(method, params) {
  parent.postMessage({ jsonrpc: "2.0", method, params }, "*");
}
function show(result) {
  const text = (result && result.content || []).filter(c => c.type === "text").map(c => c.text).join("\n");
  document.getElementById("out").textContent = text || JSON.stringify(result);
}
window.addEventListener("message", (e) => {
  const m = e.data;
  if (!m || m.jsonrpc !== "2.0") return;
  if (m.id !== undefined && pending.has(m.id)) {
    const p = pending.get(m.id); pending.delete(m.id);
    m.error ? p.reject(m.error) : p.resolve(m.result);
  } else if (m.method === "ui/notifications/tool-result") {
    show(m.params);
  }
});
document.getElementById("time").onclick = async () => {
  try { show(await request("tools/call", { name: "time", arguments: {} })); }
  catch (err) { document.getElementById("out").textContent = "Error: " + (err.message || err); }
};
document.getElementById("draft").onclick = () =>
  request("ui/message", { role: "user", content: { type: "text", text: "Hello from the __TITLE__ panel." } });
request("ui/initialize", {
  protocolVersion: "2025-06-18",
  appInfo: { name: "__TITLE__", version: "0.1.0" },
  appCapabilities: {},
}).then(() => notify("ui/notifications/initialized", {})).catch(() => {});
</script>
</body>
</html>
"#;

/// The files of a new plugin, relative to its folder.
pub fn files(s: &Scaffold) -> Vec<(String, String)> {
    let name_lit = json!(s.name).to_string();
    let uri_js = if s.panel {
        json!(panel_uri(&s.name)).to_string()
    } else {
        "null".to_string()
    };
    let uri_py = if s.panel {
        json!(panel_uri(&s.name)).to_string()
    } else {
        "None".to_string()
    };
    let mut out = vec![("plugin.toml".to_string(), manifest(s))];
    match s.template {
        Template::Node => out.push((
            "server.mjs".into(),
            NODE.replace("__NAME__", &name_lit)
                .replace("__PANEL_URI__", &uri_js),
        )),
        Template::Python => out.push((
            "server.py".into(),
            PYTHON
                .replace("__NAME__", &name_lit)
                .replace("__PANEL_URI__", &uri_py),
        )),
    }
    if s.panel {
        let title: String = s
            .name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .collect();
        out.push(("ui/main.html".into(), PANEL_HTML.replace("__TITLE__", &title)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaffolded_manifests_parse() {
        for template in [Template::Node, Template::Python] {
            for panel in [true, false] {
                let s = Scaffold {
                    name: "hello".into(),
                    description: "Says \"hello\"\nand more".into(),
                    template,
                    panel,
                };
                let f = files(&s);
                let m = crate::plugins::parse_manifest(&f[0].1, "hello").unwrap();
                assert_eq!(m.description, s.description);
                assert_eq!(m.panels.len(), panel as usize);
                assert_eq!(f.len(), 2 + panel as usize);
                for (path, text) in &f {
                    for ph in ["__NAME__", "__PANEL_URI__", "__TITLE__"] {
                        assert!(!text.contains(ph), "{ph} left in {path}");
                    }
                }
            }
        }
        assert_eq!(Template::parse("JS"), Some(Template::Node));
        assert_eq!(Template::parse("rust"), None);
    }
}
