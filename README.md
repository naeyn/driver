<p align="center">
  <img src="docs/images/icon.png" width="112" alt="Agentic Driver icon">
</p>

<h1 align="center">Agentic Driver</h1>

<p align="center">
  <b>A desktop app that drives Claude Code sessions from a project board.</b><br>
  Implementers work in their own worktrees, and nothing reaches your branch until you approve it.
</p>

<p align="center">
  <img src="docs/images/hero.png" alt="The board, with a permission request, a diff under review and a session's Trails view in front of it">
</p>

Agentic Driver sits above coding agents. You write cards on a project's board, start Claude Code sessions on them, and stay in the loop:

- Implementers work in their own git worktree and branch.
- Advisors (read-only) and Pairs work in your checkout.
- Permission requests reach an inbox and the session view.
- Nothing an agent writes reaches your branch until you approve it in the review queue.
- Agents reach the board, plugins and session info through a single small tool (`driver`), so the tools behind it cost context only when used.

The core outlives the window: closing the shell leaves sessions running, and reopening it replays what happened in the meantime.

<sub>Windows 11 only so far. The screenshots show the built-in demo data (`driver-shell --mock`).</sub>

## The board

![The board: Backlog, Ready, In progress, Review and Done, with cards waiting for permission, failed or in review](docs/images/board.png)

Open a repository (Ctrl+Alt+O) and it becomes a project with a board. Press N to write a card, a title and what you want done, and S to start a session on it. Cards move with the work: to Review when an Implementer's changes are waiting for you, to Done when they are merged. The board lives in `.driver\` in your repository and is meant to be committed, so it travels with the code.

## Sessions

![A session header with model, effort and Take over, and a permission request for a cargo test run](docs/images/session.png)

Pick a preset when you start a session:

- Implementer: works in its own worktree.
- Advisor: answers questions and cannot edit.
- Reviewer: reviews your uncommitted changes and cannot edit.
- Pair: edits your checkout, asking first.

Model and effort are picked there too, and can be changed later in the session header. Permission requests show inline and in the Inbox: A allows once, Shift+A allows for the rest of the session, D denies, and whatever is in the message field goes to the agent with the answer. To work by hand in an Implementer's or Pair's workspace, Take over (Ctrl+Shift+O) opens a terminal there; Hand back tells the agent what you changed.

## Trails

![Trails: the session's calls on a field of files and stations, a pace timeline, and the live log](docs/images/trails.png)

Trails shows a session as a field. Every call moves a cursor to the file it reads or edits, or to a station on the rim (search, shell, checks, tools, agents), leaving a fading trail. The strip above says how the session is going (flowing, exploring, drifting, looping, waiting on you), the timeline below shows its pace and replays it, and the log on the right follows what the agent says. Click a place to zoom in on its calls, or a call to open its input and output in place.

## Inbox

![The Inbox: permission requests with a change preview, plugins and an MCP server waiting for approval, a failed session and proposals](docs/images/inbox.png)

Everything that waits on you is in one list: permission requests with a preview of the change (nothing is written until you allow it), questions and plans from the agent, plugins and MCP servers waiting for approval, failed sessions, and proposals. The window title says it too, in the taskbar and Alt+Tab: "Needs approval", "Needs input", "Working (2)".

## Review

![A changeset in review: project checks passed, the changed files, and the diff with comment buttons](docs/images/review.png)

When an Implementer's turn ends, its changes land in the review queue as a changeset. Read the diff file by file (Alt+Up/Down) and hunk by hunk (Alt+J/K). Fix a line in place, and it is recorded as your commit; or comment on a hunk (Alt+C) and request changes (Ctrl+Enter), and the same session picks the comments up and the next revision replaces the diff. Approve & merge (Ctrl+Shift+Enter) squashes the changeset onto the target branch and removes the worktree, branch and agent process. Discard keeps the commits reachable under `refs/driver/discarded`.

Project checks, scripts in `.driver\checks\`, run on every revision and show at the top; a failing check asks before a merge but never blocks it. "Write guide" has the agent write a guided tour through the change, stop by stop in reading order.

![The review queue: three changesets with their size, checks and merge state, one needing an update](docs/images/queue.png)

Two sessions on the same files can both queue. After one merges, the other shows "Needs update", and "Resolve in session" (Ctrl+Shift+R) sends it back to its session with the conflicting files and the steps to resolve them.

## Plans

![A plan as a graph of five steps, with the selected step's title, notes, model, effort and what it waits on in the side panel](docs/images/plan.png)

A card can be split into steps, cards whose parent is that card. Its plan shows them as a graph, laid out left to right by what each step waits on. Drag a step's dot onto another step to make that one wait on it, edit a step in the side panel (including the model and effort a session on it uses), start one step, or start every step that waits on nothing at once with "Start unblocked". On the board, the parent shows its progress ("1/5 done"), and "Fold steps" folds the steps into it.

<p align="center">
  <img src="docs/images/plan-refused.png" width="620" alt="A refused link in red: the step already waits on the other one, so the link would make a cycle">
</p>

A link that would make a cycle is refused, and the arrow stays red with the reason.

## Usage

![Usage: plan limit bars with reset times, sessions, tokens and cost, where context went, and the top tools](docs/images/usage.png)

Usage shows how close you are to Claude Code's plan limits (a bar per window, with the share used and when it resets), what the sessions used and cost, where their context went, and which tools used the most tokens. When a usage limit stops a turn, the session offers "Resume at reset" and "Snooze until reset".

## Light and dark

![A plan in the dark theme behind the board in the light theme](docs/images/themes.png)

Driver follows the Windows theme; `--theme dark` or `--theme light` forces one.

## And more

- **Quick chat** (Ctrl+J): Claude Code in your checkout for small jobs (git, builds, a question about the code), with no card, worktree, branch or review. It asks before it runs or edits anything.
- **Plugins and panels.** A plugin is a small stdio MCP server in `.driver\plugins\<name>\`. An agent can scaffold one, but only you can activate it. Plugins can ship HTML panels.
- **Audit loop.** Every 10 finished sessions the core looks for patterns: your corrections, repeated commands and instructions, unused skills, recurring failures. What it finds arrives as a hint; skills, guidelines, checks and the working agreement change only through proposals you accept.
- **Skills and import.** The Skills view lists the project's skills and your library's. A read-only import of your Claude Code history suggests cards, skills and plugins; nothing is created until you tick what you want.
- **Edit from here.** Driver keeps a checkpoint of an Implementer's worktree after every turn. "Edit from here" on one of your messages puts the files and the agent's conversation back to before it.

All of it is described in the [guide](docs/guide.md).

<details>
<summary>More screenshots</summary>

<br>

**Start session**: preset, backend, model and effort for one card.

![The Start session dialog over the board](docs/images/start-session.png)

**A plan in the light theme.**

![A plan graph in the light theme](docs/images/plan-light.png)

**A card without steps yet.**

![An empty plan with an Add step button](docs/images/plan-empty.png)

</details>

## How it runs

| Part | Where | What |
|---|---|---|
| core | `crates/` (root workspace) | `driver-core`: the long-running core (sessions, event log, git, review, permission bridge). `driverctl`: a command line client for the core's RPC. |
| shell | `shell/` (its own workspace) | `driver-shell`: the window (Rust + GPUI). It connects to a running core, or starts one. |

It covers the spec's daily core (M1), the agent tool gateway, plugins with web panels (M3) and the audit loop (M4), plus prompt-first sessions, a one-time import of your Claude Code history, a Skills view and plans.

## Quick start

### Requirements

- Windows 11. The M1 gate ran there. The Linux and macOS code paths exist but are untested.
- Rust stable (built with 1.99) and git on `PATH`.
- Claude Code (`claude`) on `PATH` and logged in, or `DRIVER_CLAUDE_BIN` set to its path.
  Before a session starts or resumes, the core checks this. If `claude` is missing or not
  logged in, the Start dialog says what to do, and the session is not started. The check runs
  again each time you open the Start dialog, so a login done meanwhile is picked up.

### Build

The quickest way builds both workspaces in release and gathers the binaries in `dist\`:

```powershell
.\run.ps1 -NoLaunch
```

By hand (each workspace has its own target directory):

```powershell
$env:CARGO_TARGET_DIR = "$PWD\target-core"; cargo build --release -p driver-core
$env:CARGO_TARGET_DIR = "$PWD\shell\target"; cargo build --release --manifest-path shell\Cargo.toml
```

Tests: `cargo test --workspace` (with `target-core`) and `cargo test` in
`shell\`. The tests against a real Claude Code are ignored by default, because they need a
logged-in `claude` and cost a little. To run them:
`cargo test -p driver-core --test e2e_claude -- --ignored --test-threads 1`.

### Run

```powershell
.\run.ps1                 # build, copy to dist\, start the shell
.\run.ps1 -NoBuild        # start the shell from dist\ as it is
.\run.ps1 -Shortcuts      # also add Desktop / Start Menu shortcuts (start, and stop)
.\run.ps1 -Stop           # close the windows and stop the core
```

On the first start there is no project yet: the welcome view offers to open a folder. If the
folder is not a git repository, it offers "Initialize git here" (`git init`), and then shows
the empty board. Until the repository has a first commit, the board notes that Implementer
sessions need one. Advisor and Pair sessions work without a commit.

Closing the window leaves the core running, so sessions keep going. To stop everything, use the power button at the bottom of the sidebar (or Ctrl+Shift+Q, or "Quit Driver" in the palette). Isolated instances, where Driver keeps its files, and the development probes are in the [guide](docs/guide.md#run).

## Documentation

| Document | What |
|---|---|
| [docs/guide.md](docs/guide.md) | Running Driver, where its files live, the daily workflow, quick chat, settings, plugins, the audit loop, keyboard shortcuts, known limitations |
| [docs/spec.md](docs/spec.md) | The spec |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | The design |
| [docs/RPC.md](docs/RPC.md) | The core's protocol |
| [docs/plugins.md](docs/plugins.md) | Plugins and web panels |

## Status

- Windows only so far: the M1 gate ran there, and the Linux and macOS paths are untested. Claude Code is the only backend.
- Plugins are not sandboxed: an active plugin runs with your user rights. Activate only code you have read.
- Checks warn; they never block a merge.

The full list is under [Known limitations](docs/guide.md#known-limitations) in the guide.
