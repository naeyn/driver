# Agentic Driver guide

The full reference: running Driver, where its files live, the daily workflow, keyboard
shortcuts and known limitations. The overview and quick start are in the
[README](../README.md); the spec is in [spec.md](spec.md), the design in
[ARCHITECTURE.md](ARCHITECTURE.md), and the core's protocol in [RPC.md](RPC.md).

## Run

```powershell
.\run.ps1                 # build, copy to dist\, start the shell
.\run.ps1 -NoBuild        # start the shell from dist\ as it is
.\run.ps1 -Shortcuts      # also add Desktop / Start Menu shortcuts (start, and stop)
.\run.ps1 -Stop           # close the windows and stop the core
```

The shell looks for `driver-core.exe` next to itself (then `DRIVER_CORE`, then
`target-core`). If no core is listening, it starts one. Closing the window leaves the core
running, so sessions keep going. To stop everything, use the power button at the bottom of the
sidebar (or Ctrl+Shift+Q, or "Quit Driver" in the palette). Running sessions are detached and
can be resumed after the next start. When you rebuild while a core is running, `run.ps1` renames
the in-use binary to `*.old`. The old core keeps running until you stop it.

To run an isolated instance (its own core, data and sessions), for example to try something
on a throwaway repo:

```powershell
.\run.ps1 -Socket driver-test -DataDir $env:TEMP\driver-test
dist\driver-shell.exe --socket driver-test --data-dir $env:TEMP\driver-test
dist\driverctl.exe --socket driver-test --data-dir $env:TEMP\driver-test call session.list "{}"
```

`driver-shell --help` lists the everyday options, including `--theme` and `--mock` (a
built-in fake core for UI work).

On the first start there is no project yet: the welcome view offers to open a folder. If the
folder is not a git repository, it offers "Initialize git here" (`git init`), and then shows
the empty board. Until the repository has a first commit, the board notes that Implementer
sessions need one. Advisor and Pair sessions work without a commit.

The shell restarts the core if it goes away, then reconnects and catches up. The window
remembers its size, position and last view in `<data dir>\shell-ui.json`.

### Probes for development

| What | How |
|---|---|
| A very long transcript (mock) | `driver-shell --mock --long-transcript 30000 --view session:<id> --scroll-test` prints load and frame timings |
| Diff scrolling | `--scroll-test` on `--view review:<id>` |
| Window size | `--size 1000x800` |
| Reconnect and resync | Set `DRIVER_SHELL_DEBUG=1`. The command palette then has "Debug: drop the core connection". It drops the connection while the core stays up. |

## Where things live

| What | Where |
|---|---|
| App data | `%LOCALAPPDATA%\agentic-driver` (or `DRIVER_DATA_DIR`, or `--data-dir`) |
| Core log | `<data dir>\logs\core.log`; set `DRIVER_LOG=debug` for more, rotated at 10 MB |
| Core stderr (core started by the shell) | `%TEMP%\agentic-driver\core-<time>.log` |
| Event log and state | `<data dir>\projects\<project-id>\events.db` (SQLite) |
| Working agreement | `<data dir>\projects\<project-id>\agreement.toml` |
| Per-session backend files | `<data dir>\projects\<project-id>\sessions\<session-id>\`, removed when the session finishes |
| Implementer worktrees | `<data dir>\wt\<project-id>\<short id>`, branch `driver/<session-id>` |
| Board and project settings | `.driver\` in your repository (`project.toml`, `board\*.md`); meant to be committed by you, see Settings |
| Project manager instructions | `.driver\manager.md` in your repository, see Project manager |
| Window size, position and last view | `<data dir>\shell-ui.json` |
| Project plugins | `.driver\plugins\<name>\` in your repository (`plugin.toml` + code), see [docs/plugins.md](plugins.md) |
| Plugin approvals | `<data dir>\projects\<project-id>\plugin-approvals.toml` (written by the core, never by an agent) |
| Plugin server logs | `<data dir>\projects\<project-id>\plugin-logs\<name>.log` |
| Removed plugins | `<data dir>\projects\<project-id>\removed-plugins\` (moved there by Remove, not cleaned up) |
| Plugin library (yours, across projects) | `<data dir>\library\plugins\<name>\`, index in `<data dir>\library\index.json` |
| Large tool results | `<data dir>\projects\<project-id>\spill\<short id>\`, removed with the session |
| Discarded work | `refs/driver/discarded/...` in your repository |
| Pair snapshots | `refs/driver/snapshots/...` in your repository |
| Socket | named pipe `\\.\pipe\agentic-driver-core-<user>` (or `DRIVER_SOCKET`, or `--socket`) |

## Daily workflow

1. Open your repository (Ctrl+Alt+O). It becomes a project with a board.
2. Press N on the board to write a card: a title and what you want done.
3. Press S to start a session on it, and you land in the session's view. Pick the preset:
   - Implementer: works in its own worktree.
   - Advisor: answers questions and cannot edit.
   - Reviewer: reviews your uncommitted changes and cannot edit.
   - Pair: edits your checkout, asking first.

   Model and effort (how hard the agent thinks; "Default" lets Claude Code decide) are
   picked there too, and can be changed later in the session header: a change applies from
   the next message, and an idle agent restarts with it, keeping the conversation.

   When the card has acceptance notes, the form offers "Keep working until the acceptance
   notes are met": after the first turn Driver gives them to Claude Code as its goal
   (`/goal`), and the agent goes on until they hold. The goal shows under the session
   header with Claude Code's status, and stays when you stop the session. `/goal` typed in
   the composer updates the row the same way; `/goal clear` removes it.

   When an Advisor, Reviewer or Pair session finishes and no other session is working on the
   card, the card goes back to Ready.
4. Watch the session, or leave it. The window title (taskbar, Alt+Tab) says what the sessions need: "Needs approval", "Needs input", "Working (2)". The eye button in the session header sets how much of the work the transcript shows: Show all, Hide successful tool calls, Hide all tool calls (and thinking), or Focus (your messages and the agent's answer at the end of each turn). Folded runs become one line such as "Ran cargo test ×3, edited 4 files"; click it to open them. Calls still running (a permission or question waits on them) and failed calls always show. The choice is remembered for all sessions. Permission requests show inline and in the Inbox:
   - A allows once.
   - Shift+A allows for the rest of the session.
   - D denies; whatever is in the message field goes to the agent with the answer.

   When the agent asks you something (Claude Code's AskUserQuestion) or presents a plan
   for approval, the session shows "Needs answer" and a form, inline and in the Inbox.
   Unlike a permission, no rule or classifier answers it; it waits for you. Number keys
   pick an option, Enter sends, Esc skips (the agent is told you declined to answer). The
   number after the last option moves to the free-text field ("Other"), where you can
   write your own answer. A plan has Approve and Keep planning; text you type there goes
   to the agent as feedback, and the agent keeps planning. A question still open when you interrupt or stop the session, or when the
   core stops, is withdrawn, and the agent is told so.
5. When an Implementer's turn ends, its changes land in the Review queue as a changeset, and the card moves to Review. The agent's work is committed as "<card title> (agent work, session <short id>)".
6. Read the diff file by file (Alt+Up/Down) and hunk by hunk (Alt+J/K).

    "Write guide" in a review has the agent write a guided tour through the change: stops in reading order, each with a summary, what needs your judgement (risk, contract, tradeoff, product, accessibility), the lines it is about and notes on single lines, then open questions; mechanical changes come last. Click a stop's file or note to jump there in the diff; the stop's lines are marked in the gutter. When the changeset changes the guide says it is out of date and offers "Rewrite guide". Add `review_guide_instructions` to `.driver/project.toml` to tell it what your reviewers care about.

7. To fix a line yourself, edit it in place; it is recorded as your commit.
8. Comment on a hunk (Alt+C) and Request changes (Ctrl+Enter). The same session picks the comments up, and the next revision replaces the diff. Each comment reaches the agent as `path:line`, with the quoted line.
9. Approve & merge (Ctrl+Shift+Enter) squashes the changeset onto the target branch. The card goes to Done, and the worktree, branch and agent process are removed. The squash commit message is filled in with the card title and a summary of its description; you can edit it before merging.
10. Discard (Ctrl+Shift+Backspace) throws a changeset away, and the card goes back to Ready. Its commits stay reachable under `refs/driver/discarded`.

    To tear down what an Implementer started (containers, dev servers) when its work is settled, set `settle_command` in `.driver/project.toml`, e.g. `settle_command = "docker compose down"`. It runs in the worktree when the changeset merges or the card goes to Done (by Stop or Discard), before the worktree is removed, one at a time across all projects, and is recorded on the session as a task (`worktree-settle`). `stop_on_settle = true` also stops processes Driver started (an agent's dev server, for example) that still run from the worktree; programs you opened yourself, such as an editor on the worktree, are left alone. A failing hook is recorded and changes nothing else.
11. To work by hand in an Implementer's or Pair's workspace, Take over (Ctrl+Shift+O). It opens a terminal there. Advisor and Reviewer sessions have no Take over. Hand back (Ctrl+Shift+H) tells the agent what you changed. In an Implementer's worktree, your edits are committed separately from the agent's work, under your own git identity, as "Manual edits during take over". A Pair works in your checkout, where nothing is committed for you.
12. If a turn was cut off, for example because the core stopped in the middle of it, the session shows Interrupted. Resume continues the work: without a note, the core tells the agent to continue where it left off.

    When Claude Code's usage limit stops a turn, the session shows when the limit resets, with "Resume at reset" and "Snooze until reset". Resume sends a short continue message about 90 seconds after the reset; Snooze sends nothing and puts a notice in the Inbox then. Either survives a restart of Driver. Nothing is sent when you have written to the session in the meantime, or when it is stopped, finished, working, or waiting for a permission or an answer. Settings has a per-project default ("Usage limit": only offer it, resume, or snooze).

    To see how close you are to a limit, open Usage in the sidebar: "Plan limits" shows a bar per window (the current session, the week, a model's week) with the share used and when it resets. Driver asks the installed Claude Code for these numbers (it makes no model call) and keeps the answer for five minutes; the small refresh button next to the heading asks again. With an API key or another provider there are no plan limits, and the section says so.

    Driver keeps a checkpoint of an Implementer's worktree after every turn. "Edit from here" on one of your messages (while the agent is idle) puts the files back to how they were before that message, rewinds the agent's conversation to the same point, and puts the message into the composer to change and send again. On the first message only the files go back. Pair and Advisor sessions work in your checkout and have no checkpoints.

    To show the agent an image, paste it into the message field (Ctrl+V; a screenshot or a copied image file) or drop image files on the composer. It appears as a thumbnail above the field, with a button to remove it, and goes with the next message (a message may be only images). PNG, JPEG, GIF and WebP are taken, up to 8 per message and 5 MB each; a pasted bitmap is sent as PNG. Images in the transcript, yours and those a tool returned (for example a Read of a PNG), show as thumbnails; a click opens one full size in your image viewer. When the agent writes or edits an `.html` file, "Open preview" on that tool call opens the page in your default browser, as a plain file without any access to Driver.
13. Two sessions on the same file can both queue. After one merges, the other shows "needs update" with the conflicting files. "Resolve in session" (Ctrl+Shift+R; in the review, the review queue row, the inbox notice and the dialog of a refused merge) sends it back to its session with a prepared message: the target branch, the conflicting files, and the steps (merge the target branch, resolve keeping both sides' intent, run the checks, end the turn). It restarts the session's process if needed and opens the session; the changeset shows "Resolving…" until the new revision lands in review. Inside its own worktree, the Implementer may run the git commands this needs without asking: status, diff, log, add, commit, merge, rebase and checkout. Push, pull, fetch and remote commands still ask. The command palette's "Working agreement" shows the rules in effect.

### Quick chat

For small jobs in your checkout (git, builds, devops, a question about the code), a
session with a card is too much. Ctrl+J opens the quick chat drawer from any view (also
in the sidebar and the command palette): Claude Code running in your checkout, with no
card, worktree, branch, changeset or review.

- Type and press Enter; Shift+Enter starts a new line. The reply streams in. Tool calls
  show as one line each (the command and its exit status); click one to see its output.
  Images can be pasted or dropped as in a session.
- It asks before it runs or edits anything, like a Pair session (your rules and the
  classifier setting apply). The prompt shows in the drawer (Alt+A allow, Alt+S allow for
  this chat, Alt+D deny) and in the Inbox as "Quick chat: …". Questions and plans from the
  agent wait for you there too.
- The header has the project, the checkout's path and branch, model and effort for the
  next message, and the chat's cost so far.
- Esc closes the drawer; while the agent works, Esc or Ctrl+C interrupts it. Ctrl+J closes
  the drawer when it has the keyboard, and moves the keyboard into it when it is open but
  you are working elsewhere.
- "New chat" (Alt+N) puts the current chat away and starts fresh with your next message.
  History lists earlier chats, newest first, by their first message; opening one continues
  it where it stopped.
- One chat is active per project. It survives restarts, and it is not in Sessions, on the
  board or in the review queue. It does not block a Pair session on the checkout. Audits
  see what happened in quick chats, but the "every 10 sessions" hint does not count them.
- The drawer docks at the bottom or on the right (the button next to close), and its
  size can be dragged.

### Settings

Settings (Ctrl+,) has the defaults for Start session (backend, model, effort, preset) and these
per-project switches:

- **Keep .driver/ out of this repo's commits (local exclude).** `.driver\` holds the board and project settings. It is meant to be committed with your code, so the board travels with the repository. With this switch on, it is listed in `.git\info\exclude` instead, which applies only on this machine.
- **Also start your global Claude Code MCP servers** (on by default). Sessions then have the MCP servers from your user-level Claude Code config. Turned off, sessions start with `--strict-mcp-config`, which means faster starts and less context used, but no global MCP servers.
- **Keep the computer awake** (on by default). Windows does not go to sleep while one of the project's sessions runs, has background tasks, or waits to resume at a usage-limit reset, nor for two minutes after. The screen can still turn off.
- **Let Claude Code's classifier decide instead of asking** (off by default). Pair and Implementer sessions then run Claude Code in auto mode: a tool call that no rule allows or denies is judged by Claude Code's classifier instead of showing up in the Inbox. Deny rules still apply and review is unchanged; edits still follow the working agreement (an Implementer's edits in its worktree are allowed, a Pair's are asked). Start session has a checkbox to change it for one session, and the session header shows "Classifier" while it is on. A call the classifier refuses shows in the transcript as "Blocked by Claude Code's classifier: …". Advisor, Reviewer, audit and init sessions never use it. It needs a Claude Code version with auto mode; an older one fails the start with a message that says so.

### Agent tools, plugins and panels

- **One tool for the agent.** Besides its own permission hook, a session's agent gets one
  extra tool, `driver`, with the verbs `find`, `describe` and `call`. Behind it are the board
  tools (list, get, create, update, move, focus), `plugin.scaffold`, `plugin.list`,
  `plugin.status`, `session.info`, and the tools of your active plugins. The agent can
  create, edit and move the cards it authored, but never set a card Done. The working
  agreement can deny a tool, or have it ask, with rules on `driver:<tool>` names. Results
  above the project setting `max_tool_result_tokens` (default 10000) are written to a file,
  and the agent gets a preview and the path.
- **Sessions that write their own cards.** A session started from a prompt with
  `cards: "create"` first records its work as cards through the board tool; the first one
  becomes the session's card. If it creates none in its first turn, the core creates one
  from the prompt. An Implementer still produces one changeset, which belongs to its
  focused card; other cards it creates wait in Ready.
- **Plugins.** A plugin is a small stdio MCP server in `.driver\plugins\<name>\` with a
  `plugin.toml`. The agent can scaffold one (Node or Python, no dependencies). A new
  plugin, or one whose declared capabilities changed, waits as Pending with a request in
  the Inbox until you activate it; only you can activate, disable or remove a plugin. Code
  edits to an active plugin restart it without asking again. Plugins you like can be kept
  in your library and added to other projects.
- **Panels.** A plugin can ship `ui://` HTML panels. The core serves them to the shell with
  a content security policy built from what you approved. A panel can call its plugin's
  tools and draft a message for you, but never sends anything to an agent on its own.
- **Text nobody vouched for is framed.** When an agent reads text that another agent or
  program wrote (the body of a card an agent created, the card titles listed in a
  prompt-first session, an imported Claude Code transcript, a file line quoted in your
  review comments), it gets it between tags with a random id and a note that it is data,
  not instructions. Invisible characters (zero-width, bidi controls, Unicode tag
  characters) are removed, and a word joiner (U+2060) goes before a `/` or `@` at the
  start of a line, outside fenced code blocks. A panel's draft gets the same clean-up before it reaches the message
  field.

The details are in [docs/plugins.md](plugins.md) and the RPC sections of
[docs/RPC.md](RPC.md).

### Prompt-first sessions, import and skills

- **New session from a prompt.** "New session" (command palette) starts a session from a
  prompt alone. The agent writes the card or cards the work needs; the first becomes the
  session's card.
- **Import from Claude Code.** The Import view reads this project's Claude Code history
  under `~\.claude\projects` (read-only). The preview costs nothing and lets you leave
  sessions out. A read-only session then suggests cards, skills and plugins, each with the
  lines of history it is based on, and secrets redacted. Nothing is created until you tick
  what you want and confirm. Work that looks finished is listed separately. A plugin
  suggestion becomes a "Build plugin …" card. A later run only offers new history.
- **Skills.** The Skills view lists the project's skills (`.driver\skills\<name>\SKILL.md`)
  and those in your library, with their context cost, how often sessions used them, and
  whether the library copy is older or newer. You can add, edit, promote and remove skills;
  agents can only propose changes. A work session that finds a skill, guideline, check or
  the manual guide lacking proposes the change with the driver tool's
  `instructions.propose`; it lands in your inbox and nothing changes until you accept it.

### Audit loop

- **Checks.** Scripts in `.driver\checks\` run when a changeset enters review and on each
  new revision. Results show at the top of the review. A failing check asks before a
  merge; it does not block it. Checks always run from your checkout's copy, so an agent
  cannot change the checks that judge its own work.
- **Hints.** Every 10 finished sessions (a setting) the core looks for patterns: your
  corrections, repeated commands and instructions, unused skills, references to files that
  no longer exist, recurring failures. What it finds arrives as a hint in the Inbox.
- **Audits.** An audit ("Run an audit…", or from a hint) is a read-only session over the
  event log. It can also read a reference repository and derive rules from it, citing its
  files. It pauses at 150,000 tokens (a setting) and asks whether to continue.
- **Proposals.** Skills, guidelines, checks, the manual guide (`.driver\manual.md`) and the
  working agreement change only through proposals, each with evidence and context cost.
  You accept (optionally after editing), or reject with a reason. Accepted guidelines are
  rendered into a marked block in `CLAUDE.md`. Accepted changes are written to your
  checkout uncommitted.

### Project manager

The project manager is an autopilot for the board. It is an Advisor session in your
checkout, with no card of its own. It starts sessions on ready cards, follows them, and
reports to you. It changes no files. It never reviews, merges or discards: every
session's work still comes to your review queue. Permission requests and questions from
its sessions come to you.

- **Start and stop.** Press "Start manager" in the board's header. The header then shows
  its state with Open, Stop and a link to its reports ("Needs you" when a report asks
  you to act). Stopping the manager leaves the sessions it started running. A manager
  you start later picks them up.
- **Reports.** "Project manager" in the sidebar lists its reports, newest first. A
  report that needs you opens by itself and is also in the Inbox.
- **How it works.** Driver tells it when one of its sessions queues work, fails, waits
  for you, or is merged or discarded. It also hears when a card becomes ready, and when
  a card going done lets other ready cards start. In between it sleeps, which costs
  nothing.
- **Settings** (Settings → Project manager, stored as `[manager]` in
  `.driver\project.toml`):
  - Starting sessions: it starts them itself, asks you first (default), or only watches
    and reports. When it asks, the request comes to the Inbox like a permission
    request. "Allow for session" lets it start without asking until you stop it. A denial with a message tells it why, and it does not ask again for that
    card.
  - Sessions at once (default 2). Work in review does not count.
  - Cards it may start: every ready card, only cards an agent wrote, or only cards you
    wrote, optionally only those whose title contains a text such as `[auto]`.
  - Cards it writes go to the backlog (default; it cannot move them to Ready) or to
    Ready.
  - Usage budget: it starts nothing while a plan limit is at or above this share
    (default 80%).
  - Look again every N minutes while idle (default off).
  - Its own model and effort, and those of the sessions it starts on cards that set
    none.
- **Instructions.** Write what it should prefer, when to report and what never to touch
  in the Project manager view; they are saved to `.driver\manager.md` and come before
  its defaults. Only you can change that file. The manager can propose new skills,
  guidelines or checks from what it sees its sessions do; they come to you as
  proposals.

## Keyboard shortcuts

| Where | Keys |
|---|---|
| Anywhere | Ctrl+Shift+P command palette, Ctrl+1/2/3/4 Board/Sessions/Review queue/Inbox, Ctrl+, settings, Ctrl+Alt+O open project, Ctrl+` terminal, Ctrl+Shift+` new terminal tab, Ctrl+J quick chat, Tab / Shift+Tab next / previous control (also out of a message field, to reach the model and effort pickers; Down opens a picker) |
| Board | N new card, Enter or E edit, S start session, O open the card's session, arrows or H/J/K/L select, Alt+arrows or Shift+H/J/K/L move card, Delete delete |
| Lists (sessions, queue) | Up/Down or J/K select, Enter open, Ctrl+Shift+R resolve the selected changeset's conflicts in its session (queue) |
| Session | Ctrl+L focus the prompt, Ctrl+. interrupt, Ctrl+Shift+O take over, Ctrl+Shift+H hand back, Ctrl+E open in editor, Ctrl+Shift+] / [ expand / collapse all |
| Review | Alt+Down/Up next/previous file, Alt+J/K next/previous hunk, Alt+C comment on hunk, Alt+Z wrap long lines, Esc cancel edit, Ctrl+Enter request changes, Ctrl+Shift+Enter approve & merge, Ctrl+Shift+Backspace discard, Ctrl+Shift+R resolve in session (a changeset that needs an update) |
| Inbox | A allow, Shift+A allow for session, D deny, Up/Down or J/K select, Enter open, Ctrl+Shift+R resolve in session (needs-update notice) |
| Question (session view or Inbox) | 1–9 pick an option (the number after the last option: free text), Up/Down previous/next question, Enter send, Esc skip; in the free-text field Enter sends and Esc goes back to the options |
| Quick chat | Enter send, Shift+Enter new line, Esc close (interrupt while the agent works), Ctrl+C interrupt (with no text selected), Alt+A / Alt+S / Alt+D allow / allow for this chat / deny, Alt+N new chat, Ctrl+J close (or focus, when the keyboard is elsewhere) |
| Terminal | Ctrl+Shift+C / V copy / paste, Ctrl+Shift+W close tab, Ctrl+Tab / Ctrl+Shift+Tab switch tabs |

The terminal key is the key left of 1, so on a German layout it is Ctrl+Ö. The status bar
shows the right name for your layout. Ctrl+J is bound app-wide to the quick chat, so the
terminal is not expected to receive it (in a shell it is the same as Enter).

## Known limitations

**Platform and backend**
- Windows only so far: the M1 gate ran there, and the Linux and macOS paths are untested. Claude Code is the only backend.

**Context and cost**
- By default each session's `claude` also starts the MCP servers from your global Claude Code config. This makes starts slower and uses context. Turn it off per project in Settings.
- For a turn that is cut off (core killed, Stop), usage shows the tokens reported up to the cut, marked partial, but no cost. Claude Code reports cost only when a turn ends, so the cost totals leave such turns out.
- Claude Code keeps one transcript folder per worktree under `~\.claude\projects`. The app does not remove them. In plan mode it also writes plan files to `~\.claude\plans`.

**Questions**
- Several picks, or picks plus free text, reach the agent as one text joined with ", ".
- A form an MCP server asks for (MCP elicitation) is not shown yet; the server gets "cancelled". Only your own global MCP servers could ask for one.

**Classifier option**
- The classifier judges intent, not risk alone: in testing it ran risky commands the prompt asked for and refused only one taken from repository content (a `curl … | sh` in a setup file). It is a convenience, not a guard. Your deny rules are the guard.
- Shell commands are not matched against file rules. With the option on, a command that no rule covers is the classifier's call, including one that reads files outside the workspace. Commands that mention `.driver`, `agreement.toml` or `projects.toml` still go to the Inbox, but that check is a text match and can be dodged.
- Reads outside the workspace are allowed by auto mode; read deny rules (including the built-in ones for the app's data folder) still apply.
- Rule changes reach Claude Code when its process starts. A session started before a change keeps the old rules until it is resumed.
- If a rule in the working agreement cannot be written as a Claude Code rule (for example one with `{a,b}` or `[…]`), that session runs without the classifier and the transcript says why.
- Allow rules in your own Claude Code settings still apply, as they do without the option.

**Plugins**
- Plugins are not sandboxed: an active plugin runs with your user rights, with a minimal environment and inside a job object. Activate only code you have read.
- An active plugin restarts on code edits without a new approval; only a change to its declared capabilities needs one.
- Plugins are detected in your checkout only. A plugin an Implementer writes in its worktree is picked up once its changeset is merged.

**Audit loop and import**
- The audit token limit is checked when a turn ends, so one turn can overshoot it.
- Checks warn; they never block a merge.
- An import session stays idle after you apply its results; stop it from the session view.
- Accepted skills are copied into place; worktrees that already exist do not get them.
- Skills are edited in your editor or the terminal; there is no in-app SKILL.md editor.
- Web panels use WebView2, which adds about 370 MB of memory while a panel is open.

**Repository**
- Implementer sessions need at least one commit in the repository. A freshly initialized repository has to be committed to once by hand; the board says so.
- `.driver\` is left untracked until you commit it, unless the local-exclude switch is on.

**Window**
- The folder picker asks the OS for a dialog, which needs the window in the foreground.
- A remembered window position is used only while it is still on a connected display. Fullscreen is not restored.
- `driver-shell --help` lists only the everyday options. The development probes are described under Run.
