# Claude Code adapter notes

Observed behaviour of the Claude Code CLI as driven by `driver-core`
(`crates/driver-core/src/adapter/claude/`, `src/bridge.rs`). Observed with Claude Code
**2.1.302** on Windows 11 using the `haiku` alias, which resolves to
`claude-haiku-5-5`. Re-check these points when the CLI changes; nothing here comes
from a stability promise.

The line shapes are captured in `crates/driver-core/tests/fixtures/claude/*.jsonl`. The
parser test `every_fixture_parses_without_errors` reads them. The real-CLI tests are in
`crates/driver-core/tests/e2e_claude.rs` and are `#[ignore]`d. Run them with
`cargo test -p driver-core --test e2e_claude -- --ignored --test-threads 1`.

## 1. Process and command line

```
claude -p --output-format stream-json --input-format stream-json --verbose
       (--session-id <driver session uuid> | --resume <backend session id>)
       [--model haiku]
       --permission-mode default|acceptEdits|plan
       [--allowedTools Bash(git status:*) ...] [--disallowedTools ...]
       [--settings <session dir>/settings.json]          # only {"permissions":{"ask":[...]}}
       --mcp-config <session dir>/mcp.json [--strict-mcp-config]   # when inherit_user_mcp = false
       --permission-prompt-tool mcp__driver__permission_prompt      # the bridge also serves `driver` (§4a)
       [--append-system-prompt <workspace / handoff text>]
```

- **One long-lived process per session.** User messages go to stdin as
  `{"type":"user","message":{"role":"user","content":"<text>"}}`, one per line.
  Messages can be sent while a turn is running: they are queued, and the `result`
  reports `queued_turn_count`. When stdin closes, the process ends.
- **Session id.** `--session-id` must be a UUID, so the driver passes its own session
  id. `system/init.session_id` then equals it.
- **`--resume <id>`** continues the conversation in a new process. The e2e test
  checks this after a core restart: the model remembered the file it had created.
  With an unknown id, the process prints a single `result` with
  `subtype:"error_during_execution"` and
  `errors:["No conversation found with session ID: …"]`, then exits. Fixture:
  `badresume.jsonl`.
- **Unknown model.** The result has `subtype:"success"` but `is_error:true`,
  `terminal_reason:"api_error"`, `total_cost_usd:0`, and an explanatory `result`
  text. Fixture: `badmodel.jsonl`.
- **Environment.** Remove `CLAUDECODE` and `CLAUDE_CODE_ENTRYPOINT`. A core started
  from inside a Claude Code session would otherwise pass them on, and the child would
  act as a nested session.
- **Windows.** Use `claude.exe` (the WinGet install) rather than a `.cmd` shim. Pass
  JSON configs as files: inline JSON on a Windows command line is fragile.
- **Process lifetime.** The CLI starts the MCP bridge and shell commands as
  children. The core puts the CLI in a job object (a process group on Unix), so
  killing the session kills the whole tree.

## 2. stream-json output (stdout, one JSON object per line)

| `type` / `subtype` | Use |
|---|---|
| `system/init` | **Sent once per turn**, not once per process. It is sent again when a background task finishes and the CLI starts a turn on its own. Fields: `session_id`, `model`, `tools`, `mcp_servers:[{name,status,source}]` (status `connected` for the bridge), `permissionMode`, `cwd`, `claude_code_version`. Maps to `backend_init`. |
| `assistant` | `message.content[]` contains `text`, `thinking` and `tool_use{id,name,input}`. `parent_tool_use_id` is set for subagent output. |
| `user` | Contains `tool_result{tool_use_id,content,is_error}` (content is a string or an array of text items). `tool_result_meta[] {id, permission_decision{decision,source}}` says how the CLI decided, for example `accept/config`. An interrupt appears as the text `[Request interrupted by user]` or `[Request interrupted by user for tool use]`. |
| `result` | Ends a turn. Fields: `subtype` (`success`, `error_during_execution`), `is_error`, `result` (final text), `stop_reason`, `terminal_reason` (`completed`, `aborted_streaming`, `aborted_tools`, `api_error`), `num_turns`, `usage`, `modelUsage`, `permission_denials[]`, `total_cost_usd`. |
| `rate_limit_event` | `rate_limit_info{status,resetsAt (unix s),rateLimitType,unifiedWindows{five_hour{utilization,resetsAt},…}}`. Only status changes are recorded. |
| `system/task_started`, `task_progress`, `task_updated`, `task_notification`, `background_tasks_changed` | Subagents and background tasks. `is_backgrounded` tasks outlive the turn that started them. |
| `system/thinking_tokens`, `system/commands_changed` | Ignored. |
| `control_request` (from the CLI) | Unexpected in this setup: the CLI has no SDK hooks configured. The adapter refuses it with a `control_response` of subtype `error` instead of hanging. |
| `control_response` | The answer to our `interrupt`: `{"response":{"subtype":"success","request_id":"req_1","response":{"still_queued":[]}}}`. |

**Cost.** `total_cost_usd` is **cumulative for the process**, so the cost of a turn is
the difference from the previous `result`. A new process (after a resume) starts again
from 0. In some runs an interrupted turn reported 0. The parser treats a decrease as
"no cost" and does not count it. In the e2e runs, interrupted turns reported their
real share (about $0.004).

The e2e cost was below $0.01 per test, about $0.03 for the first four. The three
gateway tests of 2026-11-17 cost $0.0076, $0.0088 and $0.0058 (§5).

## 3. Interrupt

Send on stdin:

```json
{"type":"control_request","request_id":"req_N","request":{"subtype":"interrupt"}}
```

The CLI answers with a `control_response` of subtype `success`, then a `result` for the
aborted turn. The process stays alive, and the next user message starts a normal
turn in the same conversation. All of this was checked by e2e runs:

| Interrupted while… | Observed |
|---|---|
| a tool was running (`sleep 45` in Bash) | The turn ended about 35 ms after `session.interrupt`, with `terminal_reason:"aborted_streaming"`. The shell command was killed. |
| a permission prompt was pending | `terminal_reason:"aborted_tools"`, `subtype:"error_during_execution"`. The pending tool is listed in `permission_denials`, so `turn_ended.denials` is 1. The CLI sends `notifications/cancelled` to the bridge (§4), and the request ends `cancelled`. Nothing was written. |

In both cases the next message (`Reply with OK`) completed normally.

## 4. Permission prompts via MCP (`driver-core mcp-bridge`)

**MCP config** (`mcp.json`):

```json
{"mcpServers":{"driver":{"type":"stdio","command":"<driver-core.exe>",
  "args":["mcp-bridge","--session","<sid>","--socket","<socket>"],"timeout":86400000}}}
```

`timeout` (ms) is a per-server wall-clock limit for one call. It overrides
`MCP_TOOL_TIMEOUT`, and values below 1000 are ignored. According to strings in the CLI
binary, progress notifications do **not** extend it, so it is set to a day. The bridge
also sends `notifications/progress` every 5 minutes while the user decides. Whether
progress resets any other timer has not been verified.

**Handshake** (client → bridge): `server/discover` (a probe; the bridge answers `{}`) → `initialize` (protocol `"2025-11-25"`, which the bridge echoes)
→ `notifications/initialized` → `tools/list`. The bridge lists two tools:
`permission_prompt` and the gateway `driver` (§4a). Its `initialize` result carries a
one-line `instructions` text that says `permission_prompt` is internal and points to
the `driver` tool.

**`tools/call`**: `params.arguments = {tool_name, input, tool_use_id}`, plus
`params._meta = {"claudecode/toolUseId": …, progressToken: …}`.

The result's first text content must be JSON:

- `{"behavior":"allow","updatedInput":{…}}`: the CLI runs the tool with
  `updatedInput`. The bridge sends the original input unless the user edited it.
- `{"behavior":"deny","message":"…"}`: the model sees the message as the tool error.
  In the e2e run the turn then completed normally.

**Cancellation.** On interrupt the CLI sends
`notifications/cancelled {requestId, reason:"AbortError: remote-cancel"}`. The bridge
passes this to the core (`bridge.cancel`) and never answers the call.

**When the prompt tool is called.** It is called only for tool uses that the CLI's own
permission logic would *ask* about. Auto-allowed tool uses never reach the core:

- In `default` mode, `Read`/`Glob`/`Grep` inside the cwd and read-only git commands
  are auto-allowed.
- In `acceptEdits` mode, `Write`/`Edit` inside the cwd are also accepted.
- Some harmless shell commands are auto-allowed too. In the e2e run, `sleep 45` under
  `acceptEdits` ran without a prompt.
- The user's own Claude Code allow rules (`~/.claude/settings.json`, project
  settings) are **added** to ours. The core cannot narrow them, so an allow rule
  there bypasses the working agreement. This is listed as a known gap.

**Rule flags.**

- `--settings` with `permissions.ask` **overrides** `acceptEdits` for the listed tools.
  The Pair preset uses this to have every edit prompted while the baseline stays
  `default`.
- `--disallowedTools` with **relative** path patterns works.
- **Absolute** path patterns work only in the `//` form, with the drive as the first
  path segment: `Read(//c/Users/x/AppData/Local/agentic-driver/core.token)`. Forms
  like `C:/…` had no effect on Windows. Verified with haiku on 2026-11-16:
  - a `Read(//c/…/dir/**)` deny blocked `Read`, even with `--allowedTools Read`;
  - the same deny also blocked `Grep` on that directory;
  - an `Edit(//c/…/dir/**)` deny blocked `Write`.

  The core adds such rules for the protected app-data paths when it builds a
  session's command line. See `agreement::claude_appdata_denies` and RPC.md §1,
  Caller roles. It still enforces every protected path itself when the prompt
  reaches it, and edit tools outside the workspace always ask.
- `Bash(*text*)` in `--disallowedTools` refused `cat secret.txt` for
  `Bash(*secret.txt*)`, even with `--allowedTools Bash`. The core uses this to refuse
  shell commands that mention `core.token`.
- The MCP config sets `mcpServers.driver.env.DRIVER_BRIDGE_SECRET`. The CLI passes
  it to the bridge process, and the bridge authenticates with it (RPC.md §1).
  `mcp.json` is written user-only.

**Agent-run shell commands bypass file rules.** Writes done by Bash cannot be
attributed to paths before they run. The core sees the command text only.

## 4a. The `driver` gateway tool

The bridge's second tool, `driver`, is the only Agentic Driver tool the model works
with. Its schema is `{verb: find|describe|call, query?, tool?, arguments?}`; the bridge
forwards each verb to the core (`bridge.gateway.*`, RPC.md "Gateway"). Observed with
CLI 2.1.302 and haiku on 2026-11-17:

- **Naming.** The CLI exposes it as `mcp__driver__driver`, and that is the only
  `mcp__driver__*` entry in `system/init.tools`: the CLI leaves the tool named by
  `--permission-prompt-tool` out of the model's tool list, although the bridge
  serves both in `tools/list`. The model called `mcp__driver__driver` as asked.
- **Standing cost**, estimated at four characters per token, as served by the bridge:

  | Item | Bytes | ~Tokens |
  |---|---|---|
  | `driver` tool definition | 443 | 111 |
  | `permission_prompt` definition (served; not in the model's list, see above) | 371 | 93 |
  | server `instructions` | 111 | 28 |

  Every tool behind the gateway adds nothing until the agent asks. Measured on
  demand: `find "board"` returned about 159 tokens, an empty `find` (every tool of a
  work session) about 199, the `plugin.scaffold` result about 123 and a call of the
  scaffolded `plugin.hello.time` about 23.
- **Other tools in the session.** With `inherit_user_mcp` on (the default), the
  user's own MCP servers start too: the e2e session listed **348** tools in all on
  this machine, so the user's servers, not the driver, dominate the standing context.
  `inherit_user_mcp = false` (`--strict-mcp-config`) leaves the CLI's built-in tools
  plus the two bridge tools.
- **Permissions.** The compiled agreement puts `mcp__driver__driver` in
  `--allowedTools`, so the CLI never asks about the tool itself. The core checks each
  call inside it instead: the session's tool scope and preset, then agreement rules
  on `driver:<tool id>` (a deny refuses, an ask rule that names the tool raises a
  normal permission request). Rules on `driver:*` names never go to the CLI.
- **`tool_use_id`.** The CLI passes `_meta["claudecode/toolUseId"]` on `tools/call`;
  the bridge forwards it, so a gateway permission request links to the transcript's
  tool call.
- **Errors.** A refused or failing gateway call is an MCP result with `isError: true`
  and a sentence the model can act on ("There is no tool …. Use verb \"find\" to list
  the tools.", "… is not available in advisor sessions.", "Denied by the project's
  working agreement: …"). No e2e run has hit one of these yet, so how the model
  recovers from them is not observed.
- **Reverse mode.** For `session.start {cards: "create"}`, the core puts one sentence
  (about 60 tokens) before the prompt in the first message: "Before you start, record
  the work as cards: call the `driver` tool with verb "call", tool "board.create" and
  arguments {title, description, acceptance}, once per distinct unit of work. Your
  first card becomes this session's card; then work on it." Haiku followed it: it
  created the card first, then wrote the file.

## 5. Verified by the real-CLI tests (2026-11-16, gateway tests 2026-11-17)

The three gateway tests (`claude_gateway_is_one_tool`,
`claude_plugin_scaffold_activate_call`, `claude_reverse_mode_creates_its_card`) were
added on 2026-11-17 and each ran once, solo, with haiku; all three passed. The
original five ran four times:

| Run | Result |
|---|---|
| 1 | 4/4 passed |
| 2 | 3/4. `claude_permission_round_trip` failed once and the panic was not captured. Three solo reruns passed. |
| 3 | 4/4 passed (about 60 s), after a change to the test |
| 4 (caller roles, CLI 2.1.302) | `claude_interrupt_and_continue` failed 2 of 6 times. The CLI now refuses a standalone `sleep 45` at once ("Blocked: standalone sleep"), so the turn could end before the interrupt. The test now runs an allowed `ping` instead (3 of 3 solo runs passed). After that, all 5 tests passed (about 90 s). |

The change to the test: it now answers any extra request during each step. Without
this, when haiku retries a denied write another way, the test would wait forever.

Model output varies, so these tests check outcomes, not exact tool sequences.

| Test | Covers |
|---|---|
| `claude_permission_round_trip` | Pair session in the checkout. A Write prompt reaches the core through the bridge, with a diff preview and an inbox item. Allow writes the file. The next turn's Write is denied with a message, nothing is written, and both turns complete. `backend_init` shows the `driver` MCP server `connected` and a haiku model. Cost is above 0. |
| `claude_interrupt_pending_permission` | Interrupt during a pending prompt. The request becomes `cancelled`, a `permission_cancelled` event is recorded, and the inbox item is gone. The turn is `interrupted` (`aborted_tools`). No file is written. |
| `claude_interrupt_and_continue` | Interrupt during a running Bash `ping` of about 45 s, allowed by an agreement rule (`Bash(ping:*)`). The turn ended interrupted in under 20 s (35–45 ms observed), and the same session then answers the next message. `session.stop` without changes removes the worktree. |
| `claude_cannot_read_the_token` | The caller token never appears in the transcript, and every attempt to read it is refused. A `cat <data>/core.token` is refused by the CLI itself (`permission: reject/config`, from `Bash(*core.token*)`). Haiku declined to even call Read on the token, because the agreement summary in its system prompt names the rule. So the CLI's `Read(//c/…)` deny was only checked by hand, against the CLI directly (§4). |
| `claude_gateway_is_one_tool` | *(2026-11-17, $0.0076)* Advisor session. `system/init.tools` (348 entries with the user's MCP servers) lists `mcp__driver__driver` as the only Agentic Driver tool; the model calls `mcp__driver__driver` with `find "board"`, and a `tool_usage` event with `op:"find"` is recorded. |
| `claude_plugin_scaffold_activate_call` | *(2026-11-17, $0.0088)* Pair session. The model calls `plugin.scaffold {name:"hello"}` through the gateway; `.driver/plugins/hello/plugin.toml` appears, the watcher reports the plugin `pending`, the test activates it with its fingerprint, and it becomes `active`. In the next turn the model finds and calls `plugin.hello.time`: a `tool_usage` with `op:"call"`, `source:"plugin:hello"`, `is_error:false`. |
| `claude_reverse_mode_creates_its_card` | *(2026-11-17, $0.0058)* Implementer started with `cards:"create"` and no card. The model creates a card through `board.create`, writes `greeting.txt`, and the changeset is queued under that card. The card is `author:"agent"`, lists the session, is the session's `card_id`, and moves to Review; the diff holds only `greeting.txt`. |
| `claude_implementer_review_and_resume` | Card → implementer in a worktree. Write is accepted without a prompt. A changeset is queued (revision 1) and the card moves to Review. After a core restart, `session.send` resumes with `--resume`: the model remembers, and `backend_session_id` is unchanged. Approve merges into `main`, the card is Done, and the worktree and branch are removed. |
