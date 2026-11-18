# Agentic Driver — implementation plan (target: M1 "Daily core")

`docs/spec.md` is the product spec and wins on any product question. This file fixes
the code layout and the build order so parallel work stays coherent.

## Target

M1 gate from the spec: finish one real task as Implementer and one as Advisor inside
the app; every agent write appears in review; Take over / Hand back work; two
implementing sessions run at once and both land in the review queue; after merge and
discard no worktree, branch or process is left behind.

In scope: Claude Code adapter, parallel sessions in worktrees, permission routing,
working-agreement presets (Advisor, Reviewer, Pair, Implementer), review queue with
diff + inline edit, squash merge, cleanup + retention, terminal pane, event log,
a minimal file-backed board (cards in `.driver/board/*.md`) so sessions can start
from a card, an inbox (permission requests, leftovers).

Out of scope for now (M2+): discovery-tool gateway, external MCPs, usage view,
plugins and web panels, audit loop, ACP adapter. Do not build them; leave seams.

Development machine is Windows 11. Code must stay portable (no Windows-only APIs
without a cfg-gated unix path), but only Windows can be verified here.

## Layout

```
Cargo.toml                 workspace: crates/*
crates/driver-proto/       serde types shared by core and shell: JSON-RPC methods,
                           notifications, object model. No logic, no async.
crates/driver-git/         review engine as a library: worktrees, snapshots, diffs,
                           merge, mergeability, retention refs, leftover scan.
                           Shells out to the `git` CLI. No dependency on proto.
crates/driver-core/        the headless core binary `driver-core` + `driverctl`
                           (thin CLI client used for tests and scripting).
shell/                     separate cargo workspace: `driver-shell` (Rust + GPUI).
                           Depends on ../crates/driver-proto by path. Holds no state.
```

## Processes

- `driver-core` owns all state. It listens on a local socket (named pipe on Windows,
  unix socket elsewhere) and speaks JSON-RPC 2.0, newline-delimited. Requests from
  clients, notifications (events) from the core. Several clients may connect.
- `driver-shell` starts the core if none is running, connects, renders.
- Each backend session is a child process of the core (`claude -p` with
  stream-json in and out). Permission requests are routed to the core through
  `--permission-prompt-tool`, served by a small stdio MCP server that is the core
  binary itself in a subcommand (`driver-core mcp-bridge --session <id>`), which
  forwards to the core socket. This bridge is the seam for the M2 gateway.

## Storage (spec "Storage layout")

- Repo: `.driver/project.toml`, `.driver/board/<id>.md` (Markdown with a small
  front-matter header), later guidelines/checks/skills/plugins.
- App data (`dirs::data_dir()/agentic-driver/`): `projects/<project-id>/events.db`
  (SQLite, append-only), `agreement.toml`, `worktrees/`. Worktrees never live
  inside the checkout.

## Rules for everyone working here

- Stay inside the crate(s) you were assigned. Need a change elsewhere: say so in
  your final report instead of editing it.
- Use your own `CARGO_TARGET_DIR` when told to, so parallel builds do not block.
- Tests that need a git repo create one in a temp dir. Never run git commands
  that modify this repository itself (no commits, no branches, no worktrees here).
- Tests that call the real `claude` CLI must be `#[ignore]` and use the cheapest
  model with tiny prompts.
- Report honestly: what is verified by a run, what is only compiled, what is missing.

## Phase 2: plugins, web panels, audit loop (spec M3 + M4, plus the part of M2 they need)

M1 is done (see README.md, docs/RPC.md, docs/claude-adapter-notes.md). This phase adds:

- **Gateway (the slice of M2 that plugins and audit need).** The per-session stdio MCP
  server (`driver-core mcp-bridge`) grows from "permission prompt only" into the
  gateway: it exposes exactly one extra tool, `driver`, with verbs `find`, `describe`,
  `call` (spec "MCP gateway and context budget"). Behind it: a tool registry in the core
  with built-in tools (board, plugins, checks, proposals, event-log reads for audits)
  and the tools of active plugins. Every definition served and every call is recorded
  as an event with an estimated token size (label: estimate). External MCP connections
  and the usage *view* stay out of scope; the events they would read are recorded.
- **Plugins (M3).** `.driver/plugins/<name>/{plugin.toml, server/, ui/}`; lifecycle
  Created → Pending (inbox activation request showing manifest, capabilities, code) →
  Active (one click) → Edited (restart/reload; capability change → Pending) →
  Disabled/removed; personal library under app data with promote / copy-in / "library
  is newer" notice. Plugin servers are child processes of the core speaking MCP over
  stdio; killed when the project closes or the plugin is disabled.
- **Web panels (M3).** Panels follow the MCP Apps extension: HTML resources under
  `ui://` declared by the plugin's server, rendered by the shell in a sandboxed web
  view, JSON-RPC over postMessage to the host, which proxies tools/resources of that
  plugin's own server only. Network closed unless the manifest declares domains. A
  panel may offer text for the current session: it arrives as a draft, never sent.
- **Audit loop (M4).** New library crate `crates/driver-audit` (pure logic, no IO on
  the core's state): signals from events, hint triggers, proposal model and
  application, check runner, guideline renderer, dead-reference detection. The core
  wires it: checks before every review, hints in the inbox, on-demand audit session
  with a 150,000-token pause, proposals inbox, reference-repo extraction, manual.md.

Rules added for this phase:
- The user is running the app for daily work. NEVER touch the default socket, the
  default data dir (`%LOCALAPPDATA%\agentic-driver`), `dist\`, or any running
  `driver-core`/`driver-shell` process you did not start. Always use an isolated
  `--socket` + `--data-dir` and throwaway repos in temp dirs; only kill PIDs you spawned.
- Do not run `run.ps1` (it replaces `dist\`). The orchestrator refreshes dist at the end.
- The trust boundary (spec "Trust boundary") is a hard requirement: no gateway tool
  writes user-only state; proposals are the only path for skills, guidelines, checks,
  manual guide and agreement changes; plugin activation and capability changes need
  the user; the agent cannot set a card Done.
