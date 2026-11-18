# Plugins

A plugin gives agents new tools, and optionally the user a panel, for one project.
It is a folder in the repository with a small manifest and an MCP server that talks
over stdio. Agentic Driver runs the server once the user activates the plugin, puts
its tools behind the `driver` gateway tool as `plugin.<name>.<tool>`, and shows its
panels in the shell.

The RPCs the shell uses are in `docs/RPC.md` (Gateway, Plugins, Plugin library,
Panels).

## Folder

```
.driver/plugins/<name>/
  plugin.toml        the manifest
  server.mjs         the MCP server (any language; this is the Node template)
  ui/main.html       a panel, if the plugin has one
```

`<name>` is 1–64 characters of lowercase letters, digits, `-` and `_`, starting with a
letter or digit. It must equal `name` in `plugin.toml`.

Only the user's checkout is watched. A plugin written in an implementer's worktree
appears after its changeset is merged (see Worktrees below).

## plugin.toml

```toml
name = "weather"
description = "Forecasts for the team's cities"

[server]
command = "node"            # on PATH, or a path relative to this folder
args = ["server.mjs"]
# cwd = "server"            # relative to this folder; default this folder

[[panels]]                  # zero or more
id = "main"
title = "Weather"
uri = "ui://weather/main.html"

[capabilities]
network = ["api.example.com", "*.tiles.example.com"]  # domains panels may reach
paths = []                  # paths outside the project the server uses (shown only)
env = ["WEATHER_API_KEY"]   # environment variables passed to the server
```

| Key | Rules |
|---|---|
| `name` | Equals the folder name. |
| `description` | One line, shown in lists and the activation request. |
| `server.command` | Not empty. A bare name (`node`, `python`) is looked up on `PATH`; on Windows that finds `.exe` files only, so start a `.cmd` or `.bat` by its path (`server/run.cmd`) or through `cmd` with `args = ["/c", "run.cmd"]`. A name with `/`, `\` or a leading `.` is relative to the plugin folder. |
| `server.args`, `server.cwd` | Optional. |
| `panels` | Ids unique and not empty; `uri` starts with `ui://` and names an HTML resource of the server. |
| `capabilities.network` | Host names, optionally `*.` wildcards. Only these may appear in a panel's CSP. Empty: panels have no network. |
| `capabilities.paths` | Information for the user. The server is **not** sandboxed. |
| `capabilities.env` | Variable names (letters, digits, `_`, not starting with a digit). |

A manifest that does not parse or breaks a rule makes the plugin `invalid`, with the
reason in `PluginInfo.error`.

## The server

The server is a normal MCP server over stdio:

- One JSON-RPC 2.0 message per line on stdout, UTF-8. Nothing else goes to stdout.
- Logs go to stderr. Agentic Driver writes them to
  `<data dir>/projects/<project-id>/plugin-logs/<name>.log` (rotated at 1 MB) and keeps
  the last 40 lines for `PluginInfo.stderr_tail`.
- Agentic Driver sends `initialize` (protocol `2025-06-18`, with the MCP Apps
  extension `io.modelcontextprotocol/ui` in its capabilities), then
  `notifications/initialized`, `tools/list` and `resources/list`.
- Supported: `tools/list` and `resources/list` (paginated, at most 20 pages),
  `tools/call`, `resources/read`, `ping` both ways, `notifications/tools/list_changed`,
  `notifications/resources/list_changed`, and `notifications/message` (written to the
  log). Server requests such as sampling, elicitation or roots get "method not
  found".
- Timeouts: `initialize` 15 s, lists 10 s, `resources/read` 15 s, `tools/call` 300 s.
  After a timeout the core sends `notifications/cancelled`.

**Environment.** The server gets a minimal environment, not the core's:

- the base set `PATH`, `PATHEXT`, `SystemRoot`, `SystemDrive`, `windir`, `ComSpec`,
  `TEMP`, `TMP`, `TMPDIR`, `USERPROFILE`, `HOME`, `APPDATA`, `LOCALAPPDATA`,
  `PROGRAMDATA`, `LANG`, `LC_ALL`, `USER`, `USERNAME` and `LOGNAME` (those the core
  has);
- the variables named in `capabilities.env`;
- `DRIVER_PLUGIN_NAME`, `DRIVER_PLUGIN_DIR` (the plugin folder) and
  `DRIVER_PROJECT_ROOT`.

The working directory is the plugin folder, or `server.cwd`. On Windows the server's
process tree runs in a job object, so it ends with the core.

### Tools

Each tool in `tools/list` becomes `plugin.<name>.<tool>` behind the gateway:

- Agents find it with `driver find`, read its schema with `driver describe` and run it
  with `driver call`. Its definition costs context only then.
- `description` should start with one line that says what the tool does: `find`
  shows only that line.
- `annotations.readOnlyHint: true` opens the tool to every preset. Any other tool is
  available to the editing presets only (Pair, Implementer); Advisor and Reviewer
  sessions do not see it.
- `_meta.ui.visibility` (MCP Apps) decides who sees it: `["model"]` agents only,
  `["app"]` panels only, both by default.
- `_meta.ui.resourceUri` names the panel that shows the tool's results. When an agent
  calls the tool, the result is also sent to the plugin's open panels.
- A result larger than the project's `max_tool_result_tokens` (default 10000
  estimated tokens) reaches the agent as a summary plus a file path. Keep results
  small, or paginate.
- The working agreement can deny a tool, or make the user confirm each call, with a
  rule on `driver:plugin.<name>.<tool>`.

## Templates and plugin.scaffold

Agents in Pair and Implementer sessions can start a plugin with the gateway tool
`plugin.scaffold`:

| Argument | Meaning |
|---|---|
| `name` | Folder and plugin name (required). |
| `template` | `node` (default): `node server.mjs`. `python`: `server.py` run by `python` on Windows, `python3` elsewhere. Neither needs packages: only Node's or Python's standard library. |
| `description` | Default "The `<name>` plugin." |
| `panel` | Default `true`: adds `ui/main.html`, served as `ui://<name>/main.html`. |

Both templates have the read-only tools `hello {name}` and `time`, serve the panel as
a resource with `_meta.ui.prefersBorder` and an empty CSP, and have comments that say
where to add tools. The scaffold refuses an existing folder. In a worktree it writes
the files but says the plugin appears only after the merge.

The plugin is `pending` afterwards: nothing runs until the user activates it.

## Lifecycle

| State | Meaning |
|---|---|
| `pending` | Waits for the user. An inbox item of kind `plugin_activation` shows the command, arguments, capabilities and files. |
| `starting` | The server is starting or restarting. |
| `active` | Running; its tools are behind the gateway and its panels available. |
| `failed` | The server crashed or did not start; `error` and `stderr_tail` say why. |
| `disabled` | Turned off by the user. |
| `invalid` | `plugin.toml` is missing or invalid. |

- **Detection.** The core scans `.driver/plugins/` when the project opens and then
  every 700 ms. A change counts once two scans agree, so a half-written file does not
  trigger anything. The core hashes every file (FNV-1a 64, for change detection, not
  security) into the plugin's `fingerprint`. `node_modules`, `.git`, `__pycache__`,
  `.venv`, `venv`, `*.log`, `*.pyc`, `.DS_Store` and `Thumbs.db` are ignored; at most
  500 files are hashed, and files over 16 MB count by size and time.
- **Activation** is the user's (`plugin.activate`). It approves the server command,
  arguments, `cwd` and capabilities, and is stored in
  `<data dir>/projects/<project-id>/plugin-approvals.toml`. That file is
  tamper-checked like the working agreement: a change behind the core's back is
  undone, and the user gets a notice.
- **Code edits** restart an active server without asking, and open panels reload.
- **A change of `[server]` or `[capabilities]`** stops the plugin and makes it
  `pending` again. The new request lists the changes, e.g. `network: + api.example.com`.
- **Crashes** restart the server after 1, 2, 4 … 60 s, at most 8 times in a row. A
  run that lasts 60 s resets the count. `plugin.restart` or `plugin.activate` restarts
  it at once.
- **Disable and remove** are the user's. `plugin.remove` stops the server, forgets
  the approval and moves the folder to
  `<data dir>/projects/<project-id>/removed-plugins/<name>-<time>/`.
- Servers stop when the project closes and when the core exits.

## Library

The personal library, `<data dir>/library/plugins/<name>/`, shares plugins between
projects:

- `plugin.library.promote` copies a project's plugin into the library (ignored
  entries such as `node_modules` stay behind).
- `plugin.library.add` copies it into another project, where it is `pending` until
  the user activates it there.
- `plugin.library.update` brings a newer library copy into the project. A code change
  restarts the plugin; a changed command or capability needs a new approval.
- `PluginInfo.library.newer` says when the library copy differs and was saved after
  the project's copy.

Agents cannot edit the library (it is app data).

## Panels

A panel is an HTML resource of the server, by the MCP Apps extension
(`io.modelcontextprotocol/ui`):

- The server lists it in `resources/list` with a `ui://` uri and the mime type
  `text/html;profile=mcp-app`, and returns it from `resources/read` as `text` (or a
  base64 `blob`).
- `_meta.ui` on the resource contents (or in the listing) may carry `csp`
  (`connectDomains`, `resourceDomains`, `frameDomains`, `baseUriDomains`),
  `permissions` and `prefersBorder`.
- Panels declared in `plugin.toml` are listed even while the plugin is not active;
  other `ui://` resources appear while the server runs.

The shell renders the HTML in a web view with this Content-Security-Policy:

```
default-src 'none'; script-src 'self' 'unsafe-inline' <res>; style-src 'self' 'unsafe-inline' <res>;
img-src 'self' data: <res>; font-src 'self' data: <res>; media-src 'self' data: <res>;
connect-src <connect>|'none'; frame-src <frame>|'none'; base-uri <base>|'self'; object-src 'none'
```

The domain lists are the panel's `_meta.ui.csp` entries that match the plugin's
approved `capabilities.network` (`host`, or `*.host` for subdomains). A domain the user
did not approve is dropped.

**Talking to the host.** The panel sends JSON-RPC 2.0 messages with
`parent.postMessage` and receives them as `message` events:

| Panel sends | What happens |
|---|---|
| `ui/initialize {protocolVersion, appInfo, appCapabilities}`, then `ui/notifications/initialized` | The shell answers with its host context. |
| `tools/call {name, arguments}` | Runs the tool on this plugin's server (`panel.call_tool`) and returns its result. Only tools visible to `app`. |
| `resources/read {uri}` | Reads a resource of this plugin's server. |
| `ui/message {role: "user", content: {type: "text", text}}` | Puts the text in the session's message field **as a draft**. The user decides whether to send it; a panel never talks to an agent directly. |

| Panel receives | When |
|---|---|
| `ui/notifications/tool-input`, `ui/notifications/tool-result` | An agent called one of this plugin's tools. |

When the plugin's code changes, the server restarts and the shell reloads its panels.
Every panel call is logged as a `tool_usage` event.

## Worktrees

Plugins are detected in the user's checkout only, never in implementer worktrees.
Reasons:

- One running server per plugin and project. A server per worktree would multiply
  processes and leave tools from unmerged work visible to every session.
- Activation is a decision about code the user has accepted. Code in a worktree is
  still under review; it reaches the checkout through the merge.

So an implementer can write a plugin and test its server by hand in its worktree, and
the plugin appears, `pending`, after its changeset is merged. To iterate on a plugin
with live tools, use a Pair session in the checkout: edits restart the server at once.

## Security notes

- Activation trusts the plugin's code. The server runs as the user, **not
  sandboxed**: `capabilities.paths` is informational, and a server can read or write
  whatever the user can.
- After activation, code edits restart the server **without** a new approval; only
  the command, arguments, `cwd` and capabilities are pinned. An agent in a Pair or
  Implementer session can edit an active plugin's code in the checkout. Review plugin
  changes like any other code, and disable plugins you do not use.
- Deleting a plugin folder by hand keeps its approval. A folder with the same name,
  command and capabilities later runs again without asking. `plugin.remove` forgets
  the approval.
- What the gateway enforces: plugin tools exist only for the presets their
  annotations allow; the agreement can deny or ask per tool; a panel reaches only its
  own plugin and tools visible to `app`; panel network is limited to approved
  domains; panel messages are drafts only.
- The server's environment is minimal; secrets reach it only through
  `capabilities.env`, which the user approves.
- `removed-plugins/` is not cleaned up automatically.
