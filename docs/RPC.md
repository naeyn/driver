# driver-core RPC contract

How the shell (and `driverctl`, and the core's own `mcp-bridge`) talk to
`driver-core`. The Rust types in `crates/driver-proto` are the source of truth. This
file explains them, adds the semantics the types cannot express, and lists the main
call sequences. Protocol version: **1** (`driver_proto::PROTOCOL_VERSION`).

Compatibility rule: changes are additive. New methods, notifications, error codes and
optional fields (`#[serde(default)]`) may appear; nothing is renamed or removed without
bumping `PROTOCOL_VERSION`. Clients must ignore unknown fields and unknown
notification methods.

Note for Rust clients: added fields are optional on the wire but are still required in
struct literals. Since the first draft, `Card.order`, `CardMoveParams.index` and
`GitRefusal.message` were added; with the gateway and plugins, `Session.tool_scope`,
`Session.cards`, `InboxItem.plugin` and `ProjectSettings.max_tool_result_tokens`
(plus new enum variants: `InboxKind::PluginActivation`, `EventData::{ToolUsage,
DraftOffered, PluginChanged}`, error codes 1070–1073). The result type of `project.snapshot` is
`ProjectSnapshotResult` (the marker type `methods::ProjectSnapshot` names the method).
The classifier option added `ProjectSettings.permission_classifier`,
`SessionStartExtra.permission_classifier`, `Session.permission_classifier` and
`EventData::{ClassifierDenied, ClassifierInactive}`. "Resolve in session" added the
method `review.resolve_conflicts` (`ReviewResolveConflictsParams`) and
`Changeset.conflicts`. External MCP servers added the `mcp.*` methods (`McpSaveParams`,
`McpRef`, `McpSetEnabledParams`, `McpApproveParams`, `McpSecret*`), `McpServerInfo`,
the notifications `mcp.updated` / `mcp.removed`, `InboxKind::McpApproval` with
`InboxItem.mcp` and error codes 1074–1075. Questions added the methods `question.list` /
`question.answer`, the notifications `question.requested` / `question.resolved`,
`ProjectSnapshotResult.questions`, `InboxItem.question` and the enum variants
`SessionState::WaitingAnswer`, `InboxKind::Question` and
`EventData::{QuestionAsked, QuestionResolved}`.
Effort and quick chat added `Effort`, `SessionStartParams.effort`, `Session.effort`,
`Session.archived`, `ProjectSettings.default_effort`, `BackendInfo.efforts`,
`BackendCapabilities.effort_selection`, the methods `session.set_options` and
`quick.get` / `quick.send` / `quick.new` / `quick.list` / `quick.open`, and the enum
variant `ToolScope::Quick`.
The session-flow improvements added `ProjectSettings.worktree_setup`,
`ProjectSettings.worktree_setup_timeout_secs`, `ProjectSettings.auto_resolve_conflicts`,
`ReviewApproveParams.stash_overlap`, `Changeset.untested` and `Card.follows`.
Committed proposals added `ProjectSettings.commit_accepted_proposals`,
`ProposalDecideResult.commit` / `commit_skipped` and the events `proposal_committed` and
`branch_updated`. `SessionStopParams` (`session.stop {card_to}`) and
`ReviewDiscardParams.card_to` let the user send the card to ready, backlog or done.
Quick chats gained `board.create`, `board.update` and `board.move` (never `focus` or
`include`).
Side questions added the method `session.btw`, the notification
`btw.done` and the event `side_question`.
Card relations added `Card.depends_on`, `CardCreateParams.depends_on` and
`CardUpdateParams.depends_on`; the usage view added the method `usage.summary`.
Usage-limit resumes added `Session.usage_limit`, `ProjectSettings.usage_limit_action`,
the method `session.limit_action`, the notification `session.limit_reset` and the event
`limit_reset`. Keep-awake added `ProjectSettings.keep_awake`.
Checkpoints added the method `session.edit_from` and the event `edit_from`.
Review guides added the methods `review.guide` and `review.write_guide`, the notification
`review.guide_done` and `ProjectSettings.review_guide_instructions`.
Goals added `SessionStartParams.goal` and `Session.goal`.
Settle hooks added `ProjectSettings.settle_command` and `ProjectSettings.stop_on_settle`.
Untrusted-text framing changed the text of `panel.message` drafts (`session.draft`,
`draft_offered`): invisible characters are removed and a word joiner (U+2060) goes before
a `/` or `@` that starts a line, outside fenced code blocks.
Plan limits added the method `usage.limits`.
Images added `SessionSendParams.images` and `QuickSendParams.images` (`ImageInput`), the
method `blob.path` (`BlobPathParams` / `BlobPathResult`), `ImageRef` and the `images`
field of the events `user_message` and `tool_result`.
Task plans added `Card.parent`, `Card.model` and `Card.effort`, the same three fields on
`CardCreateParams` and `CardUpdateParams` (`null` clears on update),
`CardListParams.parent` and the gateway tool `board.plan`.
Orchestrators added `ToolScope::Plan`, `Session.parent_session`, the `parent_session`
field of the `session_started` event, `MessageOrigin::Orchestrator`,
`ProjectSettings.plan_parallel` and the gateway tools `plan.start`, `plan.status`,
`plan.send` and `plan.stop`.
The project manager added `ToolScope::Manage`, `ProjectSettings.manager`
(`ManagerSettings`), the methods `manager.start`, `manager.get` and `manager.save`
(`ManagerStartParams`, `ManagerSaveParams`, `ManagerInfo`), the event `manager_report`
and the gateway tools `manage.start`, `manage.status`, `manage.send`, `manage.stop` and
`manage.report`; `instructions.propose` is open to it too.

Backend ids are `claude-code` (Claude Code CLI) and `fake` (tests only). How the core
drives the Claude CLI is described in `docs/claude-adapter-notes.md`.

---

## 1. Transport

| Item | Value |
|---|---|
| Socket | A per-user local socket named `agentic-driver-core-<user>`, where `<user>` is the login name with every character outside `[A-Za-z0-9_-]` replaced by `_` (`transport::default_socket_name`). On Windows this is the named pipe `\\.\pipe\agentic-driver-core-<user>`. On Linux it is an abstract unix socket. On macOS it is `/tmp/agentic-driver-core-<user>`. |
| Override | `--socket <name>` (core and `driverctl`), or env `DRIVER_SOCKET`. A name that contains a path separator is a socket file path. |
| Framing | One JSON-RPC 2.0 message per line, UTF-8, terminated by `\n`. No batches. Missing or `null` `params` count as `{}`. |
| Multi-client | Any number of connections. Each connection has its own subscription. |
| Single instance | `driver-core serve` first connects to its socket. If a core answers, it exits with status **3** (`EXIT_ALREADY_RUNNING`). |
| Start | If connecting fails, the shell starts `driver-core serve` (detached, no console) and retries for a few seconds. |
| App data | `--data-dir D`, else env `DRIVER_DATA_DIR`, else `dirs::data_local_dir()/agentic-driver`. That is `%LOCALAPPDATA%\agentic-driver` on Windows (Local, not Roaming: the event log and the worktrees are machine-local), `$XDG_DATA_HOME/agentic-driver` on Linux (default `~/.local/share/agentic-driver`) and `~/Library/Application Support/agentic-driver` on macOS. `initialize` reports it as `data_dir`. Layout: `core.token`, `projects.toml`, `logs/core.log` (see Logging below), `projects/<project-id>/{events.db, agreement.toml, sessions/<session-id>/}`, and implementer worktrees at `wt/<project-id>/<short-id>/`. `<short-id>` is the first 12 alphanumerics of the session id, which keeps paths clear of Windows `MAX_PATH`. Plugins and the gateway add `projects/<project-id>/{plugin-approvals.toml, plugin-logs/<name>.log, removed-plugins/<name>-<time>/, spill/<short-id>/}` and the personal plugin library `library/plugins/<name>/` with `library/index.json` (see `docs/plugins.md`). |
| Binaries | `driver-core serve [--socket N] [--data-dir D] [--claude-bin PATH] [--enable-fake-backend]` (env `DRIVER_CLAUDE_BIN`, log filter `DRIVER_LOG`), `driver-core mcp-bridge --session ID [--socket N]` (spawned by the backend with env `DRIVER_BRIDGE_SECRET`, not by clients), `driver-core --version`, and `driverctl [--socket N] [--data-dir D] call <method> [json\|-] [--follow]` (exit 2 on an RPC error), `driverctl tail [--events] [--project P] [--session S]`, `driverctl methods`. |

On exit (the `shutdown` method or Ctrl-C) the core sends
`core.shutdown` and kills every backend process. It keeps session state, so the
sessions can be resumed later.

### Logging

`driver-core serve` logs to stderr and appends to `<data dir>/logs/core.log`
(on Windows by default `%LOCALAPPDATA%\agentic-driver\logs\core.log`). At start a
log file over 10 MB is renamed to `core.log.1`, replacing the previous one. The
default level is `info`: core start and stop; session starts (with `session`,
`project`, `card`, `preset`, `backend`, `model`), refused starts (backend missing),
stops, take-overs, failures and restart interruptions; backend starts and exits
(with the exit status); cut-off turns with their partial usage; merges (`changeset`,
`session`, `project`, `base`, `commit`, `style`) and discards (`changeset`,
`session`, `project`, `kept_at`); and internal errors.

Env `DRIVER_LOG` sets the filter for both outputs, in `tracing` EnvFilter syntax:

| `DRIVER_LOG` | Effect |
|---|---|
| unset | `info,driver_git=warn` |
| `debug` | Everything at debug, including one line per RPC request |
| `info,driver_core::rpc=debug` | The default plus only the request lines |

A request line has the target `driver_core::rpc` and the fields `conn`, `role`
(`user`, `bridge` or `unauthenticated`), `method`, `ms` (duration) and, on an error,
`code`, plus the error message. Requests that fail with `InternalError` (-32603) are
logged at `warn` even without `DRIVER_LOG`. Example (PowerShell):
`$env:DRIVER_LOG = "info,driver_core::rpc=debug"; driver-core serve`. The
`mcp-bridge` logs to stderr only, at `warn` by default. Logs carry no tokens or
bridge secrets. The CLI deny rules cover `{appdata}/logs/**` like the rest of the
app data.

### Caller roles and the token file

Review outcomes and permission answers belong to the user. The agent has no tool for
them. But every process of the user can reach the socket, including the agent's shell
commands. So each connection gets a role from the credential it sends in
`initialize`:

| `InitializeResult.role` | Credential in `initialize` | May call |
|---|---|---|
| `user` | `token`: the content of the token file | every method except `bridge.*` |
| `bridge` | `bridge_secret`: the per-session secret from env `DRIVER_BRIDGE_SECRET` | `bridge.*` only, and only for the session the secret was issued for |
| `unauthenticated` | none, or a wrong one | `initialize` only |

- **Errors.** A wrong or missing credential does not fail `initialize`. The result
  still carries `data_dir`, and `role` says what the connection got. Every later call
  that the role does not allow fails with **`Forbidden` 1050**. For an
  unauthenticated connection, the message names the token file. A client may send
  `initialize` again on the same connection with a credential, and the role is
  replaced.
- **Caller token.** At every start the core writes a new random token (two v4 UUIDs,
  64 hex characters) to the token file, before it listens on the socket. Tokens from
  an earlier run stop working, so read the file again on every reconnect.
- **Where the token file is.** It is always `<data dir>/core.token`, where
  `<data dir>` is the core's app-data root (`driver_proto::transport::token_file`):

  | The core was started with | Token file |
  |---|---|
  | defaults, Windows | `%LOCALAPPDATA%\agentic-driver\core.token`, e.g. `C:\Users\<user>\AppData\Local\agentic-driver\core.token` |
  | defaults, Linux | `$XDG_DATA_HOME/agentic-driver/core.token`, default `~/.local/share/agentic-driver/core.token` |
  | defaults, macOS | `~/Library/Application Support/agentic-driver/core.token` |
  | `--data-dir D`, or env `DRIVER_DATA_DIR=D` (when there is no `--data-dir`) | `D/core.token` |

  A client that does not know which data dir the core uses (for example, the core
  was started with `--data-dir`) can `initialize` without a token, read `data_dir`
  from the result, read `<data_dir>/core.token`, and `initialize` again on the same
  connection. `driverctl` reads the file from `--data-dir`, else `DRIVER_DATA_DIR`,
  else the default. If the core refuses that token, it falls back to the reported
  `data_dir`.
- **Bridge secret.** For each backend process, the core issues a random secret bound
  to the session. It writes the secret into the MCP config it generates for the CLI:
  `<data dir>/projects/<project-id>/sessions/<session-id>/mcp.json`, at
  `mcpServers.driver.env.DRIVER_BRIDGE_SECRET`. The CLI starts
  `driver-core mcp-bridge` with that environment, and the bridge sends the secret as
  `bridge_secret`. The core keeps secrets in memory only. A secret ends when its
  session finishes or the core exits.
- **File permissions.** The token file and `mcp.json` are user-only:
  - On Windows, a protected DACL grants only the current user.
  - On unix, the files are mode 0600 and the core creates the data dir with mode
    0700.
- **The agent may not read them.** The compiled agreement carries protected rules
  (source `protected`) that:
  - deny reading `{appdata}/core.token`, `{appdata}/projects/*/agreement.toml*` and
    `{appdata}/projects/*/sessions/**`;
  - deny edits anywhere in app data except the session's own worktree;
  - deny shell commands that mention `core.token` (any case, anywhere in the
    command).

  The core enforces these in its permission path, for every request that reaches
  the bridge. It also refuses `Grep` over app data or over a directory that contains
  it.

  When a session's process starts, the core also passes them to the Claude CLI as
  `--disallowedTools`, with this machine's absolute paths. For example:
  `Read(//c/Users/<user>/AppData/Local/agentic-driver/core.token)`,
  `Edit(//c/…/agentic-driver/projects/**)` and `Bash(*core.token*)`. The CLI then
  refuses them even when the user's own Claude settings allow the tool, and it
  applies `Read` rules to Grep and Glob too. Because these paths are
  machine-specific, `agreement.compile` and `CompiledAgreement.backend_args` show
  `{appdata}` patterns instead.

  Two parts are not expressed on the CLI side and are enforced by the core only:
  edits to other sessions' worktrees (`wt/`, where the session's own worktree also
  lives) and `Grep` over a parent directory.
- **This is defence in depth, not containment.** It stops an agent from calling
  `review.approve`, `permission.answer` or another user method through the socket,
  whether it does so by accident or because a casual prompt injection told it to. It
  does not stop a same-user process that sets out to get the token:
  - Shell commands run as the user, and the core sees only their text. A script, an
    alias, a wildcard (`*.token`), an encoded path or a copy of the file gets past
    the mention rule.
  - The file ACL keeps out other users, not the user's own processes.

  Containment needs a sandbox (another OS user, a container), which M1 does not
  have.

## 2. Handshake, subscription, resync

1. `initialize {protocol_version: 1, client_name, client_version?, token?, bridge_secret?}`
   returns `{protocol_version, core_version, pid, data_dir, socket, backends, role}`.
   - Call it first on every connection. A different protocol version gets
     `VersionMismatch` (1001).
   - Send `token`: without a valid one, every other call fails with `Forbidden` 1050
     (see §1, Caller roles).
   - `token` and `bridge_secret` are `InitializeAuth`. Merge them into the params
     object. They are kept out of `InitializeParams` so that existing struct
     literals stay valid.
2. `subscribe {project_ids?, events?, session_ids?}` returns `{last_seq: {project_id: seq}}`.
   - Object notifications (below) are always sent to subscribed connections, filtered by `project_ids`.
   - The high-volume `event` notifications are sent only with `events: true`, optionally filtered by `session_ids`.
   - Calling `subscribe` again replaces the filter.
   - `unsubscribe` stops all notifications.
3. Open each project with **`project.snapshot`** (one round trip; see §4).

### Notifications (core → client)

| Method | Params | When |
|---|---|---|
| `event` | `{event: Event}` | Every event-log entry (only with `events: true`). `seq` is strictly increasing and gap-free per project. |
| `session.updated` | `Session` | Any change to a session: state, live, usage, changeset_id, … |
| `card.updated` | `{project_id, card}` | Card created, edited or moved, including order changes of other cards in the column. |
| `card.deleted` | `{project_id, card_id}` | |
| `changeset.updated` | `Changeset` | Any change to a changeset. A higher `revision` than the one shown means the diff changed (§5). |
| `permission.requested` | `PermissionRequest` | A request waits for the user. |
| `permission.resolved` | `PermissionRequest` | Decided by the user or a rule, or cancelled (interrupt, take-over, stop, core exit). |
| `question.requested` | `QuestionRequest` | The agent asked the user a question or presented a plan; it waits (see Questions). |
| `question.resolved` | `QuestionRequest` | Answered, skipped, or withdrawn (`cancelled`: interrupt, take-over, stop, the backend's own cancel, core restart). |
| `inbox.updated` | `InboxItem` | Item added or resolved. |
| `project.updated` | `Project` | Settings changed, or the project was opened or closed. |
| `agreement.updated` | `{project_id, agreement}` | |
| `core.shutdown` | `{reason}` | The core is exiting and the connection closes next. |
| `lagged` | `{missed}` | This connection fell behind the 4096-entry ring and `missed` notifications were dropped. |
| `plugin.updated` | `PluginInfo` | A plugin was detected, or changed state, tools or files. |
| `plugin.removed` | `{project_id, name}` | Its folder is gone (deleted by hand, or `plugin.remove`). |
| `mcp.updated` | `McpServerInfo` | An external MCP server was added or changed definition, state, tools or usage (see External MCP servers). Never carries a secret value. |
| `mcp.removed` | `{project_id, name}` | The server is no longer seen by this project (removed, or its definition is gone). |
| `panel.reload` | `{project_id, name}` | The plugin's code changed (or `plugin.restart`) and its server is up again: `panel.fetch` its open panels again. |
| `panel.tool_result` | `{project_id, plugin, tool, resource_uri?, session_id?, arguments, result}` | An agent called a tool of this plugin through the gateway. `tool` is the server's own name, `result` its MCP `CallToolResult` before spilling. Forward it to that plugin's open panels as MCP Apps `ui/notifications/tool-input` and `ui/notifications/tool-result` (the panel showing `resource_uri` first). |
| `session.draft` | `{project_id, session_id?, plugin, panel?, text}` | A panel offered text (`panel.message`). Put it in the session's message field as a draft for the user to edit and send. **Never send it automatically.** No `session_id`: the session the user has open. |
| `btw.done` | `{project_id, session_id, btw_id, text, usage, error?}` | The answer to a `session.btw` side question (`text` is markdown). With `error` it could not be answered and `text` is empty. Exactly one per `btw_id`; it can arrive before the `session.btw` reply. |
| `review.guide_done` | `{project_id, changeset_id, error?}` | A `review.write_guide` finished. Without `error` the guide is stored; fetch it with `review.guide`. With `error` none was written (the previous guide, if any, is kept). |
| `session.limit_reset` | `{project_id, session_id, action, resets_at, outcome, detail?}` | The usage limit that stopped the session's turn has reset and its armed action ran (see "Usage limit" under Sessions). `outcome`: `resumed` (sent the continue message), `ready` (snoozed: the session can continue now; also an inbox notice), `skipped` (`detail` says why) or `failed` (`detail` is the error). |
| `proposal.updated` | `{project_id, proposal}` | An audit proposal was created (by `audit.propose`, `instructions.propose`, `init.submit` or the core's own model-free analyses) or decided (`proposal.decide`, or `inbox.resolve` on its item). |
| `checks.updated` | `{project_id, changeset_id?, revision?, running, results?}` | Checks started (`running: true`, no `results`) or finished for a changeset revision, or for the user's checkout (no `changeset_id`; `check.run`). |
| `skill.updated` | `{project_id, names}` | Skills changed: `skill.save` / `promote` / `library.*` / `remove`, or an accepted skill proposal. Call `skill.list` again. |
| `instructions.updated` | `{project_id, paths}` | The core rewrote its block in CLAUDE.md (or placed skills) after an accepted proposal. `paths` are the files it wrote, relative to the checkout. |
| `init.updated` | `{project_id, status, outcome?}` | Init mode changed state (`InitStatus`); `outcome` is set once the agent submitted results (`outcome_ready`). |

Object notifications carry the **full current object**, so a client can replace its
copy without asking again.

### Resync rules

- **After `lagged`.** For every project the client shows, call
  `project.snapshot {project_id}` and replace the local copies of the project, cards,
  sessions, queue, inbox, permissions and questions. For every open transcript, call
  `session.transcript {session_id, after_seq: <highest seq the client has>}` (page
  while `more`). Keep processing notifications while doing this. Duplicates are
  harmless: objects are full replacements, and events are de-duplicated by `seq`.
- **On `core.shutdown`, or if the connection drops.** Reconnect, starting a core if
  none answers. Then `initialize`, `subscribe`, `project.snapshot` for every project
  that was shown (by `project_id`; the core reopens previously open projects at
  start), and `session.transcript {after_seq}` for open transcripts. Busy sessions
  come back as `interrupted` with `live: false`. `session.resume` without text
  continues their work; a `session.send` resumes them with that message instead.
- **Ordering caveat.** A snapshot is not one atomic read across objects. `last_seq`
  is read first, and a change racing with the snapshot shows up both in the snapshot
  and as a notification. Treat notifications as authoritative replacements, and
  de-duplicate events by `seq`. Subscribe *before* taking the snapshot so nothing
  falls in between.
- **Transcripts.** `session.transcript` returns the events of one session from the
  log (`after_seq`, `limit` ≤ 10000, `more`). A late client replays from 0, then
  follows `event` notifications.

## 3. Methods

Params and results are the structs in `driver_proto::methods`. Every method may also
fail with -32602 (bad params), 1004 (unknown id), 1011 (project not open), 1050
(the connection's role may not call it, §1) or 1060 (shutting down).

### Core

| Method | Params → Result | Notes |
|---|---|---|
| `initialize` | `InitializeParams` → `InitializeResult` | Required first. |
| `shutdown` | `{}` → `{}` | Kills backends, keeps state, exits with code 0. |
| `subscribe` | `SubscribeParams` → `{last_seq}` | |
| `unsubscribe` | `{}` → `{}` | |
| `blob.path` | `{sha256}` → `{path, media_type, size}` | Where the core keeps an image of a message or tool result (`ImageRef.sha256` from a `user_message` or `tool_result` event): `<data dir>/blobs/<sha256>.<ext>`, with forward slashes. Clients read or open the file themselves. Fails with 1004 for a hash the core does not have (or that is not a SHA-256 hex string). |
| `backend.list` | `{}` → `{backends: [BackendInfo]}` | `claude-code` (`available` if the CLI was found on `PATH`, in `~/.local/bin`, in `%APPDATA%\npm`, or at `DRIVER_CLAUDE_BIN`), plus the scripted `fake` with `--enable-fake-backend` (tests). Includes capabilities, model aliases and `efforts` (the reasoning effort levels the backend accepts, lowest first: `low`, `medium`, `high`, `xhigh`, `max` for Claude Code; empty without `capabilities.effort_selection`). Looks again for a missing backend, and asks an installed Claude Code whether it is logged in (`claude auth status`, about 0.2 s): if not, `problem` holds what the user should do. `problem` is absent when the backend is ready or the core cannot tell. |

### Projects

| Method | Params → Result | Notes |
|---|---|---|
| `project.open` | `{path}` → `Project` | Resolves the repo root. Creates `.driver/project.toml` and applies the commit rule. Recovers sessions, permissions and leftovers, then prunes expired discards. Outside a git repo it fails with `NotAGitRepo` 1010 and `data {path, can_init}`. |
| `project.init_git` | `{path}` → `Project` | `git init`, then open. |
| `project.list` | `{}` → `{projects}` | Known projects with an `open` flag. |
| `project.get` | `{project_id}` → `Project` | |
| `project.update_settings` | `{project_id, settings}` → `Project` | Rewrites `.driver/project.toml` and applies `commit_rule` (`commit`: `.driver/` is meant to be committed by the user; or `exclude_locally`: added to `.git/info/exclude`, never to `.gitignore`). A changed `default_preset` also becomes `agreement.preset`, the base of `agreement.compile` previews, and is announced with `agreement.updated`. `inherit_user_mcp` (default `true`) lets Claude Code sessions load the user's own MCP servers (their global and project config) next to the driver's; `false` passes `--strict-mcp-config`, so only the driver's server starts (faster start, less context). Applies to sessions started (or resumed) afterwards. `max_tool_result_tokens` (optional, default 10000, `0` = never) is the largest gateway tool result, in estimated tokens, handed to the agent as is; larger results are spilled to a file (see Gateway below). `permission_classifier` (default `false`, omitted while `false`) lets Claude Code's classifier decide what would otherwise be asked in Pair and Implementer work sessions (see "Classifier option" under Permissions); it applies to sessions started (or resumed) afterwards. `default_effort` (optional, omitted while unset) is the reasoning effort for sessions and quick chats that do not choose one; unset passes no `--effort`, so the backend decides. `worktree_setup` (optional) is a shell command run in every new Implementer worktree before the agent's first message (`cmd.exe` on Windows, `bash` elsewhere), for what a fresh checkout lacks (dependencies, generated files); it is recorded as a task (`task_started {task_id: "worktree-setup", kind: "setup"}`, then `task_finished` with `status` `completed`, `failed` or `timed out`), and a failure does not stop the session: the agent's first message says what ran and ends with the output tail. `worktree_setup_timeout_secs` (optional, default 600) bounds it. `auto_resolve_conflicts` (default `true`): see §5. `commit_accepted_proposals` (default `true`): an accepted proposal is committed and merged into the worktree sessions (see `proposal.decide`); `false` leaves its files uncommitted in the checkout. `settle_command` (optional) is a shell command run in an Implementer's worktree when its work is settled, before the worktree is removed: its changeset merged (`review.approve`), or its card sent to done (`session.stop {card_to: "done"}` with nothing queued, `review.discard {card_to: "done"}`); e.g. `docker compose down`. Same shells as `worktree_setup`, at most 300 s. `stop_on_settle` (default `false`, omitted while `false`) then also stops the processes the core started (its descendants) that still run from the worktree (Windows: executable in it or command line naming it; Linux: working directory or executable in it); programs the user started are never stopped. Hooks run one at a time across the core and are recorded as a task (`task_started {task_id: "worktree-settle", kind: "settle"}`, then `task_finished` with `status` `completed`, `failed` or `timed out` and the output tail and stopped processes as `summary`); a failure never stops the merge, stop or discard. |
| `project.close` | `{project_id}` → `{}` | Stops the project's sessions. State stays on disk. |
| **`project.snapshot`** | `{project_id?` *or* `path?, include_final?}` → `ProjectSnapshotResult` | `{project, cards, sessions, queue, inbox, permissions, questions, last_seq}`. Pass exactly one of `project_id` / `path`, else -32602. With `path` the project is opened first, with the same errors as `project.open`. `include_final` also returns finished/failed sessions and merged/discarded changesets. Cards are in board order. `inbox` holds open items only, `permissions` pending requests only, `questions` pending questions only (missing from an older core: treat as empty). |

Measured with the release build on Windows: a temp repo with 50 files and one commit,
a fresh data dir, and the median of 7 runs over the socket.

| Snapshot call | Time |
|---|---|
| `{path}` of a new project (first-open setup and reconciliation) | ~420 ms |
| `{project_id}` right after that | ~30 ms |
| `{project_id}` with 20 cards | ~32 ms |
| `{path}` of an already open project | ~80 ms |

Most of the time goes to git processes, at about 25 ms each on Windows.

### Board (cards are files: `.driver/board/<card-id>.md`)

| Method | Params → Result | Notes |
|---|---|---|
| `card.list` | `{project_id, state?, parent?}` → `{cards}` | In **board order** (§6). With `parent`: only that card's children (its plan), in dependency order (see Plans below). |
| `card.get` | `{project_id, card_id}` → `Card` | |
| `card.create` | `{project_id, title, description?, acceptance?, state?, depends_on?, parent?, model?, effort?}` → `Card` | Default column `backlog`; `done` is refused. Appended at the end of the column. `depends_on`: see Dependencies below; `parent`, `model`, `effort`: see Plans below. |
| `card.update` | `{project_id, card_id, title?, description?, acceptance?, depends_on?, parent?, model?, effort?}` → `Card` | `depends_on` replaces the list (`[]` clears it). `parent`, `model`, `effort`: `null` clears them. |
| **`card.move`** | `{project_id, card_id, state, index?}` → `Card` | Changes column and/or position. Clients act for the user, so `done` is allowed. See §6 for `index`. |
| `card.delete` | `{project_id, card_id}` → `{}` | Also removes the card from every `depends_on` naming it and clears `parent` on its children (each such card gets `card.updated`). |

Automatic transitions:

| Trigger | Column |
|---|---|
| `session.start` on a card (not a Reviewer) | `in_progress` |
| Changeset queued (an implementer's turn ended with changes) | `review` |
| `review.approve` (merged) | `done` |
| `review.discard` | `card_to` (default `ready`) |
| The last open session of an `in_progress` card finished (stopped without work for review), or a non-implementing session (Advisor, Pair) failed and none is left | `ready` (a `session.stop {card_to}`: that column) |
| `session.resume` of a session whose card is `ready` (not a Reviewer) | `in_progress` |
| Reverse mode: the session's first `board.create`, or the core's fallback card (see Sessions) | `in_progress` (Reviewer: `ready`) |
| `board.focus` (gateway): the new card / the previous card | `in_progress` / `ready` |
| `board.include` or `board.create {this_session: true}` (gateway): the included card | the session card's column (`in_progress`, or `review` once its changeset is queued) |

A session's included cards (`Session.also_card_ids`) follow its card through every
transition above (queued, merged, discarded, released, resumed), except an included
card that is `done` or that another open session works on.

Nothing else moves a card to `done`; only the merge does, or the user with
`card.move`.

**Agent cards.** Agents never write `.driver/board/` directly: it is a protected path
(user-only). They use the gateway's `board.*` tools (see Gateway below), which go
through the same board code as these methods and publish the same `card.updated`
notifications. What an agent may do:

- `board.create` makes a card with `author: agent`, in `ready` (default) or
  `backlog`; any other state is refused. Every card a session creates lists that
  session in `Card.sessions` (first, so `sessions[0]` is its creator), except a
  quick chat's (below). `follows`
  names an earlier card the new one follows up (a fix, or the rest of its work):
  it must exist, and is stored as `Card.follows` (header key `follows`).
- Tools that take `card_id` also accept `id` and `card`.
- A quick chat (`ToolScope::Quick`) has `board.create`, `board.update` and
  `board.move`, to write down cards for ideas that come up, but never works on a
  card: `board.focus` and `board.include` are not in its gateway, `board.create
  {this_session: true}` is refused with -32602, and its cards are not linked to it
  (`Card.sessions` stays empty; the `card_created` event names the chat). They wait
  in `ready` or `backlog` for a task session.
- `board.update` and `board.move` work only on `author: agent` cards that are not
  `done`. `board.move` goes to `ready` or `backlog` only, and refuses a card in
  `review`, the session's own card and a card another session works on.
- `board.focus` makes a card the session's current card (not for Reviewers): refused
  for `done` or `review` cards, cards another session works on, and once the
  session's changeset exists (one implementer session = one changeset).
- `board.include` (or `board.create {this_session: true}`) adds a card to the
  session's work besides its current card (`Session.also_card_ids`; without a current
  card it acts like `board.focus`). One changeset can so cover several cards: they go
  to `review` with it and to `done` when it merges. Refused for Reviewers and for the
  same cards as `board.focus`. `board.move` of an included card takes it out of the
  session's work.
- Dependencies (see below): `board.create {depends_on}` and `board.update
  {depends_on | add_depends_on | remove_depends_on}` set them; `board.list` rows end
  with `blocked_by: <ids>` for open dependencies, and `board.list {actionable: true}`
  lists only unblocked `ready` cards plus a count of the blocked ones; `board.get`
  shows `depends_on` and `blocks` as `id · title · state` lines; `board.focus`,
  `board.include` and reverse-mode adoption of a blocked card succeed with a
  warning naming the open dependencies.
- Plans (see below): `board.create {parent, model?, effort?}` adds a step to any
  card's plan, the user's cards included; `board.update {parent?, model?, effort?}`
  changes them on agent cards (`null` clears). `board.plan {card_id?}` (default: the
  session's card) reads a plan: one row per child in dependency order with state,
  `blocked_by`, model, effort and the latest session with its state, plus `n/m done`.
  `board.list` rows name the parent (`step of <id>`) and a card's own plan progress
  (`plan: n/m done`); `board.get` shows `parent`, `plan`, `model` and `effort`.
- No gateway tool sets `done`, deletes a card or edits a card the user wrote.

**Dependencies.** `Card.depends_on` (header key `depends_on: [card-a, card-b]`)
lists the cards that must be `done` before this one. Only this list is stored; a
card *blocks* the cards that depend on it, and is *blocked by* its dependencies that
are not `done`. Clients derive both from `card.list`. Setting it refuses (-32602) a
card depending on itself, an unknown card and a cycle (the message names the path),
and drops duplicates. Deleting a card strips it from its dependents; an id that is
still dangling (a hand edit) counts as satisfied. Being blocked is advice only: no
method refuses to start or move a blocked card. Since only the user (`card.move`)
or a merge sets `done`, agents never see a card become unblocked; the shell tells the
user which cards a move to `done` unblocked.

**Plans.** `Card.parent` (header key `parent: card-12`) makes a card a step of
another; a card's *plan* is its children. Setting it refuses (-32602) an unknown card,
the card itself and any of its descendants (the message names the path). An agent's
`board.create` / `board.update` also refuses a parent that is done; the user may still
add steps to it. Deleting a card clears `parent` on its children. A plan's order is the dependency order among
the children (`depends_on` between them; dependencies on other cards are ignored for
the order), otherwise board order. Plans may nest. The parent never moves on its own
because its children are done. `Card.model` (header key `model`) and `Card.effort`
(header key `effort`) are what `session.start` on the card uses when the session has
no `model` / `effort` of its own, before the project's `default_model` /
`default_effort`. An `effort` the core cannot read is kept in the file as written and
ignored.

### Working agreement (user-only state in app data, never in the repo)

| Method | Params → Result | Notes |
|---|---|---|
| `agreement.get` | `{project_id}` → `AgreementView` | Includes `{agreement, compiled, path}`. |
| `agreement.set` | `{project_id, agreement}` → `AgreementView` | Applies to sessions started afterwards. Protected paths and the per-card overrides (`agreement.cards`) live here. |
| `agreement.compile` | `{project_id, preset?, card_id?, workspace?}` → `CompiledAgreement` | Dry run: baseline mode, rules, summary, backend args. |

Every preset may run the read-only `git status`, `diff`, `log`, `show` and `blame`.
The Implementer preset (in its own worktree) also runs `git add`, `commit`, `merge`,
`rebase` and `checkout` without asking: what it needs to commit and to bring its
branch up to date with a moved base (`review.resolve_conflicts`, `review.request_update`). `git push`, `pull`, `fetch` and `remote` touch a
remote and stay `ask` rules. These rules are part of `compiled.rules`, so the shell's
agreement view lists them.

### Sessions

| Method | Params → Result | Notes |
|---|---|---|
| `session.start` | `{project_id, card_id?, backend?, preset?, model?, effort?, prompt?, review_changeset?, goal?, cards?, tool_scope?, permission_classifier?}` → `Session` | `effort` (`low|medium|high|xhigh|max`) is the reasoning effort; without it the project's `settings.default_effort` applies, and with neither the backend picks (no `--effort` flag). A backend without `effort_selection` refuses an explicit `effort` with -32602. `cards`, `tool_scope` and `permission_classifier` are `SessionStartExtra` (merge them into the params object, like `InitializeAuth`): `cards: "create"` starts a **reverse-mode** session (below); `tool_scope` (`work` default, `audit`, `init`, `plan`) picks the gateway tools the session can find (`quick` is refused with -32602: quick chats start with `quick.send`; `plan` starts an orchestrator, see "Orchestrators" below); `permission_classifier` overrides the project setting for this session (Pair and Implementer work sessions only; others ignore it; the result is in `Session.permission_classifier`). A free-standing session needs `prompt`. Without `preset`, the card's override in the agreement (`agreement.cards`) applies, else the project's `settings.default_preset`. The chosen preset is in `Session.preset`. Implementers get a worktree at `<data dir>/wt/<project-id>/<short-id>` with branch `driver/<session-id>`. Fails with `SessionCapReached` 1021 or `CheckoutBusy` 1022 (one Pair session per checkout). Fails with `BackendError` 1040 and a message that says what to do when the backend cannot be found (for Claude Code: install it, or fix `DRIVER_CLAUDE_BIN`); the core looks again before refusing, so an install since the core started is picked up. It also asks `claude auth status` first: when Claude Code is not logged in, the start fails the same way (1040, no session is created) with a message that says to run `claude` and `/login`. The check is skipped when credentials come from the environment (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`) or a third-party provider is configured, and an older CLI without `auth status` counts as ready. A login that is rejected later still fails the turn with that advice. The first message is the card text plus `prompt`. `goal` (the shell offers the card's acceptance notes) is a condition the agent keeps working toward: see "Goals" below. |
| `session.list` | `{project_id?, card_id?, include_final?}` → `{sessions}` | Quick chats are left out (`quick.list`). |
| `session.get` | `{session_id}` → `Session` | |
| `session.send` | `{session_id, text, images?}` → `Session` | `images` (optional): `[{media_type, data}]`, `data` base64; see "Images" below. `text` may then be empty. Resumes the backend when no process is live, e.g. after a restart. Fails with 1020 when the session is `taken_over` or `finished`, or while `stopping`. |
| `session.interrupt` | `{session_id}` → `Session` | Ends the running turn and cancels its pending permission requests. The process stays, so the state becomes `idle` (with `session_state_changed.reason` `interrupted`) when the backend confirms; watch `session.updated`. `interrupted` is only used when no process is left (core restart, `project.close`, a cut-off turn of a stopping core). |
| `session.stop` | `{session_id, card_to?}` → `Session` | Refused with -32602 for a quick chat (use `quick.new`). **Replies at once** with `stopping: true` and the state unchanged; the rest happens in the background, with `session.updated` notifications, and ends with an update that has `stopping: false` and the final state. Watch for that (or poll `session.get`). Meanwhile `session.send`, `session.resume` and `session.take_over` fail with 1020, and a second `session.stop` returns the current snapshot. Pending permission requests are cancelled at once. In the background the core interrupts a running turn, closes the backend's input, and kills it after 5 s. That exit is expected: its `backend_exited` event has `code` and `error` both `null`. For an implementer, the core first captures the worktree's work, including uncommitted changes. **With work**, the changeset is in the review queue (`changeset.updated`, card moves to `review`), and the session returns `idle` with `changeset_id` set. The review decides from there. **Without work**, the session becomes `finished`, and its worktree and branch are removed at once. If git refuses (for example, commits whose net diff is empty), a `leftover` inbox item appears instead. If capturing fails, the session stays `idle` with `error` set and keeps its worktree. Other presets become `finished`. `card_to` (`ready` default, `backlog` or `done`; anything else -32602) is where the session's cards go when it finishes this way and no other session works on them: `done` for work settled without anything to merge, `backlog` for a parked idea. It is ignored when the stop queues work for review. When an implementer's backend exits cleanly on its own, its work is queued the same way, and the session stays `idle`. |
| `session.resume` | `{session_id, text?}` → `Session` | Restarts the backend through the backend's own resume. With `text`, that is the next message. Without it the work continues: the first prompt if it never reached the backend, else, after a cut-off turn (core restart, crash, `interrupted` or `failed` mid-turn), the core sends `Continue where you left off; your previous turn was cut off before it finished.` itself (`user_message` with `origin: core`). If nothing was cut off, it only makes sure a process runs and the session is `idle`. Refused with `BackendError` 1040 while Claude Code is not logged in (the same check as `session.start`). |
| `session.take_over` | `{session_id}` → `HandoffBrief` | Refused with -32602 for a quick chat. **Replies at once.** The state becomes `taken_over` with `stopping: true`, and pending permission requests are cancelled. In the background the core interrupts the turn, ends the process (expected exit: `backend_exited` with `null` code and error), records the workspace tree for the hand-back (`taken_over` event), then publishes `session.updated` with `stopping: false`. **Let the user edit only after `stopping` is false**: edits made earlier would count as the agent's. Fails with 1020 when already taken over, stopping, or final. The brief is assembled without a model call from what is logged at that moment: task, touched files, last plan or todos or message, open permission requests, and `markdown`. |
| `session.hand_back` | `{session_id, note?}` → `Session` | Waits for a take-over that is still stopping. Then the git diff of the user's changes since the take-over is sent as the next message (`origin: hand_back`). In an implementer's worktree the take-over first commits the agent's work so far (as `Agentic Driver`, message `<card title> (agent work, session <short id>)`); the hand-back commits the user's changes separately under the user's git identity with the message `Manual edits during take over`. |
| `session.brief` | `{session_id}` → `HandoffBrief` | Without taking over. |
| `session.transcript` | `{session_id, after_seq?, limit?}` → `EventPage` | `{events, last_seq, more}`. |
| `session.btw` | `{session_id, question}` → `{btw_id}` | A side question about the session (`/btw` in the shell). **Replies at once**; the answer arrives as `btw.done` with the same `btw_id`. The backend answers from a throwaway fork of the session's conversation (Claude Code: `-p --resume <id> --fork-session --no-session-persistence`, run in the session's workspace with the session's model, the read-only tools `Read`, `Grep`, `Glob`, no MCP servers, and a system hint to answer briefly and change nothing). The session itself is not touched: works while it is idle or mid-turn, adds no transcript turn, and its usage totals stay as they are; the fork's cost is recorded as a `side_question` event on the session. Gives up after 5 minutes (`btw.done` with `error`). Fails with -32602 for an empty question, 1004 for an unknown session, and 1020 when the backend cannot answer side questions, the session has no backend conversation yet (`backend_session_id`; it has not started), or its workspace is gone. |
| `session.limit_action` | `{session_id, action: off\|resume\|snooze}` → `Session` | Chooses what happens when the usage limit that stopped the session's last turn resets (`Session.usage_limit`). `resume` sends the core's own continue message (`user_message` with `origin: core`) at `fire_at`; `snooze` sends nothing and, at `fire_at`, raises an inbox notice "Usage limit reset"; `off` disarms. Fails with 1020 when no usage limit stopped the session (see "Usage limit" below). |
| `session.edit_from` | `{session_id, seq}` → `{session, draft, turn?, conversation_rewound, note?}` | "Edit from here" on the session's `user_message` at `seq`: puts the worktree's files back to the state before that message and returns its text as `draft` for the composer. Nothing is sent; the edited message is sent with `session.send`. See "Checkpoints" below. Fails with 1004 when `seq` is not a user message of the session, and with 1020 for a session not in its own worktree (Pair, Advisor, Reviewer, quick chats), one that is not idle or interrupted, is stopping or taken over, has background tasks running, whose changeset was merged or discarded, or when the turn before the message has no checkpoint. |
| `session.set_options` | `{session_id, model?, effort?}` → `Session` | Changes the model and/or effort from the next message. Absent leaves a value as it is; `null` goes back to the default (no flag). Model and effort are command-line flags, so before the next message an idle live process is ended and started again through the backend's resume with the new flags (one more `backend_started` with `resumed: true`); a running turn, an open permission request or question, or a background task keep the old process until the next message after them. Unchanged values change nothing. Fails with 1020 for a finished session, and with -32602 for an `effort` on a backend without `effort_selection`. Works for quick chats. |

The terminal pane opens at `Session.workspace.path`; the core does not run
terminals.

**Usage limit.** A turn that ends without completing while the backend reports its
usage limit as `rejected` with a `resets_at` (the `rate_limit` event), or whose error
names a usage or rate limit (or 429) with a reset time (a Unix time or an RFC 3339
time), sets `Session.usage_limit = {resets_at, turn, action, fire_at, limit_type?}`.
`turn` is the stopped turn's number, `fire_at` is `resets_at` plus 90 seconds, and
`action` starts as the project's `usage_limit_action` (`off`, the default, only offers
it). The same turn and reset time arm only once. The stop is part of the persisted
session, so a core restart re-arms its timer. At `fire_at` the action runs once (a
`limit_reset` event and the `session.limit_reset` notification) unless the session has
finished, failed, is taken over or stopping, is busy, waits for a permission or an
answer, or is paused by its token gate (`outcome: skipped`). Any message sent to the
session, and `session.stop`, clear `usage_limit`.

**Checkpoints.** After every turn of an Implementer session in its own worktree, the
core records the worktree's files (tracked and untracked, not ignored ones) as a commit
`refs/driver/checkpoints/<session>/turn/<n>`, `n` counting the session's `turn_ended`
events. The snapshot is written through a temporary index with the worktree's HEAD as
parent, so the session's index and branch are never touched; its subject keeps the
backend's id of the turn's last assistant message when the turn completed (Claude
Code: the frame `uuid`). `session.edit_from` on user message `m` restores checkpoint
`k`, `k` being the number of turns that ended before `m`, or the session's base commit
when `m` started the first turn: files the agent added since are removed, the branch
stays where it is, and the next turn's capture commits the difference. When the
checkpoint has a resume point, the conversation is rewound too
(`conversation_rewound`): an idle process is ended, and the next start resumes with
Claude Code's `--resume-session-at <uuid>` (kept until the backend reports `init`). The
first message, or a turn without a resume point (cut off, failed), only puts the files
back and says so in `note`. An `edit_from` event (`seq`, `turn?`, `files_written`,
`files_removed`, `conversation_rewound`, `note?`) records it. Checkpoints are deleted
with the worktree and branch (merge, discard, `session.stop` without work); the core's
periodic prune (when a project opens, then hourly) also removes those of sessions that no longer have a branch or worktree.

### Quick chat

A light conversation in the user's checkout for small tasks (git, builds, devops,
questions about the code), where a card and a session are too much. A quick chat is a
`Session` with `tool_scope: quick`, the Pair preset and a `checkout` workspace, so
`session.send`/`resume`/`interrupt`/`transcript`/`set_options`, permission requests
(Pair rules, the classifier option), questions (never answered automatically), usage
and the event log work as for any session. It has no card, worktree, branch,
changeset, review, checkout snapshots before edits or reverse mode. Its gateway
(`ToolScope::Quick`) has `board.create`, `board.update` and `board.move` to write
cards for ideas that come up, but not `board.focus` or `board.include`: it never
works on a card (see Board). It
does not count against `session_cap` and does not make the checkout busy
(`CheckoutBusy` 1022 ignores it). It is left out of `session.list`, the project
snapshot's `sessions` and the session-count audit hint; its signals (corrections,
denials, failures) are mined like any session's. Inbox items of a quick chat name it
`Quick chat: <title>`. The title is the first line of the first message, cut at 60
characters. The system prompt adds: answer briefly and do only what is asked, and
write further work down as cards without implementing them.

At most one **active** chat per project (`archived: false`). It is empty (no session)
until its first message. Chats survive core restarts like any session: the active
one continues through the backend's resume on the next message.

| Method | Params → Result | Notes |
|---|---|---|
| `quick.get` | `{project_id}` → `{chat}` | The active chat; `chat: null` while it is empty. |
| `quick.send` | `{project_id, text, model?, effort?, images?}` → `Session` | `images` as in `session.send`. Sends to the active chat. On the first message the chat is created and its backend started (`model`/`effort` default to the project's `default_model`/`default_effort`). Later, a given `model`/`effort` is applied like `session.set_options` before the message; absent leaves them. A chat that was cut off (`interrupted`, `failed`) continues through its resume with this text. Empty `text` without `images` fails with -32602; otherwise the errors of `session.send` apply. |
| `quick.new` | `{project_id}` → `{}` | Archives the active chat: its process is shut down (a running turn is cut off and pending requests are cancelled), `archived: true`. The next `quick.send` starts a new chat. Nothing happens without an active chat. |
| `quick.list` | `{project_id}` → `{active, archived}` | `archived`: the archived chats, newest first. |
| `quick.open` | `{project_id, session_id}` → `Session` | Makes an archived chat the active one (the current active chat is archived first). Its next message resumes it. -32602 when the session is not a quick chat of the project, 1020 when it has finished. |

Interrupt a running chat with `session.interrupt`. Changes reach clients as
`session.updated` (check `tool_scope` and `archived` to route them).

**Reverse mode** (`session.start {prompt, cards: "create"}`, any preset): the session
starts without a card and creates its own.

- `cards` with `card_id` or `review_changeset`, or without `prompt`, fails with
  -32602.
- The core appends one short instruction to the first message (before the prompt):
  record the work as cards with the `driver` tool (`mcp__driver__driver`,
  `board.create`, one card per distinct unit of work), then work on the first one;
  the core moves the cards on the board itself. When cards wait in `ready`, it lists
  them (up to 12, with id and title) and says to `board.focus` the one the request
  matches instead of creating a duplicate. Only unblocked cards are listed; blocked
  ready cards are counted in one line after the list.
- The first card the session creates becomes its card: `Session.card_id` and
  `title` change (`session.updated`), and the card goes to `in_progress` (Reviewer:
  `ready`). From there the usual transitions apply (`review` when the changeset is
  queued, `done` only by merge or the user).
- Further cards stay in `ready` or `backlog` for later sessions, unless created with
  `this_session: true` (or added later with `board.include`): then they join the
  session's work and move with its card. The instruction and the tool result say
  so. `board.focus` switches the card until the changeset exists.
- If the session has no card when its first turn ends, the core creates one from
  the prompt before the work is queued: title = the first non-empty line (cut at 80
  characters), description = the prompt, `author: user`, linked to the session. So no
  implementer changeset reaches the review queue without a card.
- `Session.cards` stays `create` for the session's lifetime; `card_id` is set once it
  has a card.

### Orchestrators

An orchestrator runs a card's plan (its steps, see Plans under Board): it starts
sessions on the steps, hears what happens in them and decides what comes next. The
user still reviews and merges every step's work.

**Start.** `session.start {card_id, tool_scope: "plan"}` starts an Advisor session in
the checkout. It changes no files and ignores the card's preset override and the
project's default preset. Refused with
-32602 without a card, with `cards`, with `review_changeset` or with a preset other
than `advisor`; with 1020 while another orchestrator of the same card is open ("already
runs the plan of …; stop it first"). It counts against `session_cap` like any session.
Its system prompt explains the plan tools, says to end the turn instead of polling,
and that it never reviews, merges or discards. Its gateway (`ToolScope::Plan`) has the
read tools, `board.create`, `board.update`, `board.move` (a `board.create` without
`parent` becomes a step of its card) and the `plan.*` tools; not `board.focus`,
`board.include` or `instructions.propose`.

**Plan tools** (scope `plan` only):

| Tool | Effect |
|---|---|
| `plan.start {card_id, prompt?}` | Starts a session on a direct step of the orchestrator's card, as `session.start` on it would (the card's preset override or the default preset, its `model` and `effort`); `prompt` follows the card text (neutralized like untrusted text). The new session has `parent_session` set to the orchestrator. Refused (an `is_error` result saying why) for a card that is not a direct step, one blocked by a dependency that is not `done`, one in `review` or `done`, one with an open session, when `plan_parallel` steps already run, or at `session_cap`. |
| `plan.status` | Read: `n/m done` and how many steps run against `plan_parallel`, then per step: state, open dependencies, its latest session (state, preset, `not yours` when the orchestrator did not start it), its changeset in review (state, revision, whether it merges cleanly) and the start of the session's last message (400 characters, neutralized). |
| `plan.send {card_id, text}` | Sends `text` to the idle session of a step (`user_message` with `origin: orchestrator`). |
| `plan.stop {card_id}` | Stops a step's session as `session.stop` would: its work goes to review, a card without work back to `ready`. |

`plan.send` and `plan.stop` work only on sessions the orchestrator started; a session
the user started on a step is refused ("… was not started by this plan; the user runs
it"). `plan_parallel` (project setting, default 3) counts the orchestrator's open step
sessions whose card is `in_progress`: a step in review no longer counts.

**News.** The core tells the orchestrator what happens in its plan as one `user_message`
with `origin: core` ("Agentic Driver: news from your plan (card …):", one line per item;
step transcripts are not copied). News waits while the orchestrator is busy, stopping or
stopped by a usage limit, and is delivered when it is idle.
Items, with the latest item per step session kept:

- a step queued work for review (changeset and revision), or ended a turn with nothing
  for review;
- a step failed (with the reason);
- the user stopped a step's session, merged its work or discarded it (with where the
  card is now);
- a step waits for the user (a permission or an answer);
- the user added, changed (which fields) or removed a step.

The last two do not wake the orchestrator: a wait goes with the next news, and plan
edits go before the orchestrator's next message, whatever its origin. Stops the
orchestrator asked for (`plan.stop`, its own stop) are not reported back. News lives
in memory: a core restart loses what was not delivered (`plan.status` still shows
where every step stands).

**Rules.**

- Permission requests and questions of step sessions go to the user (inbox), never to
  the orchestrator.
- A step waiting on another starts only once that one is `done` (merged or set done by
  the user).
- Stopping the orchestrator stops the open sessions it started: their work goes to
  review, cards without work back to `ready`. Sessions the user started on steps keep
  running.
- `usage.summary {project_id, session_id}` of an orchestrator includes the sessions it
  started.
- A user's `card.update` that changes an `author: agent` card makes it `author: user`;
  agents can no longer edit it.
- The user's approval of a plan before the orchestrator starts steps
  (`plan_approval`) is not built yet.

### Project manager

The project manager runs the board for the user: one Advisor session per project,
without a card, that starts sessions on ready cards, hears what happens in them and on
the board, and reports to the user. It changes no files, never reviews, merges or
discards, and the permission requests and questions of its sessions go to the user.
Its settings are `ProjectSettings.manager` (`[manager]` in `project.toml`). The user's
standing instructions for it are `.driver/manager.md`, a protected path (user only,
like `project.toml`), added to its system prompt (cut to 8,000 characters) ahead of
its defaults.

| Method | Params → Result | Notes |
|---|---|---|
| `manager.start` | `{project_id, prompt?}` → `Session` | User only. Starts an Advisor session in the checkout with `tool_scope: manage`, the title "Project manager", and `[manager] model` / `effort` (else the project's defaults). Without `prompt` its first message (`origin: core`) asks it to look at the board, start what can start as `dispatch` allows, and report. 1020 while one is open ("session … is already the project manager; stop it first"). It counts against `session_cap`. `session.start {tool_scope: "manage"}` is refused (-32602). Stop it with `session.stop`. |
| `manager.get` | `{project_id}` → `ManagerInfo` | `{instructions, path, session?}`: the text of `.driver/manager.md` (empty when there is none), its absolute path, and the open manager. |
| `manager.save` | `{project_id, instructions}` → `ManagerInfo` | User only. Writes `.driver/manager.md`; blank text deletes it. A running manager reads it at its next start or resume. |

**Settings** (`[manager]`; every field has a default, and the table is omitted from the
JSON while all are at their defaults):

| Field | Default | Effect |
|---|---|---|
| `dispatch` | `confirm` | `auto`: `manage.start` starts at once. `confirm`: each `manage.start` is a permission request to the user (tool `driver:manage.start`, with the card in its summary), unless the user allowed it for the rest of the session; a denial comes back as the tool's error with the user's message and "Do not ask again for card … unless the user says so." `off`: it starts nothing; it watches, reports and suggests which card to start. |
| `parallel` | 2 | Most of its sessions at once: sessions a project manager started that are not final and whose card is `in_progress` (work in review does not count). |
| `cards` | `all` | Which ready cards it may start: `all`, `agent` (written by an agent) or `user`. |
| `card_filter` | none | Only cards whose title contains this text, in any case (e.g. `[auto]`). |
| `new_cards` | `backlog` | Where the cards it creates go. `backlog`: always the backlog, and its `board.move` to `ready` is refused, so the user decides what becomes ready. `ready`: where it asks. |
| `budget_percent` | 80 | It starts nothing while a plan limit (`usage.limits`) is at or above this share. `0`: no check. |
| `check_every_minutes` | 0 | Also wake it this often while it is idle, to look at the board again. `0`: only on news. |
| `model`, `effort` | project defaults | The manager's own. |
| `session_model`, `session_effort` | project defaults | Of the sessions it starts on cards that set none. |

**Manager tools** (scope `manage` only):

| Tool | Effect |
|---|---|
| `manage.start {card_id, prompt?}` | Starts a session on a ready card as `session.start` on it would (the card's preset override or the default preset, its `model` and `effort`, else `session_model` / `session_effort`), with `parent_session` set to the manager. Its first message says that a project manager started it and reads its last message, then `prompt` under "From the project manager:" (neutralized). Refused (an `is_error` result saying why) with `dispatch: off`; for a card that is not ready (in the backlog: "the user moves cards to ready"), that the settings leave out, that has steps (start its ready steps instead), that is a step of a card an open orchestrator runs, that waits on a card not `done`, or that another session works on; when `parallel` of its sessions run; when the budget is reached; at `session_cap`. With `confirm`, the checks run again after the user's answer. |
| `manage.status` | Read: the dispatch mode and how many of its sessions run against `parallel`, the budget, the ready cards (at most 30) each with "can start" or why not, the open sessions project managers started (card and state, session state and preset, changeset state and revision, the start of its last message: 300 characters, neutralized), and how many cards are in the backlog, in progress, in review and done. |
| `manage.send {card_id, text}` | Sends `text` to the idle session on the card, which a project manager must have started (`user_message` with `origin: orchestrator`, under "From the project manager:"). |
| `manage.stop {card_id}` | Stops that session as `session.stop` would: its work goes to review, a card without work back to `ready`. |
| `manage.report {summary, details?, needs_user?}` | Records a `manager_report` event on the manager (`summary` one line, cut to 200 characters; `details` markdown, cut to 20,000). With `needs_user`, an inbox `notice` "Project manager: <summary>" goes with it. |

It also has the read tools, `board.create`, `board.update` and `board.move` (its cards
are not linked to it), `log.events`, `log.sessions` and `instructions.propose`, whose
evidence may cite the managers and the sessions they started; not `board.focus` or
`board.include`.

**News.** As for an orchestrator, one `user_message` with `origin: core` ("Agentic
Driver: news from the board:"), delivered when it is idle. Items:

- what the step news of an orchestrator says, for every open session a project manager
  started (also one an earlier manager started, so a manager started after a stop picks
  them up);
- a card it may start became ready (from the backlog, or reopened from done);
- a card went done, and ready cards waiting on it can start now (listed);
- after a core restart, that news from before is lost (`manage.status` still shows
  where everything stands);
- with `check_every_minutes`, a periodic look at the board.

Board news and the restart note wake it only while it can start something (`dispatch`
not `off`, below `parallel` and the budget; after a restart, also a card that can
start); otherwise they wait for the next news that wakes it. Its own `board.create`
and `board.move` produce no news for it.

**Rules.**

- Stopping the manager does not stop the sessions it started. A manager started later
  hears about them, and its `manage.send` and `manage.stop` reach them.
- `usage.summary {project_id, session_id}` of the manager includes the sessions it
  started.
- Manager messages to sessions use `origin: orchestrator`.

### Permissions

| Method | Params → Result | Notes |
|---|---|---|
| `permission.list` | `{project_id?, session_id?, include_resolved?}` → `{requests}` | |
| `permission.answer` | `{request_id, behavior: "allow"\|"deny", message?, always_allow?, rule?, updated_input?}` → `PermissionRequest` | `always_allow` adds `rule` (default: the request's first suggestion) to the session's rules. `message` is the reason the agent sees on a deny. An already decided request fails with 1020. |
| `bridge.permission` / `bridge.cancel` | | Used only by `driver-core mcp-bridge`, with the bridge role, for its own session (§1). |

A `PermissionRequest` carries:

- `tool_name`, `input` and a human `summary`;
- `path`, plus a `preview` `Diff` for edit tools (Write/Edit/MultiEdit/NotebookEdit);
- `matched_rule`, `suggestions`, `state` and `decision`.

**Classifier option.** With `permission_classifier` on (project setting or the
`session.start` override), a Pair or Implementer work session runs Claude Code with
`--permission-mode auto`: a tool call that no rule decides is judged by Claude Code's
own classifier instead of becoming a `permission_requested`. What does not change:

- every agreement **deny** rule is passed as `--disallowedTools` (and still checked by
  the core when a call reaches it), so the classifier can only relax asks;
- explicit **ask** rules, every edit tool (Write/Edit/MultiEdit/NotebookEdit), and shell
  commands that mention `.driver`, `agreement.toml` or `projects.toml` still reach the
  core through the permission bridge, which decides as before;
- gateway checks, review and merge are unchanged.

A call the classifier refuses is recorded as `classifier_denied` (`tool_use_id`,
`tool_name`, `summary`, `reason?`); the agent sees the refusal. When an agreement
rule cannot be written as a Claude Code rule, or Claude Code reports another mode,
the process runs without the classifier and `classifier_inactive` (`reason`) says so;
asks then go to the Inbox as usual. A Claude Code version without auto mode makes
the start fail (`session_failed`, with a message that says to update or turn the
option off). Advisor, Reviewer, audit and init sessions never use the classifier.

### Questions

The agent asks the user something (Claude Code's `AskUserQuestion`) or presents a plan
for approval (`ExitPlanMode`). Both reach the core through the permission bridge, but
a question is **not a permission**: no agreement rule, "allow for session" rule or
classifier ever answers it, in any preset or tool scope (Advisor, Reviewer, Pair,
Implementer, audit, init). It always waits for the user, and the session is
`waiting_answer` meanwhile (it wins over `waiting_permission` when both are open).

| Method | Params → Result | Notes |
|---|---|---|
| `question.list` | `{project_id?, session_id?, include_resolved?}` → `{questions}` | Pending questions, oldest first; `include_resolved` adds answered, skipped and cancelled ones. |
| `question.answer` | `{request_id, answers?, skip?, message?}` → `QuestionRequest` | **User only** (a bridge connection gets 1050). Without `skip`, `answers` has one `{selected?, other?}` per question, in order: `selected` are labels of the question's options (at most one unless `multi_select`), `other` is free text, alone or next to the picks; none may be empty (-32602 otherwise, nothing changes). A plan takes `Approve` (no text) or `Keep planning` (`other`: feedback for the agent). `skip: true` declines to answer; `message` is then a note for the agent. A question that is no longer pending fails with 1020. |

What the agent gets (Claude Code; see claude-adapter-notes.md §4c):

- **answered**: the tool runs with the answers, keyed by the question text, each the
  picked labels and the free text joined with `, `. The model reads "Your questions
  have been answered: …".
- **skipped** (`skip`, or `inbox.resolve dismiss` on its item): the tool is refused
  with "The user declined to answer. Proceed without these answers: …" (plus the
  note). A skipped plan tells the agent to stay in plan mode and end its turn.
- **plan**: `Approve` leaves plan mode; `Keep planning` refuses with the feedback, and
  the agent stays in plan mode.
- **cancelled**: interrupt, take-over, stop, or the backend's own cancel withdraw the
  question; the agent is told it was withdrawn. A core restart withdraws open
  questions too, and the session's continue prompt (`session.resume` without text)
  tells the agent the question was never answered, so it can ask again.

Each question is also an inbox item of kind `question` (action `dismiss` = skip),
resolved by itself when the question settles.

### Gateway (bridge only)

Every session's MCP server (`driver-core mcp-bridge`) lists two tools:
`permission_prompt` (the CLI's `--permission-prompt-tool`, which the model does not
see) and **`driver`** (Claude Code: `mcp__driver__driver`), the one extra tool the model
sees. All of Agentic Driver's agent tools sit behind it, in the core's tool registry, so
their definitions cost context only when the agent asks for them.

The `driver` tool takes `{verb, query?, tool?, arguments?}`:

| Verb | Arguments | The agent gets |
|---|---|---|
| `find` | `query` (words; empty lists all), `limit?` (default 8, max 50) | One line per tool, best match first: `name - first line of the description (~N tok)`, where N estimates what `describe` would add. |
| `describe` | `tool` | `{name, description, inputSchema}` as JSON. |
| `call` | `tool`, `arguments` | The tool's MCP result (`content`, `isError`, `structuredContent`). |

The bridge forwards each verb to the core with the bridge role, for its own session
only (another `session_id` fails with `Forbidden` 1050):

| Method | Params → Result | Notes |
|---|---|---|
| `bridge.gateway.find` | `{session_id, query, limit?}` → `{tools: [ToolMatch{name, description, est_tokens, source}], total}` | Only tools in the session's `tool_scope` that its preset may use. `total` counts matches before `limit`. |
| `bridge.gateway.describe` | `{session_id, tool}` → `ToolDescription{name, description, input_schema, source, est_tokens}` | `NotFound` 1004 for a tool outside the session's scope. |
| `bridge.gateway.call` | `{session_id, tool, arguments, tool_use_id?}` → `GatewayCallResult{content, is_error, structured_content?, spilled?}` | Tool problems are results with `is_error: true` and a message for the agent, not RPC errors: unknown tool, not available to the preset, refused by the agreement or the user, a finished or taken-over session, a failing handler. |
| `bridge.gateway.served` | `{session_id, tools}` → `{}` | The bridge listed its tools to the backend: the core records their standing cost. |

**Tool ids and sources.** Ids are namespaced: `board.*`, `session.*`, `plugin.*`,
`log.*` and `instructions.propose` are built in (source `builtin`); a plugin's tools are
`plugin.<plugin>.<tool>` (source `plugin:<plugin>`); an external MCP server's tools
are `mcp.<server>.<tool>` (source `mcp:<server>`, see External MCP servers).

**Scopes and presets.** A session's `tool_scope` (`work`, `audit`, `init`, `quick`, `plan`,
`manage`) decides
which tools exist for it at all; a tool outside the scope is never listed and is
`NotFound`. Within the scope, each tool says which presets may use it; a tool the
preset may not use is not listed by `find`, and `call` answers "not available to a
`<preset>` session". Built-in tools:

| Tool | Presets | Scopes | Effect |
|---|---|---|---|
| `board.list {state?, query?, actionable?}`, `board.get {card_id}`, `board.plan {card_id?}` | all | all | read; `actionable`: unblocked `ready` cards only; `board.plan`: a card's children in dependency order (see Board) |
| `board.create {title, description?, acceptance?, state?, this_session?, follows?, depends_on?, parent?, model?, effort?}` | all | `work`, `quick`, `plan`, `manage` | an `author: agent` card in `ready` or `backlog`; reverse mode adopts the first one (see Sessions); `this_session` includes it in the session's work; `follows` names the earlier card it follows up; `depends_on` the cards to finish first; `parent` the card it is a step of (an orchestrator's default: its card) |
| `board.update {card_id, title?, description?, acceptance?, depends_on?, add_depends_on?, remove_depends_on?, parent?, model?, effort?}`, `board.move {card_id, state, index?}` | all | `work`, `quick`, `plan`, `manage` | agent cards only (see Board; for the project manager also see Project manager) |
| `board.focus {card_id}` | advisor, pair, implementer | `work` | switch the session's card (see Board) |
| `board.include {card_id}` | advisor, pair, implementer | `work` | add a card to the session's work; it moves with the session's card (see Board) |
| `session.info` | all | all | read: preset, workspace, card, changeset, tool scope, result budget |
| `plugin.list`, `plugin.status {name}` | all | all | read |
| `plugin.scaffold {name, template?, description?, panel?}` | pair, implementer | `work` | writes `.driver/plugins/<name>/` in the session's workspace (see `docs/plugins.md`) |
| `mcp.list` | all | all | read: the project's external MCP servers with state, tools, cost, calls and missing secret names |
| `mcp.add {name, description?, command?, args?, env?, cwd?, url?, headers?, secrets?}` | pair, implementer | `work` | adds a **pending** project server (either `command` for stdio or `url` for HTTP) and an `mcp_approval` inbox item; secrets only as `${secret:NAME}` placeholders and names |
| `mcp.remove {name}` | pair, implementer | `work` | removes a project server or pending request; a global server is refused (only the user removes it) |
| `mcp.enable {name}`, `mcp.disable {name}` | pair, implementer | `work` | switches a server on or off in this project; never approves a pending one |
| `instructions.propose {…ProposalDraft} \| {proposal}` | all | `work`, `manage` | a work session's (or the project manager's) proposal to change a skill, guideline, check, the manual guide or the working agreement, validated into a **pending** proposal like `audit.propose` (origin `work_session`, `proposal.updated`, inbox item `proposal`). `evidence` is optional: the core always adds the calling session (`{source: "session", session_id}`); the agent may add files (`{source: "file", path, line?}`, in its workspace or the project), checks, and events of its own session. Other sessions, CLI history and reference files are refused. Returns `{id, status: "pending", note, cost}`; an invalid draft, bad evidence, a change already pending, or one the user rejected without new cited evidence (the session itself does not count as new) is an `is_error` result "proposal not stored: …" (an unparsable draft: "invalid proposal: …"). Writes no file. |
| `log.events {session_id?, after_seq?, limit?, kinds?}`, `log.sessions {include_final?}` | all | `audit`, `init`, `manage` | read the event log and the session list |
| `audit.excerpt {cursor?, sessions?, kinds?, until_seq?}` | all | `audit`, `init` | read: a page of the event log of **work** sessions (audit and init sessions are left out), one event per line, ending with the next cursor. Page size: `settings.audit.page_tokens`. |
| `audit.reference_page {repo, path, line?}` | all | `audit` | read: a numbered page of a file in the session's reference repository (`audit.start {reference_repo}`); `repo` is its label. Paths outside the repository are refused. |
| `audit.propose {…ProposalDraft} \| {proposal}` | all | `audit` | validates the draft into a **pending** proposal (`proposal.updated`, inbox item `proposal`). Returns `{id, status: "pending", note, cost}`; an invalid draft, missing evidence or a proposal the user already rejected without new evidence is an `is_error` result "proposal not stored: …". Applies nothing. |
| `init.history_page {session, line?}` | all | `init` | read: a page of one imported Claude Code transcript (ids from the brief) |
| `init.submit {cards, done_candidates, proposals, plugin_suggestions}` | all | `init` | validates the findings into the **pending** init outcome (`init.updated`, inbox item `init_outcome`); calling again adds to it. Creates no cards and applies nothing. |
| `plan.start {card_id, prompt?}`, `plan.status`, `plan.send {card_id, text}`, `plan.stop {card_id}` | all | `plan` | run the steps of the orchestrator's card (see Orchestrators) |
| `manage.start {card_id, prompt?}`, `manage.status`, `manage.send {card_id, text}`, `manage.stop {card_id}`, `manage.report {summary, details?, needs_user?}` | all | `manage` | run the board for the user (see Project manager) |

A plugin tool with the MCP annotation `readOnlyHint: true` is open to every preset
and scope; any other plugin tool only to the editing presets (Pair, Implementer), so
never to audit or init sessions (always Advisor). The same rule applies to the tools
of external MCP servers.

**Trust boundary.** No gateway tool writes user-only state. In `audit` and `init`
sessions the agent can only read and store something pending: skills, guidelines,
checks, the manual guide and the working agreement change only through a proposal
the user accepts (`proposal.decide`), init cards only through `init.apply`. A `work`
session reaches them the same way: `instructions.propose` stores a pending proposal
and the `.driver/` files stay denied to its edit tools. Its session instructions and
the agreement's refusal reasons for those paths name the tool, and the marker file of
a generated `.claude/skills/` copy says how to propose a change. The board tools that
write are in the `work`, `quick` and `plan` scopes only, and no tool moves a card to
`done`. The `plan.*` tools start, message and stop sessions as the user's own methods
would; they never answer a permission or question, review, merge or discard.

**Working agreement.** Gateway calls are checked against agreement rules on the tool
name `driver:<tool id>`, e.g. `{action = "deny", tool = "driver:plugin.scaffold"}` or
`{action = "ask", tool = "driver:plugin.weather.fetch"}`. A deny refuses the call (the
agent sees the reason). An ask from a rule that names the tool raises an ordinary
`PermissionRequest` with `tool_name: "driver:<tool id>"` and the arguments as `input`.
Everything else is allowed, because the registry has already limited the tool to the
session's scope and preset. The compiled agreement allows `mcp__driver__driver` on the
CLI side, so the CLI itself does not ask for the `driver` tool.

**Result budget (spill).** A call result whose estimated size is over the project's
`max_tool_result_tokens` (default 10000; `0` = never) is written to
`<data dir>/projects/<id>/spill/<short-id>/r-<n>-<tool>.txt`. The agent gets a short
summary instead: the estimated size, the limit, the file path and size, and the first
lines (at most 20 lines, and at most twice the limit or 1200 characters). `spilled`
holds the path. The session may read its own spill files without asking. They are
deleted when the session finishes, and at project open and hourly for sessions that
are final or unknown.

**Accounting.** Every definition served and every call is a `tool_usage` event:
`{op, tool, source, input_bytes, est_input_tokens, output_bytes, est_output_tokens,
is_error, duration_ms, spilled?, full_bytes?}`.

- `op` is one of `standing` (once per listed bridge tool, plus `instructions`), `find`
  (`tool` = the query, `source` = `gateway`), `describe`, `call`, `panel_call` or
  `panel_read`.
- Token numbers are estimates: characters / 4, rounded up. Show them as such.
- `output_*` is what entered the context; after a spill that is the summary, and
  `full_bytes` is the full result's size.

**Usage summary** (user only):

| Method | Params → Result | Notes |
|---|---|---|
| `usage.summary` | `{project_id, session_id?}` → `UsageSummary` | One session, or the whole project without `session_id`. Computed from the event log on each call (`session_started`, `tool_usage`, `turn_ended`, `instructions_rendered`); an unknown session is `NotFound`. |
| `usage.limits` | `{backend?, refresh?}` → `UsageLimits` | The account's plan limits as the backend reports them. Without `backend`: Claude Code when it is installed, else the first backend that reports limits; an unknown backend is an error. Answered from a cache (5 minutes; 1 minute for an unavailable answer) unless `refresh`; one ask runs at a time. Claude Code is asked through a short-lived `claude -p` in stream-json mode (`initialize`, then the `get_usage` control request, then killed): no message is sent and no model is called, and the core reads no credentials. |

`UsageSummary`: `{session_id?, sessions, shares, tools, never_called, budget, totals}`.

- `shares`: `[{kind, source?, est_tokens}]`, largest first, empty ones left out.
  `kind` is `instructions` (the guideline block of `CLAUDE.md` as last rendered
  before each session started), `skills` (the project's skill descriptions as they
  are *now*), `gateway` (the `standing` events: what the bridge always lists),
  `definitions` (what `find` and `describe` returned) or `results` (call results as
  shown, after spilling; one entry per `source`). `instructions`, `skills` and
  `gateway` are paid once per session, so the project view sums them over its
  sessions.
- `tools`: `[{tool, source, calls, errors, definitions, est_input_tokens,
  est_output_tokens, spilled, largest_result_tokens}]`, one row per tool described or
  called, by `est_input_tokens + est_output_tokens`, largest first. `definitions`
  counts `describe` results.
- `never_called`: tools whose definition was served but that were never called.
- `budget`: `{max_tool_result_tokens, spilled, bytes_kept_out}`: the current limit,
  the spilled results and the bytes they kept out of context (`full_bytes -
  output_bytes`).
- `totals`: a `Usage` summed over the `turn_ended` events (backend numbers, not
  estimates).
- Panel calls and reads (`panel_call`, `panel_read`) are not agent context and are
  left out. Every other number is an estimate.

`UsageLimits`: `{backend, available, reason?, plan?, limits, fetched_at}`.

- `available: false` with `reason` when there are no limits to show: logged in with an
  API key or another provider, an older CLI, the CLI is missing or the ask failed or
  timed out (25 s). This is a result, not an error.
- `plan`: the backend's name for the plan (`pro`, `max`, …).
- `limits`: `[{kind, label, percent, resets_at?, severity?}]` in the backend's order.
  `kind` is the backend's name (`session` for the rolling five hours, `weekly_all`,
  `weekly_scoped` for one model's week, or another); `label` is for people ("Current
  session", "This week, all models", "This week, <model>"); `percent` is 0 to 100;
  `severity` is the backend's word (`normal`, `warning`, …) when it gives one.
- `fetched_at`: when the backend was asked (equal on answers from the cache).

### Plugins (user only)

A plugin is a folder `.driver/plugins/<name>/` in the user's checkout with a
`plugin.toml` and a stdio MCP server; see `docs/plugins.md` for writing one. Only the
checkout is watched, not implementer worktrees: a plugin an implementer writes
appears once its changeset is merged.

| Method | Params → Result | Notes |
|---|---|---|
| `plugin.list` | `{project_id}` → `{plugins: [PluginInfo]}` | Folder-name order. Includes pending, invalid and disabled plugins. |
| `plugin.get` | `{project_id, name}` → `PluginInfo` | |
| `plugin.activate` | `{project_id, name, fingerprint?}` → `PluginInfo` | Approves the plugin's server command, arguments, `cwd` and capabilities, and starts it. Pass the `fingerprint` the user reviewed (from the inbox item or `plugin.get`): if the folder changed since, it fails with `PluginChanged` 1072 and `data {fingerprint}` (the current one). A missing or invalid `plugin.toml` fails with `PluginInvalid` 1071. Resolves the plugin's `plugin_activation` inbox items. Also re-enables a disabled plugin and restarts a failed one (resets `restarts`). |
| `plugin.disable` | `{project_id, name}` → `PluginInfo` | Stops the server and keeps it off (`disabled`) until `plugin.activate`. `InvalidState` 1020 for a plugin that was never activated. |
| `plugin.restart` | `{project_id, name}` → `PluginInfo` | Restarts an `active`, `starting` or `failed` plugin and resets the crash backoff; else `InvalidState` 1020. Sends `panel.reload` when the server is up. |
| `plugin.remove` | `{project_id, name}` → `{}` | Stops the server, forgets the approval and moves the folder to `<data dir>/projects/<id>/removed-plugins/<name>-<YYYYmmdd-HHMMSS>/` (not deleted). Publishes `plugin.removed`. |
| `plugin.file` | `{project_id, name, path, hash?}` → `{path, hash, size, text, binary}` | One file of a plugin, for the activation review. `path` is as listed in `PluginRequest.files` / `PluginInfo.files` (`/` separators). The content is hashed (FNV-1a 64, 16 hex digits) and compared with `hash` (default: the pending request's hash for that path, else the current listing's): a mismatch fails with `PluginChanged` 1072 and `data {path, hash}` (the hash on disk) — show the new request instead. `text` is the content, lossy UTF-8 when `binary: true`. `NotFound` 1004 for an unknown plugin or a path the listing does not contain (no `..`, no absolute paths); -32602 for files over 4 MiB. |

None of these is a gateway tool: agents can write plugin files (in Pair and
Implementer sessions) but only the user activates, disables or removes a plugin.

**States** (`PluginInfo.state`): `pending` (waits for the user), `starting`, `active`,
`failed` (`error`, `stderr_tail`; retried with backoff 1, 2, 4 … 60 s, at most 8 times
in a row), `disabled`, `invalid` (`error` says what is wrong with `plugin.toml`).

**Detection and approval.**

- The core scans `.driver/plugins/` when the project opens, then every 700 ms; a
  change counts once two scans agree. It hashes every file (`files`, `fingerprint`).
- A new plugin is `pending` with an inbox item of kind `plugin_activation`.
  `InboxItem.plugin` is a `PluginRequest {name, dir, manifest, files, fingerprint,
  changes}`, and `detail` lists what it runs and asks for. The answer is
  `plugin.activate` (resolves the item), or `inbox.resolve {action: dismiss}` (the
  plugin stays pending).
- A code edit of an active plugin restarts its server without asking and sends
  `panel.reload`.
- A change of `[server]` (command, args, cwd) or `[capabilities]` stops the plugin
  and makes it `pending` again, with `changes` (e.g. `network: + api.example.com`) and
  a new inbox item.
- Approvals are stored in `<data dir>/projects/<id>/plugin-approvals.toml` and
  tamper-checked like the agreement: a file changed behind the core's back is
  restored, with a `notice` inbox item.

`plugin_changed` events (`{name, state, detail?}`) record each state change.

### Plugin library (user only)

A personal library at `<data dir>/library/plugins/<name>/` shares plugins between
projects.

| Method | Params → Result | Notes |
|---|---|---|
| `plugin.library.list` | `{project_id?}` → `{plugins: [LibraryPlugin]}` | With `project_id`, `in_project` and `newer` are filled. |
| `plugin.library.promote` | `{project_id, name}` → `LibraryPlugin` | Copies the project's plugin into the library, replacing a library copy (`node_modules`, `.git`, `__pycache__`, virtualenvs and logs are skipped). |
| `plugin.library.add` | `{project_id, name}` → `PluginInfo` | Copies a library plugin into `.driver/plugins/<name>/`. `InvalidState` 1020 when the project already has one (use `update`). The copy is `pending` until activated. |
| `plugin.library.update` | `{project_id, name}` → `PluginInfo` | Replaces the project's copy with the library's (files the library lacks are deleted, `node_modules` stays). A code change restarts the plugin; a changed command or capability makes it `pending`. |

`PluginInfo.library` (`LibraryLink {in_library, newer, library_fingerprint?,
library_updated?}`) shows the link from the project side. `newer` means the copies
differ and the library copy was saved after the newest file of the project's copy.

### Panels (user only)

Panels are `ui://` HTML resources of a plugin's MCP server (the MCP Apps
extension). The shell renders them in a web view and proxies their requests to the
core. A panel only ever reaches its own plugin.

| Method | Params → Result | Notes |
|---|---|---|
| `panel.list` | `{project_id}` → `{panels: [PanelInfo{project_id, plugin, id, title, uri, available}]}` | Panels declared in `plugin.toml`, plus `ui://` HTML resources the running servers list. `available` = the plugin is active. |
| `panel.fetch` | `{project_id, plugin, uri}` → `PanelContent` | The HTML through the server's `resources/read` (`text`, or a base64 `blob`), with `csp` (the resource's `_meta.ui.csp`, limited to the plugin's approved `capabilities.network`), `csp_header` (enforce this), `permissions`, `prefers_border` and `meta`. A non-`ui://` uri fails with -32602; an inactive plugin with `PluginNotActive` 1070; a failed read with `PluginCallFailed` 1073. |
| `panel.call_tool` | `{project_id, plugin, name, arguments, session_id?}` → MCP `CallToolResult` | A panel's `tools/call`, to its own plugin, by the server's own tool name. `NotFound` 1004 for a tool the server does not list (a namespaced id such as `plugin.<other>.<tool>` is never resolved, so another plugin's tools are unreachable); `Forbidden` 1050 for tools whose `_meta.ui.visibility` lacks `app` (model-only tools). The result is the server's, unchanged (no spilling: it does not enter an agent's context). `PluginCallFailed` 1073 when the server fails. |
| `panel.read_resource` | `{project_id, plugin, uri}` → MCP `ReadResourceResult` | A panel's `resources/read`, to its own plugin. Only the plugin's own resources: its declared and listed `ui://` panels, the `_meta.ui.resourceUri` of its app-visible tools, and the resources its server lists. Anything else (another plugin's panel, `file://`, …) fails with `Forbidden` 1050. |
| `panel.message` | `{project_id, plugin, panel?, session_id?, text}` → `{}` | A panel's `ui/message`. Recorded (`draft_offered` event) and published as `session.draft`. **Never sent to an agent.** The text is neutralized first: zero-width, bidi-control and Unicode tag characters are removed, and a word joiner (U+2060) goes before a `/` or `@` that starts a line (outside fenced code blocks), so sending it cannot run a slash command or mention a file. Empty text or over 20000 characters: -32602; a `session_id` of another project: -32602. |

Every panel call is a `tool_usage` event (`panel_call`, `panel_read`) with the
session it was shown for, if any.

**CSP.** `csp_header` is:

```
default-src 'none'; script-src 'self' 'unsafe-inline' <res>; style-src 'self' 'unsafe-inline' <res>;
img-src 'self' data: <res>; font-src 'self' data: <res>; media-src 'self' data: <res>;
connect-src <connect>|'none'; frame-src <frame>|'none'; base-uri <base>|'self'; object-src 'none'
```

`<res>`, `<connect>`, `<frame>` and `<base>` are the panel's requested domains that
match an approved `capabilities.network` entry (`host` or `*.host`). A plugin without
network capabilities gets panels with no network at all.

### External MCP servers (user only)

A server is connected once, globally or for one project, and served on every backend
through the gateway as `mcp.<server>.<tool>`: its tools stay out of the context until
an agent finds them (`driver find`), and the result budget (spill) and `tool_usage`
accounting (source `mcp:<server>`) apply as for every other tool.

**Definitions** live in app data, never in the checkout (`.driver/` is writable by the
agents): `<data dir>/connections.toml` (global, may be edited by hand; not
tamper-checked) and `<data dir>/projects/<id>/connections.toml` (the project's
servers and `[globals] <name> = false|true` to switch a global server off or on here;
tamper-checked like the plugin approvals, because pending requests wait in it). A
project server with the name of a global one shadows it. Names: lowercase letters,
digits, `-` and `_`.

**Transports.**

- `{type: "stdio", command, args, env, cwd?}`: the stdio MCP client of plugins. The
  process gets a minimal environment plus `env`; `cwd` defaults to the project root.
  Its stderr goes to `<data dir>/projects/<id>/mcp-logs/<name>.log`.
- `{type: "http", url, headers}`: MCP streamable HTTP (POST, JSON or SSE answers,
  `Mcp-Session-Id`, re-initialize once on a 404 of an expired session), with static
  headers. Not supported: the GET stream for server-initiated messages (so no
  `tools/list_changed`; `mcp.reconnect` refreshes the list) and server requests
  (sampling, elicitation).
- **OAuth is deferred.** A server that needs it can only be used with a token in a
  header (`Authorization: Bearer ${secret:NAME}`).

**Secrets.** Values in `env` and `headers` may contain `${secret:NAME}` (NAME:
letters, digits, `_`, `-`, `.`, at most 64); a placeholder anywhere else (command, args, url) is
refused with -32602. Values live in the OS keychain: on Windows the Credential
Manager, generic credential `driver/mcp/<NAME>`; other platforms are not supported
yet (`mcp.secret_set` fails with `McpFailed` 1075). `DRIVER_SECRET_STORE=memory` keeps
them in process memory (tests). Over RPC secrets are **write-only**: set, delete and
"is it set", never read back. Values are substituted only when connecting and never
appear in a result, notification, event, log or anything an agent sees.

**Lifecycle.** When a project opens, every enabled, approved server's tools are
registered from the cache of its last connection (`mcp-cache/<name>.json`, keyed by the
definition's fingerprint) without starting it; a server without a cache connects in
the background. Otherwise a server connects on its first call. A server that exits or
drops the connection is reconnected by the next call. Setting a secret drops the
connections that use it; a server that failed or has no tool list yet connects again
right away. Closing the project or the core stops every server. Timeouts: 15 s to
initialize (10 s to open an HTTP connection), 10 s per tool-list page, 300 s per call.

**Trust.** A server the user saves (`mcp.save`) is approved as saved. A server an
agent asks for (`mcp.add`) is `pending`: it never starts and offers no tools, and an
inbox item of kind `mcp_approval` (`InboxItem.mcp: McpServerRequest {name, scope,
description, transport, secrets, fingerprint}`; actions `accept`, `reject`)
asks the user. `accept` approves exactly that definition (`mcp.approve` with its
fingerprint); `reject` removes it. Agents can name secrets but never set or see
values; the user sets them in Connections.

| Method | Params → Result | Notes |
|---|---|---|
| `mcp.list` | `{project_id}` → `{servers: [McpServerInfo]}` | Every server the project sees: its own, the global ones (also those switched off here) and pending requests, by name. |
| `mcp.save` | `{project_id, scope: global\|project, server: {name, description?, transport, enabled?}}` → `McpServerInfo` | Adds or replaces a definition (by name, in `scope`); approved as saved; resolves an `mcp_approval` item for that name. A rename is `mcp.save` under the new name plus `mcp.remove` of the old one. -32602 for an invalid name, transport or secret placeholder. |
| `mcp.remove` | `{project_id, name, scope?}` → `{}` | Deletes the definition (default: the project's, else the global one), stops the server and drops its cache. `NotFound` 1004. |
| `mcp.set_enabled` | `{project_id, name, enabled}` → `McpServerInfo` | On or off in this project (for a global server: the project's override). Off stops the server and unregisters its tools. Never approves a pending server. |
| `mcp.approve` | `{project_id, name, fingerprint?}` → `McpServerInfo` | Approves a pending server and connects it. Pass the `fingerprint` the user reviewed: a changed definition fails with `McpChanged` 1074 and `data {fingerprint}`. Resolves its inbox item. |
| `mcp.reconnect` | `{project_id, name}` → `McpServerInfo` | Drops the connection and connects now (the "test" button); a failure shows in `state: error` and `error`, not as an RPC error. `InvalidState` 1020 for a pending or switched-off server. |
| `mcp.secret_set` | `{name, value}` → `{name, set: true}` | Into the keychain. The value is never returned or logged. `McpFailed` 1075 when the keychain fails or is unsupported. |
| `mcp.secret_delete` | `{name}` → `{name, set: false}` | |
| `mcp.secret_status` | `{names}` → `{secrets: [{name, set}]}` | |

**McpServerInfo**: `project_id`, `name`, `scope`, `description`, `transport` (with
the placeholders, never values), `enabled` (in this project), `state`
(`connected|connecting|idle|error|pending|disabled`), `error?`, `tools` (`[{name,
tool, summary, est_tokens, read_only}]`, live or from the cache), `tools_cached`,
`est_tokens` (the cost of finding and describing every tool once: what the server
can add to a context), `calls` and `result_tokens` (gateway calls of its tools in this
project and the tokens of their results, from `tool_usage`), `secrets` (`[{name,
set}]`), `requested_by?` (the session of a pending request), `fingerprint`, `pid?`,
`stderr_tail?`, `log?`, `updated`.

### Audit loop (user only)

The audit loop keeps the project's instructions honest: it mines the event log for
signals, suggests an audit in the inbox (a *hint*), runs a read-only audit session
that can only *propose* changes, and applies a proposal once the user accepts it. The
logic lives in `driver-audit`; the core feeds it the log and the checkout. Every
method here is user-only (the bridge role gets `Forbidden` 1050). Agents reach the
loop only through the gateway tools `audit.*` / `init.*` (see Gateway), which read or
store something pending.

The user's instruction files live in the checkout: `.driver/guidelines/<name>.md`
(rendered into a marked block of `CLAUDE.md`), `.driver/skills/<name>/SKILL.md` (copied
to `.claude/skills/<name>/` with a generated marker), `.driver/checks/<script>` (+
`checks.toml`) and `.driver/manual.md`. Agents may not edit them (`Protected` rules,
see Agreements). Proposals are stored under `<data dir>/projects/<id>/proposals/`
(backups of overwritten files in `proposals/backups/<proposal id>/`), hint and
rejection memory in `audit-state.json`, the init marker in `init-state.json`.

**Proposals.**

| Method | Params → Result | Notes |
|---|---|---|
| `proposal.list` | `{project_id, include_decided?}` → `{proposals: [Proposal], problems}` | Newest first; pending only unless `include_decided`. `problems`: unreadable proposal files. |
| `proposal.get` | `{project_id, proposal_id}` → `Proposal` | `NotFound` 1004. |
| `proposal.decide` | `{project_id, proposal_id, decision: accept\|reject, content?, note?}` → `{proposal, outcome?: ApplyOutcome, commit?: {commit, branch, files}, commit_skipped?}` | **Accept** (optionally with the user's edited `content`, state `edited_accepted`) writes the change into the checkout, keeping backups, under the project's operation lock. Then it re-renders the `CLAUDE.md` block (`instructions_rendered` event), re-places skills under `.claude/skills/` (skill targets: `skill.updated`), publishes `instructions.updated {paths}`, records `proposal_decided` and `proposal_applied {files}`, and resolves the proposal's inbox item. `outcome` = `{proposal_id, changes: [FileChange{path, kind, bytes}], agreement?}`. A working-agreement proposal is never written as a file: its rules are merged into the agreement (`add`: appended unless present, `edit`: replaced by tool+pattern, `remove`: deleted) through the normal tamper-checked agreement path (`agreement.updated`); a changed `preset` also becomes `default_preset` (`project.updated`). **Commit** (with `settings.commit_accepted_proposals`, default `true`): the files the accept wrote (target, `CLAUDE.md`, placed skills) are committed on the checkout's current branch with exactly those paths, as the user's git identity, message `Driver: apply proposal "<title>"`, without hooks; anything else the user changed or staged stays out of the commit and as it was. Ignored paths are skipped (with `commit_rule: exclude_locally` the `.driver/` files stay uncommitted). The result's `commit` names it and a `proposal_committed` event is recorded. It is skipped, with the reason in `commit_skipped` and one open inbox notice "Accepted proposal not committed" per project, when the checkout is on a detached HEAD, when it is on a branch that no open worktree session or changeset targets (while there are some), when one of the files already had uncommitted changes of the user before the accept, or when git fails; the accept itself still succeeds. Uncommitted files Driver wrote itself and nobody changed since do not count as the user's and are committed with the next accept that writes them: files an accept that was not committed wrote into a clean state (the core keeps their content hash; one that already held the user's changes stays theirs until committed), generated skill copies under `.claude/skills/` without hand edits, and untracked files an earlier accept wrote (target or rendered `CLAUDE.md`) that were not modified after it. A working-agreement proposal commits nothing. Then, in the background, every worktree session whose `base_branch` is that branch takes the commit in: an idle session's uncommitted work is captured first, then the branch is merged into `driver/<session-id>` (a fast-forward without own commits, else a merge commit by the core); a session mid-turn, taken over, stopping or with background tasks running is updated when its turn ends. Each update records `branch_updated` on the session and refreshes its changeset's base, stats and mergeability without a new revision. A merge that would conflict changes nothing: a changeset is flagged `needs_update` by the usual re-test (§5), a session without one gets an inbox notice. Merged, discarded and finished sessions are left alone. **Reject** records the rejection: the same change is not raised again until new evidence appears. Errors: `ProposalInvalid` 1080 (edited content fails validation; `data.problems`), `ProposalStale` 1081 (the target changed since the proposal was made; nothing is written, it stays pending), `InvalidState` 1020 (not pending). Both publish `proposal.updated`. |

`Proposal`: `{id, created, title, rationale, target, action, content, evidence, cost,
origin, state, base_hash?, fingerprint, edited_content?, decided?, decision_note?,
applied?}`.

- `target` (`kind`): `skill {name}`, `guideline {name}`, `check {name}` (with
  extension), `manual_guide`, `working_agreement`.
- `action`: `add|edit|remove`.
- `content` (`type`): `none`, `full {text, files?}`, `patch {edits: [{old, new}]}`
  (each `old` occurs exactly once) or `agreement {preset?, rules, instruction?}`.
- `evidence`: `[{source, note}]`. Every item cites something that exists (an event
  `seq`, a file line, a reference-repository file, a CLI transcript line).
- `cost`: `{before_tokens, after_tokens, delta_tokens}`, the standing context cost.
- `origin` (`type`): `audit {session_id?}`, `init {session_id?}`,
  `reference_repos {repos, session_id?}`, `automatic {reason}` or
  `work_session {session_id}` (a work session's or the project manager's
  `instructions.propose`; the shell shows "from session "<title>"").
- `state`: `pending|accepted|edited_accepted|rejected`.

A new pending proposal is an inbox item of kind `proposal` (title "Proposal: …", the
cost in `detail`, `InboxItem.proposal`, actions `accept`, `reject`). Automatic
proposals (removing a skill unused for `skill_unused_sessions` sessions, guidelines a
check already enforces, the manual guide template) are raised only when
`should_raise` allows: not pending already, and not rejected without new evidence
since.

**Signals, hints and audit sessions.**

| Method | Params → Result | Notes |
|---|---|---|
| `audit.signals` | `{project_id}` → `{signals: [Signal], sessions}` | Signals computed now from the event log, nothing raised. `Signal {id, kind: correction\|repetition\|unused_weight\|dead_reference\|friction, summary, detail, evidence, sessions, paths}`. `sessions` = finished work sessions. Audit and init sessions are always left out of what is mined. |
| `audit.check` | `{project_id}` → `{hints, proposals, signals}` | Runs the hint check now (ignoring `hint_every_sessions`) and raises new hints and model-free proposals, including the manual guide draft. `signals` is a count. |
| `audit.start` | `{project_id, reference_repo?, reference_label?, hint_id?, backend?, model?}` → `Session` | A read-only session: `tool_scope: audit`, preset `advisor`, no card, `token_gate` set. Its first message is the audit brief (signals, the instruction files with their cost, the hint's evidence), or with `reference_repo` (an absolute existing folder, not the project itself) the extraction brief over that repository's instruction files (`audit.reference_page`, origin `reference_repos`). `hint_id` resolves that hint's inbox item (`NotFound` 1004 if unknown). |
| `audit.continue` | `{session_id}` → `Session` | For an audit or init session paused at its token limit: the limit becomes `max(used, limit) + settings.audit.audit_token_limit`, the session resumes with "The user raised your token limit to N. Continue where you stopped." and the `token_gate` inbox item is resolved. `InvalidState` 1020 for another kind of session or one that is not paused. `session.stop` ends it instead. |

**Hints.** After each work session finishes and when a project opens, the core counts
finished work sessions since the last audit or hint (quick chats are not counted:
they are short and frequent, and would raise the hint too often; their signals still
count). Every `hint_every_sessions`
(default 10) it raises a `session_count` hint. It also raises a `correction` hint
(the user corrected paths a guideline, skill or check covers; the summary quotes why
it covers them, e.g. "`.claude/skills/x.md` line 12 mentions `src/lib/`") and a
`dead_reference` hint (an instruction file names a path or command that is gone). The
manual guide never counts for a correction hint: agents don't read it. A correction is
a review that requested changes, a denied permission, a hand edit, an interrupted
turn, or a discard **with a reason** (a discard without one is not a correction). A
hint is an inbox item of kind `hint` (title "Audit hint: …", `detail` with an "In:"
line naming the sessions and "Evidence:" lines,
`InboxItem.hint`, actions `start_audit`, `dismiss`). `start_audit` runs `audit.start
{hint_id}`. A hint is not raised again until it has new evidence. Each raise is a
`hint_raised` event.

**Token gate.** An audit or init session has `Session.token_gate {used_tokens,
limit_tokens, pause}`. The limit starts at `settings.audit.audit_token_limit`
(default 150000). `used_tokens` counts input, output and cache-creation tokens of the
session (cache reads do not count). When a turn ends at or over the limit, the
session is paused (`pause: true`; it is `idle`): `session.send` to it fails with
`InvalidState` 1020. An inbox item of kind `token_gate` is added (title "Audit paused
at token limit" or "Init paused at token limit", `InboxItem.token_gate`, `session_id`,
actions `continue` → `audit.continue`, `stop` → `session.stop`). The check runs at
turn end, so one long turn can overshoot. A completed audit turn under the limit
records the audit (the session count for hints restarts there).

**Checks.**

| Method | Params → Result | Notes |
|---|---|---|
| `check.list` | `{project_id}` → `{checks: [CheckEntry{info, script, last?, last_run?}], problems}` | The checks in the user's checkout: `CheckInfo {name, file, description?, rule?, interpreter?, timeout_secs, applies_to, problems}`, the script text, and the newest result from any changeset or `check.run`. |
| `check.run` | `{project_id, changeset_id?}` → `{results: [CheckResult], changeset_id?, revision?}` | With `changeset_id`: runs the checks in that changeset's worktree and stores them on the changeset (`InvalidState` 1020 without a worktree or while they run). Without: runs them in the user's checkout. |

Checks run automatically when a changeset enters review and on each new revision, off
the project's operation lock, at most `check_parallelism` at a time. Each has
`check_timeout_secs` and an output cap of `check_output_cap_bytes`. The scripts and
`checks.toml` are always taken from the **user's checkout**: a branch that edits
`.driver/checks/` does not change what grades it. A script runs with the workspace as
its working directory, with `DRIVER_CHECK_NAME`, `DRIVER_WORKSPACE`,
`DRIVER_CHANGED_FILES` (path of a file listing the changed paths, one per line; unset
when unknown), `DRIVER_BASE` and `DRIVER_HEAD` (commits, when known). Interpreters:

- `.ps1`: `pwsh`, else Windows PowerShell, with `-NoProfile -ExecutionPolicy Bypass
  -File`.
- `.cmd` and `.bat`: `cmd /D /S /C`.
- `.sh`: Git Bash on Windows (never WSL's `bash.exe`).
- `.py`: python.
- `.js`, `.mjs` and `.cjs`: node.

Exit code 0 means `passed`. A timeout kills the whole process tree.

Results go to:

- `check_run` events, one per check (the audit's input);
- `Changeset.audit_checks` with `checks_revision` (the revision they ran on) and
  `checks_running`;
- `QueueEntry.checks` (names of failing checks);
- `checks.updated` (`running: true` first, then the results).

`CheckResult`: `{name, file, rule?, status: passed|failed|timed_out|error|skipped,
exit_code?, duration_ms, message, stdout_tail, stderr_tail, truncated}`. Checks do not
block `review.approve`; they inform the reviewer.

**Guidelines, manual guide, skills.**

| Method | Params → Result | Notes |
|---|---|---|
| `guideline.list` | `{project_id}` → `{guidelines: [GuidelineInfo{name, path, text, standing_tokens, rendered, problems}], rendered, standing_tokens}` | `rendered` is the block the core writes into `CLAUDE.md`. |
| `manual.get` | `{project_id}` → `{manual?: ManualInfo}` | `ManualInfo {path, text, standing_tokens, created, template}`. |
| `manual.ensure` | `{project_id}` → `ManualInfo` | Creates `.driver/manual.md` from the template (build and test commands, layout, checks) when it is missing (`created: true`); returns it either way. |
| `skill.list` | `{project_id}` → `{skills: [SkillInfo]}` | Project skills and library skills. `SkillInfo {name, scope: project\|library, path, description, standing_tokens, body_tokens, body_bytes, files, usage, pending_proposals, problems, library}`. `usage {sessions_available?, sessions_invoked, invocations, last_used?, last_used_session?, sessions_since_last_use?}` comes from the log (work sessions only). `library`: `not_in_library`, `only_in_library` (library entries), `same`, `library_newer`, `project_newer`, `diverged` or `differs`. |
| `skill.get` | `{project_id, name, scope?}` → `{name, scope, files: [{path, text}]}` | `SKILL.md` first. Default scope: project, else library. |
| `skill.save` | `{project_id, name, content, files?}` → `{name, changes}` | The user's own edit: `content` is `SKILL.md` (front matter with `name` = the folder name and a `description`, then instructions; else `ProposalInvalid` 1080 with `data.problems`); `files` replace the other files of the folder when given. Re-places skills. |
| `skill.remove` | `{project_id, name}` → `{name, changes}` | Deletes `.driver/skills/<name>/` and its placed copy. |
| `skill.promote` | `{project_id, name}` → `{name, changes}` | Copies the project skill into `<data dir>/library/skills/<name>/`. |
| `skill.library.add` | `{project_id, name}` → `{name, changes}` | Copies a library skill into the project; `InvalidState` 1020 when the project has one (use `update`). |
| `skill.library.update` | `{project_id, name}` → `{name, changes}` | Replaces the project copy with the library's. |

Every skill change publishes `skill.updated {project_id, names}`. `changes` are
`FileChange {path, kind: created|modified|deleted, bytes}`.

**Init mode** reads the project's Claude Code CLI history once, so a new project
starts with cards and skills learned from earlier work. The history is
`~/.claude/projects/<encoded project path>/*.jsonl`. `CLAUDE_CONFIG_DIR` overrides
`~/.claude`, and `DRIVER_CLAUDE_HISTORY_DIR` overrides it for the core (tests, other
profiles).

| Method | Params → Result | Notes |
|---|---|---|
| `init.preview` | `{project_id, extra_roots?}` → `{source_dir, sessions: [CliSessionInfo], skipped, first?, last?, status}` | No model call. `CliSessionInfo {id, path, bytes, modified?, started?, ended?, first_prompt?, messages, files_touched, imported}`. `extra_roots`: further project paths whose history counts (e.g. the repo's old location). `imported`: read by an earlier run and not grown since. |
| `init.start` | `{project_id, exclude?, extra_roots?, backend?, model?}` → `Session` | Digests the new or grown transcripts minus `exclude` (CLI session ids), then starts a read-only session: `tool_scope: init`, preset `advisor`, token gate as for audits. The brief lists the transcripts. The session reads them with `init.history_page` and hands in findings with `init.submit`. `InvalidState` 1020: one is running, the last outcome is not applied yet, nothing is new or grown, or there is no history. |
| `init.status` | `{project_id}` → `InitStatus {state: not_started\|running\|outcome_ready\|done, session_id?, started_at?, completed_at?, runs, imported_files}` | |
| `init.outcome` | `{project_id}` → `{session_id?, outcome?: InitOutcome, applied}` | `InitOutcome {cards: [CardSuggestion{title, description, acceptance, suggested_state: ready\|backlog, evidence}], done_candidates: [{title, note, evidence}], skill_proposals: [Proposal], plugin_suggestions: [{name, summary, tools, panel?, benefit, evidence}], rejected: [{item, reason}]}`. `rejected` lists submitted items the core refused (missing or invented evidence, duplicates of existing cards, proposals already pending or rejected). |
| `init.apply` | `{project_id, cards: [index], plugin_suggestions?: [index], edits?: [{index, title?, description?, acceptance?, state?}], extra?: [{title, description?, acceptance?, state?}]}` → `{cards: [Card]}` | Creates the chosen cards as the **user's** cards (`author: user`) in one step: suggested cards (an `edits` entry overrides that card's fields and column; the description gets the evidence lines unless overridden), one backlog card per chosen plugin suggestion, then the `extra` cards (default `backlog`). Everything is validated before the first card is created: an unknown or repeated index, an edit for a card not in `cards`, an empty title or state `done` fail with -32602 and create nothing. `InvalidState` 1020 with no outcome or when it was already applied. Resolves the `init_outcome` inbox item and publishes `card.updated` per card and `init.updated`. |

When the init session submits, the core validates the findings into the pending
outcome. It stores `skill_proposals` as ordinary pending proposals (inbox,
`proposal.decide`), adds an inbox item of kind `init_outcome` ("Init results ready",
the report in `detail`, action `dismiss`) and publishes `init.updated {status,
outcome}`. `done_candidates` are information only: the core never creates or moves a
card to `done`; the user does that on the board. The marker remembers which
transcripts (and how many lines of each) were imported, so a later run reads only new
or grown ones.

### Review

| Method | Params → Result | Notes |
|---|---|---|
| `review.queue` | `{project_id, include_final?}` → `{entries: [QueueEntry]}` | `{changeset, card_title, session_state, checks: [], merge_message}`. `merge_message` (open changesets only) is what `review.approve` uses without `message`: the card title (else the changeset title), a blank line and the first paragraph of the card description (cut at 600 characters). Clients show it for editing before a merge. |
| `review.get` | `{changeset_id}` → `Changeset` | |
| `review.diff` | `{changeset_id}` → `Diff` | Open: the branch against its merge base. Merged/discarded: the recorded commits. |
| `review.guide` | `{changeset_id}` → `{guide?, stale, writing, error?}` | The changeset's review guide (see "Review guides" below). `stale`: the changeset's `revision` or `head_commit` changed since it was written. `writing`: a `review.write_guide` is running. `error`: why the last attempt failed (cleared when a new one starts). |
| `review.write_guide` | `{changeset_id}` → `{guide?, stale, writing, error?}` | Writes (or rewrites) the guide. **Replies at once** with `writing: true`; `review.guide_done` follows. A second call while one runs only returns the state. Fails with 1020 when the changeset's backend cannot answer one-off requests. |
| `review.comment` | `{changeset_id, comments: [{path, hunk?, line?, old_side?, body}], summary?}` → `Changeset` | State `changes_requested`. The comments go to the same session as its next message (`origin: review_comments`): each one cites `path:line` and quotes that line (`- src/a.rs:12` then `  > the line`, then the comment indented), with `(old version, removed by you)` for `old_side` lines; a `hunk` without `line` cites the hunk's first changed line; neither cites the whole file. When that turn ends, the changeset is re-queued with `revision + 1`. Fails with 1020 if the session is busy or taken over. |
| `review.edit` | `{changeset_id, path, content, message?}` → `Changeset` | Whole-file replacement, committed in the worktree as the **user's** commit (the user's git identity). Bumps `revision`. Fails with 1020 if the session is busy. |
| **`review.edit_lines`** | `{changeset_id, path, start_line, end_line, expected_old_lines, new_lines, message?}` → `Changeset` | Line range on the **new side** (`new_line` numbers of `review.diff`), 1-based, `end_line` inclusive. `end_line = start_line - 1` inserts before `start_line`; `start_line = count + 1` appends. `expected_old_lines.len()` must equal `end_line - start_line + 1` (else -32602). If the file no longer has those lines, it fails with **`StaleEdit` 1041** and changes nothing. Line endings and the final newline are kept. Committed as the user. Bumps `revision`. Maps onto driver-git `FileEdit::ReplaceLines { expected_old_lines: Some(..) }`. |
| `review.approve` | `{changeset_id, merge_style?, message?, stash_overlap?}` → `Changeset` | Merges into the base branch in the user's checkout (squash by default; an empty or missing `message` means the queue entry's `merge_message`). Uncommitted work left in the worktree is committed first (`<card title> (agent work, session <short id>)`, or as the user while taken over). Then removes the worktree and branch, sets the session `finished` and the card `done`, and re-tests the rest of the queue (§5). Refuses with 1020 if the session is busy, with 1030 / 1032–1038 for git refusals (§7), and with 1033 on conflicts. With `stash_overlap: true`, the user's uncommitted edits that would refuse it with `DirtyOverlap` 1034 are stashed (only those paths), the merge runs, and the stash is popped; a failed merge restores them before the error. If popping fails (the merge changed the same lines, or added a file the user had untracked), the stash is kept and a `notice` inbox item says so and how to get the edits back. |
| `review.discard` | `{changeset_id, reason?, card_to?}` → `Changeset` | `reason` (optional) is stored as the review summary and makes the discard a correction for the audit. Keeps the commits under `refs/driver/discarded/<session>/<ts>` for 7 days (`discarded_ref`, `expires`). Removes the worktree and branch, sets the session `finished` and its cards to `card_to`: `ready` (default), `backlog` (parked) or `done` (settled without merging); anything else is refused with -32602. |
| `review.request_update` | `{changeset_id, note?}` → `Session` | Resumes the changeset's session and asks it to rebase onto the moved base branch (`origin: update_request`). The resulting turn re-queues the changeset with a new revision. |
| **`review.resolve_conflicts`** | `{changeset_id, note?}` → `Session` | User-only (like every non-`bridge.*` method; no gateway tool reaches it). For a changeset that no longer merges cleanly ("Resolve in session"). Re-tests it against `base_branch` first (`changeset.updated` when `mergeable`, `needs_update` or `conflicts` changed). If it merges cleanly now, the `needs_update` inbox item is resolved and the call fails with 1020 ("nothing to resolve"). Otherwise it resumes the session the way `session.resume` with a message does (the same refusals: `taken_over`, `finished`, stopping, not logged in; a session whose process is not running is started again with `--resume`) and sends a prepared message (`origin: update_request`): the base branch, the conflicting files (`conflicts`), and the steps — `git merge <base>` in its worktree, resolve every conflict keeping the intent of both sides, commit the merge, run the project's checks or tests if any, end the turn. `note` is appended as "Note from the user". The `needs_update` inbox item is resolved and the card moves to `in_progress`. The turn's end re-queues the changeset with a new revision (`needs_update: false` when the merge resolved it). 1020 also when the changeset has no session (a leftover branch), is merged or discarded, or its session is busy. The `needs_update` inbox item's `resume` action calls this. |

**Goals.** `session.start {goal}` stores `Session.goal = {condition, pending: true}`
(the text on one line). After the session's next completed turn the core sends `/goal
<condition>` (`user_message` with `origin: core`), so the agent reads its task first.
Claude Code then keeps the condition as its goal and goes on until it holds. The core reads
the backend's own goal messages, from `/goal` sent by anyone, into `Session.goal =
{condition, status?, turns?, pending?}`: `Goal set: <c>`, `Goal active: <c> (<status>)`
(`turns` when the status says `<n> turns`), and `Goal cleared...` / `No goal set...`, which
remove it. Only the backend's command output counts (Claude Code: an assistant message with
`local_command_run.command == "goal"`), not the agent's prose. `session.stop` keeps the goal
and marks it `pending` again: when the session goes on (work left for review), the next
process gets `/goal` again after its first completed turn. The fake backend answers `/goal`
the same way.

**Review guides.** `review.write_guide` asks the changeset's backend, in a fresh
conversation that is not kept, for a tour through the change (Claude Code: `-p
--no-session-persistence --tools Read,Grep,Glob --strict-mcp-config`, run in the
changeset's worktree, else the project root, with its session's model). The prompt holds
the diff with line numbers (files past 200 kB are only named) and the project's
`review_guide_instructions`. The answer must be one JSON object: `stops` in reading order,
each `{title, summary (markdown), attention (risk|contract|tradeoff|product|accessibility|none),
mechanical, excerpts: [{path, start_line, end_line, notes: [{line, note}]}]}`, and
`questions` (open questions for the reviewer). The core checks it: every path is in the
diff, ranges are 1-based and ordered, notes sit inside their excerpt, tags are known. A bad
answer is asked again once with the reason; a second bad one becomes the `error`. Mechanical
stops are moved last. The guide is stored per changeset with the `revision` and
`head_commit` it was written for and the cost of both attempts (`cost_usd`); it is not
part of the session's usage. Line numbers are new-side numbers (old side for a deleted
file). Each attempt gives up after 10 minutes.

### Images

`session.send` and `quick.send` take `images: [{media_type, data}]` (base64 `data`) with
the message. Accepted: `image/png`, `image/jpeg`, `image/gif`, `image/webp`
(`driver_proto::IMAGE_MEDIA_TYPES`), at most 5 MiB decoded each (`MAX_IMAGE_BYTES`) and 8
per message (`MAX_IMAGES_PER_MESSAGE`). Anything else (another type, too large, too many,
bad base64) is refused with -32602 and a message saying which, before anything is sent
or recorded. A message may be images only.

The core stores each image once, by content, as `<data dir>/blobs/<sha256>.<ext>`
(`png`, `jpg`, `gif`, `webp`), shared by all projects; events never carry the bytes. The
`user_message` event lists them as `images: [ImageRef]` with
`ImageRef = {sha256, media_type, size}`, and the backend gets them as image content
blocks with the text. A first message keeps its images until it reaches the backend, so a
resume after a failed start sends them too (`session.resume` itself takes no images).
Images a tool returns (a Read of a PNG, a screenshot tool) are stored the same way: the `tool_result` event's `content` has an `[image]` line per image and
`images` lists the refs (types outside the four above are left out). `images` is absent
when empty, so older events read as before. `blob.path` turns a ref into a file path.

### Inbox and events

| Method | Params → Result | Notes |
|---|---|---|
| `inbox.list` | `{project_id?, include_resolved?}` → `{items}` | Kinds: `permission_request`, `question` (with `question: QuestionRequest` as asked; answered by `question.answer`, `dismiss` skips it), `leftover`, `session_failed`, `needs_update`, `notice`, `plugin_activation` (with `plugin: PluginRequest`; answered by `plugin.activate`, see Plugins), `mcp_approval` (with `mcp: McpServerRequest`; see External MCP servers), `hint` (with `hint: Hint`), `proposal` (with `proposal: Proposal`), `token_gate` (with `token_gate` and `session_id`), `init_outcome` (see Audit loop). |
| `inbox.resolve` | `{item_id, action}` → `InboxItem` | Each item lists its allowed `actions`: `dismiss`, `keep` (leftover: stop reporting it), `delete` (leftover: remove the worktree/branch/ref, explicitly), `open_as_review` (leftover: commit what is there and queue it), `resume` (failed session: `session.resume`; needs-update changeset: `review.resolve_conflicts`), `start_audit` (hint: `audit.start {hint_id}`; the reply is the item, the session arrives as `session.updated`), `accept` / `reject` (proposal: `proposal.decide` without edits; its errors are returned as they are; MCP approval: `mcp.approve` with the item's fingerprint / `mcp.remove`), `continue` / `stop` (token gate: `audit.continue` / `session.stop`). |
| `events.query` | `{project_id, session_id?, after_seq?, limit?, kinds?}` → `EventPage` | The raw log. |

Event `data.type` values:

| Area | Types |
|---|---|
| Session lifecycle | `session_started` (`parent_session?`: the orchestrator or project manager that started it), `session_state_changed`, `backend_started` (`resumed`), `backend_exited` (`code` and `error` are both `null` when the core ended the process: stop, take-over, merge, discard, core exit; the real status is in the core log), `backend_init` (`backend_session_id`, `model`, `tools`, `mcp_servers`, …) |
| Turn content | `user_message` (`origin`, `images?`), `assistant_text`, `thinking`, `tool_call`, `tool_result` (`images?`; see "Images"), `task_started`, `task_finished`, `turn_ended` (`outcome`, `usage`, `terminal_reason`, …; `partial: true` with `terminal_reason: cut_off` when the turn was cut off before the backend's final report, e.g. a killed or crashed process or a core that stopped mid-turn: `usage` is then what the stream had reported so far; `wakeup: true` when the backend started the turn itself because a background task finished, with no user message asking for it (absent otherwise); `error` on a failed turn is a plain-language explanation followed by the backend's own text, e.g. "The API is overloaded (HTTP 529). Try again in a moment. Claude Code said: Overloaded"), `rate_limit` |
| Permissions | `permission_requested`, `permission_decided`, `permission_cancelled`, `classifier_denied` (`tool_use_id`, `tool_name`, `summary`, `reason?`), `classifier_inactive` (`reason`) |
| Questions | `question_asked` (`request_id`, `kind`, `tool_name`, `questions`, `plan?`), `question_resolved` (`request_id`, `kind`, `state`, `answers` (when answered), `message?` (skip note or why it was withdrawn)) |
| Review and board | `changeset_updated`, `review_recorded`, `card_created`, `card_updated`, `card_moved`, `card_deleted` |
| Gateway, plugins and panels | `tool_usage` (`op`, `tool`, `source`, sizes and token estimates, `spilled?`, `full_bytes?`; see Gateway), `draft_offered` (`plugin`, `panel?`, `text`), `plugin_changed` (`name`, `state`, `detail?`) |
| Audit loop | `check_run` (`changeset_id?`, `revision?`, `check` (file), `name`, `rule?`, `status`, `exit_code?`, `duration_ms`, `message`), `instructions_rendered` (`target`, `est_tokens`, `changed`), `proposal_created` (`proposal_id`, `title`, `target`, `action`, `origin`), `proposal_decided` (`proposal_id`, `state`, `note?`), `proposal_applied` (`proposal_id`, `files`), `proposal_committed` (`proposal_id`, `commit`, `branch`, `files`), `branch_updated` (session: `target`, `commit`, `reason`), `hint_raised` (`hint_id`, `trigger`, `title`) |
| Other | `taken_over`, `handed_back`, `agreement_changed`, `side_question` (`btw_id`, `usage`, `error?`: a `session.btw` answer; not a transcript line, its usage is not part of the session's totals), `limit_reset` (`action`, `resets_at`, `outcome`, `detail?`; see `session.limit_reset`), `edit_from` (see "Checkpoints"), `manager_report` (`summary`, `details`, `needs_user?`; see Project manager), `error` |

## 4. Objects (key fields)

- **Project**: `id` (stable, derived from the repo root), `name`, `root`,
  `data_dir`, `settings` (`default_backend`, `default_preset`, `default_model`,
  `merge_style`, `session_cap`, `commit_rule`, `inherit_user_mcp`,
  `max_tool_result_tokens?`, `audit`, `permission_classifier?`, `default_effort?`,
  `worktree_setup?`, `worktree_setup_timeout_secs?`, `auto_resolve_conflicts`,
  `commit_accepted_proposals`, `usage_limit_action` (`off|resume|snooze`; omitted
  while `off`), `keep_awake` (default `true`: on Windows the core keeps the computer
  from sleeping while a session of the project is starting or running, has background
  tasks, or has a resume armed for a usage-limit reset, and for 2 minutes after; the
  display may still turn off), `review_guide_instructions?` (added to the review guide
  prompt, e.g. what this project's reviewers care about), `settle_command?`,
  `stop_on_settle?`, `plan_parallel?` (how many step sessions an orchestrator runs at
  once; default 3), `manager?` (`[manager]`, see Project manager)),
  `current_branch`,
  `has_commits`, `open`.
  - `settings.audit` (`[audit]` in `project.toml`; every field has a default):
    `hint_every_sessions` (10), `skill_unused_sessions` (30),
    `unused_signal_sessions` (10), `repetition_min_sessions` (3),
    `friction_min_failures` (3), `audit_token_limit` (150000),
    `check_timeout_secs` (120), `check_parallelism` (4),
    `check_output_cap_bytes` (65536), `page_tokens` (4000). Omitted from the JSON
    while all are at their defaults. `project.update_settings` replaces the whole
    settings object, so send `audit` back as received (a missing `audit` resets it
    to the defaults).
- **Card**: `id`, `title`, `state` (`backlog|ready|in_progress|review|done`),
  `created`, `updated`, `author` (`user|agent`), `sessions`, `description`,
  `acceptance`, `file`, **`order`** (§6), `follows?`, `depends_on` (omitted while
  empty; see Dependencies under Board).
- **Session**: `id`, `project_id`, `card_id`, `title`, `backend`, `preset`, `model`,
  `state` (`starting|running|waiting_permission|waiting_answer|idle|interrupted|taken_over|finished|failed`),
  `live`, `workspace` (`kind: checkout|worktree`, `path`, `branch`, `base_branch`,
  `base_commit`), `backend_session_id`, `changeset_id`, `usage` (tokens, `cost_usd`,
  `turns`, `partial_turns`), `reported_model`, `background_tasks`, `stalled_until`,
  `error`, `stopping`, `tool_scope` (`work|audit|init|quick|plan|manage`; omitted when
  `work`),
  `parent_session` (the orchestrator or project manager that started it with
  `plan.start` or `manage.start`; omitted otherwise),
  `effort` (`low|medium|high|xhigh|max`; omitted when the backend decides), `archived`
  (quick chats only: replaced by a newer chat; omitted when `false`),
  `cards` (`create` for a reverse-mode session; omitted otherwise), `token_gate`
  (`{used_tokens, limit_tokens, pause}`; audit and init sessions only, see Audit
  loop), `permission_classifier` (`true` when Claude Code's classifier decides
  what would otherwise be asked; omitted when `false`), `usage_limit`
  (`{resets_at, turn, action, fire_at, limit_type?}` while a usage limit stopped the
  last turn and its reset has not been handled; see "Usage limit" under Sessions).
  - `busy` means `starting`, `running`, `waiting_permission` or `waiting_answer`.
  - `waiting_answer`: the agent waits for `question.answer` (it wins over
    `waiting_permission` when both are open).
  - `live` and `state` agree: `interrupted` always has `live: false` (a user
    interrupt leaves a live session `idle`). A client counting running sessions
    counts `live || busy`.
  - `usage.partial_turns` counts cut-off turns whose tokens are the stream's
    running totals and whose cost is unknown, so the totals are a lower bound when
    it is non-zero.
  - `stopping` is true from the reply of `session.stop` or `session.take_over` until
    the core has ended the backend, and for a stop, captured and queued the work.
    The `session.updated` that clears it carries the final state. A missing field
    means `false`.
- **Changeset**: `id`, `project_id`, `session_id`, `card_id`, `title`, `backend`,
  `state` (`queued|changes_requested|merged|discarded`), `branch`, `base_branch`,
  `base_commit`, `head_commit`, `worktree`, `stats`, `mergeable`
  (`unknown|clean|conflicts`), `needs_update`, `conflicts` (files that conflicted
  with `base_branch` at the last merge test; omitted when none), **`revision`**, `reviews`,
  `merged_commit`, `discarded_ref`, `expires`, `audit_checks` (`[CheckResult]` of
  the project checks, omitted until they ran), `checks_revision` (the revision they
  ran on; older than `revision` means stale), `checks_running`, `untested` (the
  sentence of the agent's last message saying it did not test or verify the work, e.g.
  "I couldn't run the tests here"; set from each completed turn, omitted when the
  message said nothing of the kind).
- **QuestionRequest**: `id`, `project_id`, `session_id`, `card_id?`, `kind`
  (`ask|plan`), `tool_name`, `tool_use_id?`, `input` (as the backend sent it),
  `questions` (`[{question, header?, options: [{label, description?}],
  multi_select}]`; a plan has one: `Approve this plan?` with `Approve` / `Keep
  planning`), `plan?` and `plan_file?` (kind `plan`), `state`
  (`pending|answered|skipped|cancelled`), `answers` (`[{selected, other?}]`, once
  answered), `message?` (skip note, or why it was withdrawn), `created`, `resolved?`.
- **QueueEntry**: `changeset`, `card_title`, `session_state`, `checks` (names of the
  failing checks of the current revision), `merge_message`.
- **Diff**: `files: [{old_path, new_path, status, binary, additions, deletions,
  hunks: [{old_start, old_lines, new_start, new_lines, header, lines: [{kind:
  context|added|removed, old_line, new_line, text, no_newline}]}]}]`, `stats`.
- **InboxItem** (added fields, each only on its kind): `plugin` (`PluginRequest`,
  `plugin_activation`), `hint` (`Hint {id, trigger: {type: correction {covered_by}
  | dead_reference | session_count {sessions}}, title, summary, evidence,
  signal_ids, new_evidence, raised_at}`, `hint`), `proposal` (`Proposal`,
  `proposal`), `token_gate` (`{used_tokens, limit_tokens, pause}`, `token_gate`),
  `question` (`QuestionRequest` as asked, `question`).
- **PluginInfo**: `project_id`, `name`, `description`, `state`
  (`pending|starting|active|failed|disabled|invalid`), `manifest` (`null` when
  invalid), `dir`, `approved`, `changes` (pending after an approval: one line per
  change), `tools` (`[{name, description, est_tokens, model_visible, app_visible,
  resource_uri?}]`, from the last run), `error?`, `stderr_tail?`, `log?` (the server's
  stderr log path), `restarts`, `pid?`, `fingerprint`, `files` (`[{path, hash, size}]`,
  hash = FNV-1a 64), `library?` (`LibraryLink`), `updated`.
- **PluginManifest**: `name`, `description`, `server {command, args, cwd?}`,
  `panels [{id, title, uri}]`, `capabilities {network, paths, env}`.
- **PluginRequest**: `name`, `dir`, `manifest`, `files`, `fingerprint`, `changes`.
- **LibraryPlugin**: `name`, `description`, `dir`, `manifest?`, `fingerprint`,
  `files`, `updated`, `in_project`, `newer`.
- **PanelInfo**: `project_id`, `plugin`, `id`, `title`, `uri`, `available`.
- **PanelContent**: `project_id`, `plugin`, `uri`, `mime_type`
  (`text/html;profile=mcp-app` for MCP Apps views), `html`, `csp`
  (`{connect_domains, resource_domains, frame_domains, base_uri_domains}`),
  `csp_header`, `permissions`, `prefers_border?`, `meta`.

## 5. Changeset revision and staleness

`revision` starts at 1 and only grows. It is bumped whenever the branch tip, and so
the `review.diff` result, changes:

- an agent turn that changed files (also after `review.resolve_conflicts` or
  `review.request_update`, i.e. the update onto the moved base);
- `review.edit` and `review.edit_lines`;
- re-entering the queue after review comments, even without file changes.

**Every bump is published as `changeset.updated`.** An open review view keeps the
revision it rendered and refetches `review.diff` when a notification carries a
higher one. Changes that do not touch the diff (`mergeable`, `needs_update`, `state`)
also send `changeset.updated`, but without a bump.

After a merge the core re-tests every other open changeset with the same base:

- `mergeable`, `needs_update` and `conflicts` are updated (`changeset.updated`, no bump).
- Changesets that now conflict get a `needs_update` inbox item (actions
  `resume`/`dismiss`).
- `review.approve` on such a changeset fails with `MergeConflicts` 1033
  (`data.paths`).
- The client offers `review.resolve_conflicts` ("Resolve in session"). With
  `settings.auto_resolve_conflicts` (default `true`) the core sends that request
  itself when the changeset newly conflicts and its session is idle; a busy or
  finished session only gets the inbox item.

Line edits carry their own staleness check (`expected_old_lines`). A client that
edits from a diff of an older revision gets `StaleEdit` 1041, refetches
`review.diff`, and retries.

## 6. Card order

Each card file header has an integer `order: <n>` (written by the core). Board order
within a column is `order` ascending; cards without `order` (hand-written files) come
last, by `created`. `card.list`, `project.snapshot.cards` and the board view use this
order.

`card.move {state, index}`:

- `index` is the 0-based position in the target column **counted without the moved
  card**, i.e. the position the card ends up at. An index past the end means the end.
- Without `index`: if the column changes, the card goes to the end of the new column.
  If it is the same column, nothing happens.
- New orders are midpoints between the neighbours, with gaps of 1024 (`ORDER_GAP`),
  so a move normally rewrites only the moved card's file. When no gap is left, or a
  neighbour has no `order`, the column is renumbered (1024, 2048, …).
- Every rewritten card is published as `card.updated`. Clients may simply re-sort a
  column by `order` on every `card.updated`.
- `card.create` and automatic moves append at the end of the target column.

## 7. Errors

`error: {code, message, data?}`. Clients branch on `code`; `message` is for humans.

| Code | Name | Meaning / `data` |
|---|---|---|
| -32700 / -32600 / -32601 / -32602 / -32603 | JSON-RPC standard | parse / request / method / params / internal |
| 1001 | VersionMismatch | `initialize` with another protocol version |
| 1004 | NotFound | unknown project, card, session, changeset, request or inbox item |
| 1010 | NotAGitRepo | `data: {path, can_init}`; the client may offer `project.init_git` |
| 1011 | ProjectNotOpen | |
| 1020 | InvalidState | e.g. approve while the session is working, send to a taken-over or finished session, answer a decided request or a settled question, `session.set_options` on a finished session, `quick.open` of a finished chat |
| 1021 | SessionCapReached | |
| 1022 | CheckoutBusy | one Pair session per checkout (quick chats do not count) |
| 1030 | NotMergeable | |
| 1031 | GitError | other git failure; `message` carries git's output |
| 1032 | WorktreeDirty | GitRefusal |
| 1033 | MergeConflicts | GitRefusal, `paths` = conflicting files |
| 1034 | DirtyOverlap | GitRefusal, `paths` = the user's uncommitted files the merge would touch, `worktree` |
| 1035 | OperationInProgress | GitRefusal, `worktree`, `detail` = the operation |
| 1036 | ConcurrentUpdate | GitRefusal; the target moved while merging, retry |
| 1037 | CheckoutBlocked | GitRefusal, `worktree`, `detail` (git stderr) |
| 1038 | NothingToMerge | GitRefusal |
| 1039 | UnmergedWork | GitRefusal; removing a branch or worktree would lose work |
| 1040 | BackendError | the backend failed to start or crashed |
| **1041** | **StaleEdit** | GitRefusal `{kind: "stale_edit", paths: [path], detail: reason}` |
| 1050 | Forbidden | The connection's role may not call this method (§1, Caller roles). This includes a bridge calling for another session. |
| 1060 | ShuttingDown | |
| 1070 | PluginNotActive | The plugin is not active (pending, starting, failed, disabled or invalid): `panel.fetch`, `panel.call_tool`, `panel.read_resource`. |
| 1071 | PluginInvalid | `plugin.toml` is missing or invalid, or the name is not a valid plugin name (`plugin.activate`). |
| 1072 | PluginChanged | `plugin.activate` with a `fingerprint` the folder no longer has; `data: {fingerprint}` is the current one. `plugin.file` whose content no longer has the reviewed hash; `data: {path, hash}` is the hash on disk. Show the request again. |
| 1073 | PluginCallFailed | The plugin's server crashed, timed out or answered a panel call with a protocol error. |
| 1074 | McpChanged | `mcp.approve` (or accepting the inbox item) with a `fingerprint` the definition no longer has; `data: {fingerprint}` is the current one. Show the request again. |
| 1075 | McpFailed | The keychain failed or is not supported on this platform (`mcp.secret_*`), or the server could not be reached. |
| 1080 | ProposalInvalid | A proposal, edited proposal content or skill fails validation (`proposal.decide`, `skill.save`, `skill.*` names); `data: {problems: [string]}`. |
| 1081 | ProposalStale | `proposal.decide` accept: the target file changed since the proposal was made (or a `patch` edit no longer matches). Nothing was written; the proposal stays pending. Show it again or reject it. |

**Git refusals are structured.** For codes 1032–1039 and 1041, `data` is a
`GitRefusal`:

```json
{"kind": "conflicts", "message": "…same as error.message…", "paths": ["src/a.rs"],
 "worktree": "C:/…/wt/p-…/…", "detail": "…"}
```

- `kind` is driver-git's error variant in snake_case: `worktree_dirty`, `conflicts`,
  `dirty_overlap`, `operation_in_progress`, `concurrent_update`, `checkout_blocked`,
  `nothing_to_merge`, `unmerged_work`, `stale_edit`.
- `paths` are repository-relative with `/` separators. Empty `paths`, `worktree` and
  `detail` are omitted.
- Every refusal happens before anything was changed.

The integration tests assert this for 1033 (`kind: conflicts`, `paths`) and 1041.

## 8. Main flows

### Open a project (shell start)

```
connect → initialize → subscribe{events?: false}
→ project.list            (to show recent projects)
→ project.snapshot{project_id | path}   (one round trip: project+settings, cards,
                                          sessions, queue, inbox, permissions, last_seq)
  NotAGitRepo 1010 → offer project.init_git{path}
```

### Card → implementer → review → merge

```
card.create{state: ready}                       → card.updated
session.start{card_id, preset: implementer}     → session.updated(starting→running),
                                                  card.updated(in_progress)
  … event(assistant_text/tool_call/…) …          (with events: true)
turn ends with changes                          → changeset.updated(queued, revision 1),
                                                  card.updated(review), session.updated(idle)
review.diff{changeset_id}
review.comment{comments}                        → changeset.updated(changes_requested),
                                                  session runs again → changeset.updated(queued, revision 2)
review.edit_lines{…} / review.edit{…}           → changeset.updated(revision+1)
review.approve{changeset_id}                    → changeset.updated(merged), card.updated(done),
                                                  session.updated(finished); worktree+branch removed;
                                                  other changesets re-tested (changeset.updated,
                                                  inbox.updated(needs_update) on conflicts)
review.resolve_conflicts{changeset_id}          → (conflicting changeset) session.updated(running),
                                                  card.updated(in_progress); turn merges the base →
                                                  changeset.updated(queued, revision+1, mergeable: clean)
```

### Permission round trip

```
backend tool call → mcp-bridge → bridge.permission (blocks)
  rule allow/deny → decided at once (permission_decided event, decided_by: rule)
  ask → permission.requested + inbox.updated(permission_request)
        + session.updated(waiting_permission)
client: permission.answer{request_id, behavior, message?, always_allow?}
  → permission.resolved, inbox item resolved, session.updated(running); bridge returns
session.interrupt / take_over / stop / core exit while pending
  → permission.resolved(cancelled)
```

### Question round trip

```
backend AskUserQuestion / ExitPlanMode → mcp-bridge → bridge.permission (blocks)
  no rule, no classifier: always the user
  → question.requested + inbox.updated(question) + session.updated(waiting_answer)
    + event question_asked
client: question.answer{request_id, answers: [{selected, other?}]}
  → question.resolved(answered), event question_resolved, inbox item resolved,
    session.updated(running); bridge allows with the answers (plan: Approve allows,
    Keep planning denies with the feedback)
client: question.answer{request_id, skip: true, message?}   (or inbox dismiss)
  → question.resolved(skipped); bridge denies: "The user declined to answer. …"
session.interrupt / take_over / stop / backend cancel while pending
  → question.resolved(cancelled); bridge denies: "The question was withdrawn …"
core restart while pending
  → question.resolved(cancelled); the continue prompt says it was never answered
```

### Take over / hand back

```
session.take_over{session_id} → HandoffBrief (markdown + structured) at once; session
                                 taken_over + stopping, pending requests cancelled
  session.updated(taken_over, stopping: false)   process ended, workspace state recorded
  user edits in workspace.path (terminal pane, editor)
session.hand_back{session_id, note?} → session running; the agent receives a git-computed
                                        description + diff of the user's changes
  implementer worktree: agent work committed at the take-over ("<card title> (agent
  work, session <short id>)", Agentic Driver); the user's edits committed at the
  hand-back ("Manual edits during take over", the user's git identity)
```

### Discard, update, leftovers, restart

- **Discard:** `review.discard` → `changeset.updated(discarded, discarded_ref,
  expires)`, `card.updated(ready)`, `session.updated(finished)`. The hidden ref is
  pruned after 7 days.
- **Base moved:** after another merge, a conflicting changeset has
  `needs_update: true` (and `conflicts`) plus an inbox item.
  `review.resolve_conflicts` → session runs (`git merge <base>`, resolve, commit) →
  `changeset.updated(revision+1, mergeable: clean)`.
- **Restart:**
  - The core reopens previously open projects.
  - Busy sessions become `interrupted` (`live: false`, reason `the core restarted`).
    Their cut-off turn is recorded as a `partial` `turn_ended` with the usage the
    stream had reported. `session.resume` without text continues the work (core
    continue prompt); `session.send` resumes them with a message. Both go through the
    backend's resume.
  - Worktrees, branches and refs on disk that no session or changeset knows become
    `leftover` inbox items (`keep`, `delete`, `open_as_review`). They are never
    deleted silently.
  - Pending permission requests from before the restart are cancelled.
- **Session failed:** a `session_failed` inbox item (`resume`, `dismiss`).

### Reverse mode (a session makes its own card)

```
session.start{project_id, prompt, preset, cards: "create"}  → session.updated(card_id: null)
  first message = reverse-mode instruction + prompt
  agent: driver call board.create{title, description, acceptance}
                                 → card.updated(author: agent, in_progress),
                                   session.updated(card_id, title)
  agent: board.create again      → card.updated(ready) ; the result says the
                                   changeset belongs to the first card
turn ends (implementer, changes) → changeset.updated(queued), card.updated(review)
no card by the end of turn 1     → the core creates one from the prompt (author: user),
                                   card.updated + session.updated, before queueing
```

### Plugin activation

```
agent (Pair/Implementer): driver call plugin.scaffold{name, template, panel}
  or the user writes .driver/plugins/<name>/plugin.toml
scan (≤ ~1.5 s)               → plugin.updated(pending), inbox.updated(plugin_activation,
                                 plugin: {manifest, files, fingerprint, changes})
user opens a file: plugin.file{project_id, name, path}   (hash default: the request's)
  PluginChanged 1072 {path, hash} → the file changed since the request: wait for the
                                 new request (plugin.updated / inbox.updated)
user reviews; plugin.activate{project_id, name, fingerprint}
  PluginChanged 1072          → the folder changed meanwhile: show the new request
  ok                          → inbox item resolved, plugin.updated(starting → active, tools)
agent: driver find "<name>"   → plugin.<name>.<tool> listed; call works
code edit                     → plugin.updated(starting → active), panel.reload
[server]/[capabilities] edit  → plugin.updated(pending, changes), new inbox item
crash                         → plugin.updated(failed, error, stderr_tail), restarts with backoff
```

### Panel

```
panel.list{project_id}                        → panels (available: plugin active)
panel.fetch{project_id, plugin, uri}          → PanelContent; render html in a web view
                                                with csp_header enforced
panel → host (postMessage JSON-RPC, MCP Apps):
  ui/initialize                               → answered by the shell
  tools/call {name, arguments}                → panel.call_tool → MCP CallToolResult
                                                (own plugin, app-visible tools only)
  resources/read {uri}                        → panel.read_resource
                                                (own plugin's resources only)
  ui/message {content: {text}}                → panel.message → session.draft (draft only)
core → shell:
  panel.tool_result                           → ui/notifications/tool-input + tool-result
                                                to that plugin's panels
  panel.reload                                → panel.fetch again
  plugin.updated(not active)                  → show the panel as unavailable
```

### Hint → audit → proposal → accept

```
work session finishes (every hint_every_sessions-th), or project opens
                              → inbox.updated(hint: {trigger, evidence}, actions start_audit|dismiss)
user: inbox.resolve{start_audit}  (or audit.start{project_id, hint_id})
                              → session.updated(tool_scope: audit, preset: advisor, token_gate)
agent: driver call audit.excerpt{cursor} … audit.propose{title, rationale, target,
       action, content, evidence}
  invalid / no evidence / rejected before → is_error "proposal not stored: …"
  ok                          → proposal.updated(pending), inbox.updated(proposal, cost)
turn ends over the limit      → session.updated(token_gate.pause), inbox.updated(token_gate)
  user: audit.continue{session_id} | inbox.resolve{continue}  → limit raised, resumed
  user: session.stop | inbox.resolve{stop}
user: proposal.get → shows content and cost; optionally edits content
proposal.decide{accept, content?}
  ProposalInvalid 1080 (data.problems) → fix the edit
  ProposalStale 1081          → the file changed; reject or wait for a new proposal
  ok                          → files written (backups in app data), instructions.updated{paths}
                                 (CLAUDE.md block, .claude/skills/), skill.updated (skills),
                                 agreement.updated (+ project.updated if the preset changed),
                                 proposal.updated(accepted), inbox item resolved,
                                 commit on the checkout's branch (result.commit) or
                                 commit_skipped + inbox notice; then worktree sessions on that
                                 branch merge it in (now if idle, else at their turn end):
                                 event branch_updated, changeset.updated
proposal.decide{reject, note?} → proposal.updated(rejected); not raised again without new evidence
```

### Checks on review

```
changeset enters review / new revision
                              → changeset.updated(checks_running: true), checks.updated(running)
checks done                   → check_run events, changeset.updated(audit_checks,
                                 checks_revision, checks_running: false),
                                 checks.updated(results)
review.queue                  → QueueEntry.checks = failing check names
user: check.run{project_id, changeset_id?}   → run again (or on the checkout)
```

### Init mode

```
init.preview{project_id}      → transcripts found (imported ones marked), status
init.start{project_id, exclude}
                              → session.updated(tool_scope: init), init.updated(running)
agent: init.history_page{session, line} … init.submit{cards, done_candidates,
       proposals, plugin_suggestions}
                              → proposal.updated per kept skill proposal,
                                 inbox.updated(init_outcome), init.updated(outcome_ready, outcome)
user: init.outcome            → edits the suggestions in the client
init.apply{cards, plugin_suggestions, edits, extra}
  -32602                      → nothing created; fix the selection
  ok                          → card.updated per card (author: user), init.updated(done),
                                 inbox item resolved
```
