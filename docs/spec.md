<!-- Plain-text export of the spec doc https://claude.ai/artifact/XT466D6CgD8F2ZHJ3CCvaj (rev 58, 2026-11-16), plus the section "Task plans and project workflows" copied by hand from rev 69 (2026-12-01). Open suggestions in the doc are not included. Tables are flattened: one cell per line, row by row. -->
# Agentic Driver — Spec v0.1
 · 

## Summary
Agentic Driver is a native desktop app that sits above existing coding agents and gives every project a workbench that grows with it. It drives Claude Code, Codex and Copilot in the background and does not implement an agent loop of its own.
The app owns four things the agents do not:
Project context: tasks, guidelines, skills and checks, handed to whichever agent is running.

Review: every agent change passes a review surface before it lands, unless you waived that scope.

Visibility: what each tool, plugin and MCP server costs in context, per session.

Project tooling: plugins with their own UI panels, built by the agent on request during the project.

This is v0.1. It records the decisions aligned on 16 November 2026 and is the basis for the first milestone, a toolkit spike. "Agentic Driver" is a working title.

## Goals and non-goals
The app succeeds if it is where every project starts and stays, while the agents underneath remain replaceable.
Goals
One foundation for every project, with a small set of basic tools and nothing else by default.

Agent backends are interchangeable per task: Claude Code first, then Codex and Copilot through ACP.

Several sessions run in parallel on different cards, and the app cleans up everything it created.

You stay in the loop: review is native, and stepping back into manual work takes one action.

The agent's way of working follows the project, from advisor on your code to implementer of its own.

Tooling grows inside the project: plugins, skills and checks are created during the work and versioned with it.

Everything the app adds to an agent's context is measured and shown.

The app can be modified through its own MCP interface.

It runs on macOS, Windows and Linux with a native, performant core.

Non-goals
An agent loop, prompt stack or model client of its own. All model work runs through a backend.

A code editor or IDE. Editing exists inside review diffs; everything else happens in the embedded terminal or your editor.

Orchestration by the app. Sessions run in parallel, and agents may use their own backend's subagents and agent messaging, but the app does not split cards or coordinate agents itself.

A product for other people. No accounts, multi-user features, marketplace or distribution concerns.

An Electron, Tauri or web app shell. Web tech appears only inside plugin panels.

## Principles
Every later design choice is checked against these seven rules.
Above the harness. The app never competes on the agent loop. If a backend already does something, the app configures it and does not rebuild it.

Two channels only. The app reaches an agent through MCP tools and through files on disk. Anything backend-specific is marked as such in the capability matrix.

Near-zero context by default. A fresh project adds one discovery tool to the agent's context. Everything else loads when a task needs it. This is Pi's minimalism applied to the one layer the app controls.

Measure what you add. Every tool, plugin and MCP server shows its context cost. A number that cannot be measured exactly is labelled as an estimate.

You hold the keys. The agent can build tooling. It cannot change its own autonomy, its permissions or a review outcome.

Proposals with evidence. Skills and guideline changes arrive as proposals that cite the sessions they come from. Removing a rule is as welcome as adding one.

The project shapes the tool. Plugins, skills, checks and the working agreement live with the project. The core stays small, and built-in features obey the same context budget as plugins.

## Decision record
Twenty-seven decisions are settled; twelve further points are my assumptions and stand until you veto them.
Decided
Topic
Decision
Use
Personal tool
Naming
The working names "Agentic Driver" and .driver/ stay until M1 is usable; one migration renames the folder later
Platforms
macOS, Windows and Linux
Linux
Wayland is the reference; X11 must run, best effort
Windows
Native first; projects inside WSL come in a later milestone
Core
Native and performant; web tech only inside plugin panels
Toolkit
Rust + GPUI by default, validated by the M0 spike
M0 targets
Cold start under 500 ms and idle memory under 200 MB, for core plus shell without sessions or web panels
Editing
Inside review diffs, plus an embedded terminal; no built-in IDE
First backend
Claude Code over its native headless protocol
Further backends
One ACP adapter for Codex and Copilot
Backend choice
Per task
Parallelism
Sessions on different cards run at once; each implementing session has its own worktree, and its result waits in a review queue
Session cap
None by default; a project can set one
Agent interaction
On request: agents use their backend's own subagents and agent messaging. The app neither restricts this nor forces it into reviews, and it does not coordinate agents itself
Plugin unit
A local MCP server plus an optional web panel, living in the project
Default context
Near zero: one discovery tool
Review
On by default; waivable per path or task type
Merge style
Squash by default; a project can override it
Agent limits
Plugins and cards freely; skills and guidelines as proposals; autonomy, permissions and review approval are yours only
Workspace
Your checkout when you drive; a git worktree when the agent implements
Storage
In the repo, plus a personal library that proven items are promoted to
Commit rule
.driver/ is committed by default; in a shared repo it is excluded locally, without touching the repo's .gitignore
Cleanup
The app removes what it created: worktrees, branches, processes and temporary files
Retention
Discarded changesets and checkout snapshots are kept for 7 days, then pruned
Audit
On demand only: triggers raise a hint and you start the run; a run pauses at 150,000 tokens and asks
v1 scope
Board, plugins, token view and audit, delivered in sequence (M1 to M4)
Assumed until vetoed
Topic
Assumption
Reason
Architecture
A headless core is separate from the UI shell
The MCP interface, the UI and a later CLI share one core; the toolkit stays replaceable
External MCPs
They connect to the app's gateway, not to the agent
One config for all backends; makes near-zero context and the token view possible
Plugin panels
They follow the MCP Apps extension
Third-party MCP servers that ship a UI render too
Plugin activation
First activation of a new plugin takes one click from you
Plugin code runs with your user rights
Backend gaps
Features degrade visibly per backend
A lowest common denominator would waste the first backend's depth
Autonomy
Named presets that your prompt adjusts, compiled into permissions you can read
Prompt-only autonomy cannot be enforced
Rules
Rules that can be verified mechanically become check scripts
Prose rules cost context on every turn and get ignored
Board
File-backed in the repo; the agent cannot set a card to Done
Keeps cards versioned; Done follows a merge or your own hand
Guidelines
One canonical source, rendered into each backend's instruction file
Backends read different files; you should edit one
Merge conflicts
A queued changeset that no longer merges cleanly is marked as needing an update, and its session resumes to rebase
Parallel changesets can touch the same files
Pair mode
One Pair session per checkout
It edits your working copy directly
Unmerged work
Never deleted silently; it goes to your inbox
Cleanup must not cost you work

## Object model
Twelve objects carry the whole app; board, review and manual takeover are views on the same chain of task, session, changeset and review.
Object
What it is
Lives in
Project
A repository plus its .driver/ folder
Repo
Task (card)
A unit of work on the board: title, description, acceptance notes, state, linked sessions
Repo
Session
One conversation with one backend, bound to a task or free-standing
Backend's own store, mirrored in the event log
Changeset
What a session changed: a worktree branch, or snapshots of your checkout
Git
Review
Your verdict on a changeset: approved, changes requested, discarded, or waived by rule
Event log
Working agreement
The project's autonomy: preset, your adjustments, the resulting permissions, review waivers
App data (user-only)
Guideline
Prose the agent should follow, rendered into each backend's instruction file
Repo
Check
A script that verifies one rule and exits with pass or fail plus a message
Repo
Skill
A reusable procedure in the SKILL.md folder format
Repo or library
Plugin
An MCP server plus optional web panel, described by a manifest
Repo or library
Proposal
A suggested change to a skill, guideline, check or the working agreement, with evidence
App data until accepted
Event
An append-only record: messages, tool calls, token counts, permission decisions, reviews
App data
A task has one or more sessions, and sessions on different cards can run at the same time. A session that edits code produces one changeset, and a changeset gets exactly one review outcome before it merges. Everything the audit loop and the token view show is read from events.

## Architecture
The app is two processes: a headless core that owns all state, and a UI shell that renders it. Agents, plugins and external MCP servers run as child processes of the core.
The agent's only route to the board, to plugins and to external servers is the gateway. That is why the app can measure and limit what enters an agent's context.
Core (Rust, headless)
Session manager: starts, resumes and interrupts backend sessions through adapters.

MCP gateway: the single MCP endpoint every agent session connects to.

Plugin host: supervises plugin servers and serves their panels.

Review engine: worktrees, snapshots, diffs and merges, all through git.

Event log: the append-only store every other component writes to.

Audit monitor: watches events for triggers and raises hints; an audit runs only when you start it.

UI shell (Rust + GPUI)
The shell shows the board, session view, review view with inline editing, terminal pane, plugin panels, usage view and an inbox for proposals and permission requests. It holds no state of its own and talks to the core over a local socket with JSON-RPC.
Why the split
The same core API serves the shell, the MCP interface and a later command-line client. If the M0 spike rejects GPUI, only the shell is rewritten.
Process model
Each backend session is a child process speaking JSON over stdio, with its own gateway endpoint, and several can run at once. Each plugin and each external MCP server is its own process, so a crash stays contained and the core can attribute traffic to its source.
Terminal pane
The embedded terminal is a general terminal, not an agent console. It runs your shell and editor in the current workspace. It is also the fallback: any agent CLI can run in it interactively when an adapter lacks a feature.

## Backend adapters
Every backend sits behind one adapter interface, and a capability matrix states which features each adapter can deliver.
Adapter interface
An adapter translates a backend's protocol into the core's commands and events:
start(workspace, prompt, config) and resume(session)

send(message) and interrupt()

an event stream: text, tool call started and finished, permission requested, usage, turn ended

answer_permission(request, decision)

capabilities(), the set of features this adapter supports

The config carries what the app injects: the gateway's MCP endpoint, the rendered guidelines and the compiled permissions.
Capability matrix
Capability
Claude Code, native (M1)
ACP agents (M5)
Start and resume
claude -p, --resume <session id>
session/new, session/resume
Streamed events
--output-format stream-json
session/update notifications
Long-lived input
--input-format stream-json; message schema to confirm in M1
session/prompt per message
Permission requests to the app
--permission-prompt-tool, or a PermissionRequest hook
session/request_permission
Permission baseline
--permission-mode, --allowedTools
Agent-specific config options
Inject the gateway
--mcp-config
mcpServers in session/new
Guidelines
--append-system-prompt, plus the instruction file
systemPrompt in session/new where the agent advertises it; otherwise the instruction file
Lifecycle hooks
Yes, through settings
Not in the protocol
Usage and cost
Final result message carries cost and usage, as client-side estimates
Not in the baseline; verify per agent
Interrupt
SIGINT ends the turn
session/cancel
Subagents and agent messaging
Passed through; subagent messages appear in the stream, tagged with the call that started them
Whatever the agent offers; not part of the protocol baseline
Sources: Claude Code headless mode, ACP v2 overview, ACP v2 session setup.
Notes
The Claude adapter drives the CLI as a subprocess, because the Agent SDK ships for Python and TypeScript only.

The system/init event lists the tools and MCP servers a Claude session actually loaded. The usage view uses it to show sources the app did not add, such as servers from your global config.

Codex and Copilot have native protocols that go deeper than ACP. The Codex app-server exposes threads, turns and items (thread/start, turn/start, turn/steer, turn/interrupt). The Copilot SDK has an official Rust package and a permission handler. A native adapter for either is added only when a feature needs it.

ACP exists in two protocol versions with different session methods. The adapter negotiates the version at initialize.

A feature that needs a missing capability is shown as unavailable on that backend, with the reason. It is never skipped silently.

Auth and billing
Each adapter uses the backend's own login on your machine, and the app stores no model credentials. Billing follows the backend. For Claude Code signed in with a Claude plan, headless usage draws from the plan's limits as of the Claude support page read on 16 November 2026. That rule changed during 2026, so the adapter keeps auth swappable to an API key.

## MCP gateway and context budget
Each agent session connects to exactly one MCP server, the app's gateway, and a fresh project exposes one tool through it.
The discovery tool
The default surface is a single tool, driver, with three verbs:
find(query) returns matching tools, each with a one-line description and its context cost.

describe(tool) returns the full schema of one tool.

call(tool, arguments) runs it.

Behind it sit three sources: built-in tools (board, review, plugins, skills, checks, usage), the project's plugins, and external MCP servers. A tool definition enters the agent's context only when the agent asks for it.
Where a backend can change its tool list mid-session, find may instead promote tools to first-class tools for that session. This is a capability flag and is verified per backend.
Task context costs nothing while idle
When a session starts from a card, the app puts the card's text into the first prompt. The agent knows its task without any board tool being loaded.
External MCP servers
You connect an external server to the gateway once, per project or globally. It then works on every backend, can be switched off per project, and stays out of an agent's context until found. The gateway handles its authentication and keeps secrets in the OS keychain.
Token accounting
The gateway sees every definition it serves and every call that passes through, so it can attribute context cost to its source.
What
How it is measured
Precision
Standing cost of the app
Size of the driver tool definition
Estimate from a local tokenizer
Each call through the gateway
Size of arguments and result, per tool, plugin and server
Estimate from a local tokenizer
The backend's own tools (read, edit, shell)
Size of tool calls in the adapter's event stream
Estimate
Session totals and cost
The backend's own usage report
As reported by the backend
Sources the app did not add
Tools and servers listed at session start
Listed; cost estimated
The usage view shows, per session and per project, the share of context by source, the most expensive tools, and tools that were loaded but never called. The audit loop reads the same data.
Budget
A project can set a warning threshold for a single tool result. A result above it is written to a file and replaced by a short summary and the path, so the agent can read more only if it needs to.

## Plugin system
A plugin is one folder in the project that gives the agent tools and, optionally, gives you a panel.
The unit
</\n  plugin.toml     manifest\n  server/         an MCP server over stdio, in any language\n  ui/             optional HTML panels]]>
The manifest names the plugin, the command that starts its server, its panels, and the capabilities it requests: network domains, paths outside the project, environment variables.
Panels follow MCP Apps
A panel is an HTML resource that the plugin's server declares under a ui:// address, as the MCP Apps extension defines it. The shell renders it in a sandboxed web view. The panel talks to the host with JSON-RPC over postMessage; through the host it can call its own server's tools and read its resources. Network access is closed unless the manifest declares domains.
Three consequences follow:
A third-party MCP server that ships MCP Apps views shows its UI in the app without extra work.

A panel can draw with WebGL or WebGPU, which covers the fast 3D prototyping case.

A panel may offer text for the current session. It arrives as a draft you send, never as a message sent on its own.

Lifecycle
Created. The agent scaffolds the folder through the built-in plugin.scaffold tool, or writes the files directly.

Pending. The core detects the new plugin and puts an activation request in your inbox, showing the manifest, the requested capabilities and the code.

Active. After one click the core starts the server, registers its tools behind the discovery tool and opens its panels.

Edited. The agent changes the code freely; the core restarts the server and reloads the panel. A change to the requested capabilities sends the plugin back to Pending.

Disabled or removed. By you, from the plugin list.

Where panels appear
Panels dock inside the shell where the toolkit can embed a web view, and open as separate windows where it cannot. The GPUI web view component supports macOS and Windows only, draws above other GPUI elements and calls itself experimental. M0 therefore decides the docking behavior per platform.
Library
Promoting a plugin copies it from the project into your personal library. A new project picks library plugins during setup and receives a copy, so every project stays self-contained and versioned. When the library copy is newer, the app says so, and updating is your choice.
What every project starts with
The basic set is built in and needs no plugin: board, review, plugin scaffold, skills, checks and usage. All of it sits behind the discovery tool.

## Workflows
Six workflows cover daily use: set up a project, set the working agreement, run tasks, review them, take over by hand, and cleanup, which the app does itself.
1. Project setup
Open a folder. The app creates .driver/ and asks for the default backend and a working agreement preset.

Optionally describe external constraints in your own words, or point at reference repositories.

For reference repositories, an extraction session reads them and proposes guidelines and checks. Every proposed rule cites the files it was derived from.

Accept, edit or reject each proposal, then pick plugins and skills from your library.

2. Working agreement
The working agreement sets how much the agent does on its own. It starts from a preset, and your prompt adjusts it.
Preset
The agent
Edits code
Works in
You review
Advisor
Answers, explains and suggests
No
Your checkout, read-only
Nothing
Reviewer
Reviews your changes and comments on your diff
No
Your checkout, read-only
Its comments
Pair
Makes small edits on request
Yes, each edit approved
Your checkout
Every edit before it is written
Implementer
Works a card from start to finish
Yes
Its own git worktree
The changeset before merge
An instruction such as "run tests without asking, never touch migrations" becomes a proposed change to the agreement. The app shows the resulting permission rules next to your sentence, and they apply only after you confirm. The agreement holds per project, and a card can override it.
3. Task lifecycle
The agent never sets Done. A card gets there when its changeset merges, after your approval or under a waiver, or when you set it by hand.
A card moves from Ready to In progress when you start a session on it and choose backend and preset. In Implementer mode the agent works in a worktree; when it stops, the project's checks run and the changeset goes to review. Requested changes resume the same session with your comments. An approved changeset merges, and the card becomes Done.
A changeset that touches only waived paths merges once its checks pass and is listed in a "merged without review" log. A changeset that mixes waived and other paths is reviewed as a whole.
Parallel sessions
Several sessions can run at once, on different cards and on different backends. Every implementing session gets its own worktree and branch, so two sessions never write to the same files on disk. Advisor and Reviewer sessions only read and can run alongside anything. Pair edits your checkout directly, so one Pair session runs per checkout.
There is no cap on concurrent sessions by default; a project can set one. Without a cap, the backend's own rate limits are the only brake, and a session that stalls on a limit resumes when it resets.
Agent interaction
Agents work with other agents when you ask for it. The mechanism is the backend's own: subagents, agent teams or agent messaging, whatever its harness provides. The app does not restrict these features and does not build a messaging layer of its own.
Where a backend reports subagent activity, the session view shows it and the usage view counts it under the session. The session's worktree and permissions should apply to its subagents too; M1 verifies how far Claude Code enforces that.
Review stays yours. No agent review is placed in front of the review queue. For a second opinion on a waiting changeset, you start a Reviewer session on it, on any backend.
4. Review
The review view shows the changeset by file and hunk, with check results on top. You can:
comment on a hunk; comments go back to the agent as its next message

edit a line in place; your edits are recorded as your own commit on the branch

approve and merge, as a squash by default, or discard the changeset

In Pair mode the same view appears per edit. The backend's permission request is routed to the app and shown as a diff before anything is written.
The review queue
A finished changeset does not interrupt you. It waits in the review queue, and its card sits in a Review column, until you open it. The queue lists each waiting changeset with its card, backend, size, check results and whether it still merges cleanly.
When one changeset merges, the others in the queue are tested against the new state of your branch. One that no longer merges cleanly is marked as needing an update. You can resume its session to rebase and rerun the checks, or take it over yourself.
5. Manual takeover
One action, Take over, gets you back into manual work:
The session is interrupted.

The app shows a handoff brief assembled from recorded data, without a model call: the task, the files touched, the agent's last plan where the backend reports one, failing checks and open permission requests.

The terminal pane opens in the workspace, and one keystroke opens your editor at the changed files.

Hand back resumes the session and tells the agent what you changed.

Each project also keeps a manual guide, .driver/manual.md: how to build, run and test, where things are, and which conventions apply. The audit loop keeps it current through proposals.
6. Cleanup
The app removes what it created, and it never deletes work that exists nowhere else.
Created
When
Removed
Worktree and branch
An implementing session starts
When its changeset is merged or discarded
Discarded changeset
You discard a review
Kept as a hidden git ref for 7 days, then pruned
Snapshots of your checkout
A Pair session edits
7 days after the session ends
Backend process
A session starts
When the session ends or the app exits
Plugin server process
A plugin is active in an open project
When the project closes or the plugin is disabled
Oversized tool results on disk
A result exceeds the threshold
With the session's worktree, or after 7 days
At every start the core compares what is on disk with what it knows, looking for worktrees, branches, refs and processes without a live session or an open review. Leftovers from a crash are removed automatically if they hold nothing unmerged. A worktree with uncommitted or unmerged changes is never deleted silently: it appears in the inbox, where you open it as a review, keep it or delete it.

## Task plans and project workflows
Kanban is a good default, but projects and tasks need different flows. This section adds two things on top of the board. You edit and watch both in one graph editor.
Task plans. A card can be split into child cards that depend on each other. An orchestrator session may draft the plan and run it. You see it and change it at any time.

Project workflows. A project can name its own stages (say triage, spec, build, verify) on top of the five card states. Each stage carries defaults for sessions started in it.

That gives three graphs, each with its own data:
Graph
Nodes and edges
Stored in
Who edits
Card dependencies
cards, depends_on
card files (exists)
you; agents on their own cards
Task plan
one card's children, depends_on between them
card files, new key parent
you; agents on their own cards
Project workflow
stages, transitions
.driver/workflow.toml (new)
you; agents only by proposal
A plan is part of the dependency graph, shown one card at a time.
This reverses the non-goal "Orchestration by the app" and changes the decision "Agent interaction". Both changes are laid as suggestions next to their text. Choices marked Assumed until vetoed were made while writing this section, not by you.
Plans are child cards
A plan is the set of cards whose parent names one card. New on Card:
parent (header key parent: card-12): the card this one is part of. It must exist. A card cannot be its own parent or ancestor; this is refused with -32602 and the message names the path, as for depends_on. Deleting a card clears parent on its children, which stay on the board as plain cards.

model and effort (header keys model, effort): the card's recipe. A session started on the card without its own model or effort uses these before the project defaults.

A card carries no preset. Presets stay user-only, in the working agreement's per-card overrides (agreement.cards), so no agent can choose how much autonomy a child gets.
The plan's edges are the children's depends_on links to each other, and the existing cycle check applies. Dependencies on cards outside the plan are allowed and are drawn at the edge of the plan.
Methods:
card.create and card.update take parent, model and effort (null clears).

card.list {parent} lists one card's children.

Gateway: board.create {parent, model?, effort?} and board.update {parent?, model?, effort?} work as today, on the agent's own cards that are not done. board.plan {card_id?} (read; default: the session's card) returns the children in dependency order, each with its state, blocked_by, recipe and the state of its sessions.

Session.parent_session (new) names the orchestrator session that started a session.

On the board, a child shows in its column with its parent's title. The parent shows "3/5 done" and opens its plan. A filter folds children into their parent.
Assumed until vetoed: a parent never moves to done on its own. When its last child goes to done, the inbox offers to move it. Plans may nest, since a child can have children of its own. The graph shows one level, and you open a child's plan from its node.
The plan graph
You open the graph from a card ("Plan"). It shows the card's children as nodes, laid out left to right by dependency, with their depends_on links as arrows. The graph is live. Each node shows the card's state and its session (working, waiting for you, in review, failed), updated from card.updated and session.updated.
You edit in place:
add a child, which is author: user;

draw an arrow from one node to another to add a dependency, or select an arrow and delete it. A cycle is refused, and the refusal shows on the arrow you drew;

edit a node's title, description, acceptance, model and effort in the side panel;

delete a child that has no session yet;

start a child, or all unblocked children that have not started.

What you can change depends on the child's state:
Child
You can change
No session yet
everything
Running (in_progress)
text and dependencies, which change the card but not the running conversation. Model and effort apply from the next message, as with session.set_options. Anything bigger means stopping and starting again.
review or done
nothing in the plan; the card itself as usual
Assumed until vetoed: when you edit an agent's card, it becomes yours (author: user). The orchestrator can then no longer rewrite it, but it may still start it. Today the author never changes after a card is created.
When you change a plan that an orchestrator runs, the orchestrator is told before its next message. A core message lists the nodes and arrows you added, removed or changed.
Nodes are laid out automatically. Positions you drag are kept in app data, per card. They are view state, not part of the repo.
Orchestrator sessions
An orchestrator is a session on a parent card. It drafts the plan, starts sessions on the children and follows them. You start it like any session, with session.start {card_id, tool_scope: "plan"}. The new plan scope has the work scope's board tools plus these:
Tool
Effect
plan.start {card_id, prompt?}
Starts a session on a child of the orchestrator's card, exactly as if you pressed Start on it: the card's agreement override or else the project's default preset, the card's model and effort, the project's backend. Refused for a card that is not a direct child, is blocked, is in review or done, or has an open session. Also refused when the session cap is reached, as session.start is.
plan.status
Read: each child's state, session state and changeset, and its session's last message cut to a short summary.
plan.send {card_id, text}
A message to a child's idle session (new origin: orchestrator).
plan.stop {card_id}
session.stop of a child's session. Its work goes to review as usual.
When a child's session queues a changeset, fails, finishes or waits for you, the core tells the orchestrator. Notices are batched into one core message while the orchestrator is idle. Child transcripts are not copied in; plan.status gives summaries.
Rules:
Permission requests and questions from children come to you, never to the orchestrator.

The orchestrator never reviews, merges or discards, and no tool moves a card to done.

Children count against session_cap. Their usage also counts under the orchestrator in usage.summary.

Stopping the orchestrator stops its running children, and their work goes to review. Cleanup covers child worktrees like any other.

Assumed until vetoed: the orchestrator does not edit code itself. It runs as an Advisor in the checkout and only reads. At most three children run at once per orchestrator (project setting plan_parallel).

Assumed until vetoed: an optional gate, off by default. With plan_approval on, plan.start is refused until you press "Approve plan" on the parent. Editing the plan afterwards needs no new approval. Not built yet: there is no plan_approval setting, and plan.start never waits for an approval.

Each child lands in the review queue on its own, like any changeset. An implementer's worktree branches from the checkout's current branch when the session starts, so a child sees a sibling's work only after that sibling is merged. Only independent children run in parallel: a child that depends on another starts after you have merged the first. That is the cost of separate reviews. Folding children into one plan branch that you review once is step 4 below.
As built, the core differs from or adds to the text above in these points (RPC reference: "Orchestrators"):
The plan scope has the read tools, board.create, board.update and board.move, but not board.focus or board.include: the orchestrator never works on a card itself. A board.create without parent makes a child of the orchestrator's card.

plan.send and plan.stop reach only sessions the orchestrator started. A session you started on a child stays yours; plan.status marks it "not yours".

plan_parallel counts the orchestrator's children that are in progress. A child in review no longer counts.

Notices say: a child queued work for review (changeset and revision); it ended a turn with nothing for review; it failed; you stopped it, merged its work or discarded it, with where its card is now; it waits for you; you added, changed or removed a child. A wait and your plan edits do not wake the orchestrator: a wait goes with the next notice, edits go before its next message. Stops the orchestrator asked for are not reported back to it.

Notices live in memory. A core restart loses those not delivered yet; plan.status still shows where every child stands.

Any card.update of yours that changes an agent's card makes it author: user.

Stopping the orchestrator stops the children it started. Their work goes to review, and a child without work goes back to ready. Sessions you started on children keep running.
Project manager
Built (RPC reference: "Project manager"). The project manager is the board's autopilot: one Advisor session per project, without a card (tool_scope manage, started with manager.start). It starts sessions on ready cards with manage.start, hears what happens in them and on the board, and reports to the user with manage.report. The user still reviews and merges all work.

The user decides how much it may do. Settings in [manager] in project.toml: dispatch auto, confirm (default: each start is a permission request) or off (it only watches and reports); how many of its sessions run at once; which ready cards it may start (all, only agent cards, only the user's, a title filter); whether the cards it writes go to the backlog (default) or ready; a usage budget against the plan limits; a periodic look at the board; its own model and effort and those of the sessions it starts. Standing instructions in .driver/manager.md (user-only, a protected path) come before its defaults.

It reuses the orchestrator's news: sessions a project manager started report to the open manager, also after the user stopped one manager and started another. Board news (a card became ready; a done card lets ready cards start) wakes it only while it could start something. Stopping it does not stop its sessions.

It may propose skills, guidelines and checks with instructions.propose, citing its own sessions and those it started as evidence.

Project workflows
This part is provisional. A project may define its stages in .driver/workflow.toml. Without the file, the board shows today's five columns.
Stages sit on top of the five card states, which stay the core's anchors. The core keeps moving Card.state on its events exactly as today, and every stage names the state it belongs to. A card gains stage (header key). On the board its column is its stage, grouped under the stage's state. A stage is also a bundle of defaults for sessions started in it.
```toml
[[stage]]
id = "triage"
state = "backlog"

[[stage]]
id = "spec"
state = "ready"
preset = "advisor"
effort = "high"
prompt = "Write the acceptance notes before any code."
gate = "user"        # only your edges leave this stage

[[stage]]
id = "build"
state = "in_progress"
preset = "implementer"

[[stage]]
id = "review"
state = "review"

[[stage]]
id = "done"
state = "done"

[[edge]]
from = "triage"
to = "spec"
by = "agent"          # user, agent or core

[[edge]]
from = "spec"
to = "build"
by = "core"
on = "session_started"
```
Each edge says who may move a card along it: user (the shell), agent (the gateway's board.move), or core on the event named in on. A core event lands on the stage named by a core edge from the card's current stage for that event. Without such an edge, it lands on the first stage of the event's state.
The core events come from the automatic transitions in the RPC reference:
Event
State
session_started (not a Reviewer); session_resumed on a ready card
in_progress
changeset_queued
review
merged
done
discarded
card_to, default ready
released: the last session finished without work, or a non-implementing session failed
card_to, default ready
adopted (reverse mode)
in_progress (Reviewer: ready)
focused / unfocused
in_progress / ready
included
the state of the session's card
Other places name a state and keep doing so:
card_to of stop and discard (ready, backlog, done);

init cards (ready or backlog);

agents' board.create and board.move (ready and backlog only);

board.list {actionable} (unblocked ready cards);

depends_on, which done satisfies.

Each of these picks the first stage of its state unless a stage is named.
The editor checks the file before saving it, and the core refuses a file that fails these checks:
every stage names one of the five states, and every state has a stage;

each core event, from each stage where it can happen, lands on exactly one stage;

no agent edge leaves a gate = "user" stage or ends in a stage outside ready and backlog;

every stage can reach a done stage;

ids are unique, and edges name existing stages.

The file is user-only, a protected path like project.toml. An agent changes it only through instructions.propose. It uses the same graph widget as plans: stages are nodes, and edges are arrows labelled with who takes them. The live overlay counts the cards in each stage.
Two cases are not covered yet:
a stage after the merge, such as "deployed", because a merge ends the card;

a verdict on a card with no changeset, such as a design to sign off, because review needs a changeset.

Trust boundary additions
.driver/workflow.toml is user-only; agents propose changes.

Presets never come from an agent. A card has no preset key, and plan.start takes none.

An orchestrator, like every session, writes only agent cards. Cards you wrote or edited are yours.

Permission requests and questions from child sessions come to you.

No new tool reviews, merges, discards or sets done.

An agent's board.create {parent} may name any card that is not done. Adding a child does not change the parent card.

Build order and open questions
parent, model and effort on cards, children on the board, and the plan graph, first as a view and then as an editor. Built.

Orchestrator sessions: the plan scope, the plan.* tools, notices, usage counted under the orchestrator, and stopping children with it. Built, except plan_approval.

Project workflows, in the same editor.

If separate reviews are too noisy: children merge into one plan branch without review, and you review the plan once.

Open questions:
Should plans nest, or stay one level deep?

Should you limit which models an agent may put on a card, because of cost?

Does the orchestrator need child transcripts, or are summaries enough?

How should a stage after the merge, and a verdict without a changeset, work (see above)?

## Skills, guidelines and the audit loop
The agent improves the project's instructions only through proposals, and the audit that produces them runs only when you start it.
What gets evaluated
After each session the core computes signals from the event log, without a model call:
Corrections: a review that requested changes, a denied permission, a hunk you rewrote.

Repetition: the same command sequence or explanation across sessions.

Unused weight: a skill or tool that was loaded but never used.

Dead references: a guideline, skill or check naming a path or command that no longer exists.

Friction: checks that keep failing on the same rule.

When a hint appears
Trigger for a hint
Example
A correction on something a guideline or skill covers
You rewrote a hunk in a file a naming rule applies to
A dead reference appears
A path named in a skill was renamed
A session count is reached
Every 10 sessions (proposed default, set per project)
Audits never start on their own. When a trigger fires, a hint appears in the inbox with the evidence collected so far, and you decide whether to run the audit.
An audit is a normal session on the backend you choose. It reads the relevant excerpts of the event log through the gateway, and it pauses at 150,000 tokens to ask before it continues. Because it only reads, it can run alongside task sessions.
What it produces
Each proposal states the change (add, edit or remove), the evidence with links to the sessions it comes from, and the standing context cost of the change. Proposals land in the inbox, where you accept, edit then accept, or reject. A rejected proposal is not raised again without new evidence.
Removal is a first-class outcome. A skill unused for 30 sessions (proposed default), or a prose rule that a check already enforces, is proposed for deletion.
Rules as checks
A rule that can be verified mechanically, such as folder structure or naming, becomes a script in .driver/checks/. Checks run before every review and on demand, and the agent can run them through the gateway. Only rules that need judgment stay as prose guidelines.
Rendering
Guidelines have one canonical source in .driver/guidelines/. Each adapter renders them into the file its backend reads, inside a marked block, so text you wrote by hand in that file is preserved. Skills use the SKILL.md folder format; where a backend expects them elsewhere, the adapter places them.

## Trust boundary
The agent may build and change project tooling on its own; anything that governs the agent itself changes only through you.
Object
The agent may
Needs you
Cards
Create, edit and move, marked as agent-authored
Done, which a merge or you set
Plugin code
Create and edit
First activation; any change to requested capabilities
Skills, guidelines, checks, manual guide
Propose
Accept
Working agreement
Propose a change
Confirm
Review outcome
Nothing
Approve, request changes, discard
External MCP connections
Propose
Add and authenticate
Backend choice and logins
Nothing
Everything
Personal library
Nothing
Promote and update
How it is enforced
No tool exists. The gateway offers no tool that writes user-only state. Proposals are the only path.

Backend permissions. The compiled agreement denies writes to user-only files in app data and to protected paths in the repo, on every backend that supports permission rules.

Tamper check. The core keeps a hash of user-only state. A change that did not come through the shell is reverted and reported.

What this is not
This is defense in depth, not containment. An agent with a shell runs with your user rights, and so does plugin code. Sandboxing backends and plugins at the operating-system level is out of scope for this version and listed under risks.
Untrusted text
Reference repositories, web content and results from external MCP servers are data. Rules extracted from them reach the project only as proposals you read, and nothing in them can change user-only state.

## Storage layout
What you would want versioned with the project lives in the repo; what governs the agent or belongs to this machine lives in app data.
</.driver/\n  project.toml        default backend, settings\n  board/              one Markdown file per card\n  guidelines/         canonical prose rules\n  checks/             executable rule checks\n  skills/             SKILL.md folders\n  plugins/]]></     plugin.toml, server/, ui/\n  manual.md           how to work on this project by hand\n\n]]></\n  projects/]]></\n    events.db         append-only event log (SQLite)\n    agreement.toml    working agreement, user-only\n    proposals/        pending proposals\n    worktrees/        the agent's git worktrees\n  library/\n    plugins/  skills/ your personal library\n  connections.toml    external MCP servers, backend settings]]>
Secrets are never written to these files. Tokens for external MCP servers sit in the OS keychain.

Worktrees live outside the repo, so they never nest inside your checkout.

Files an adapter generates for a backend, such as its instruction file, are marked as generated.

Cards are plain Markdown with a small header, so the board stays readable and diffable without the app.

.driver/ is committed by default. In a repo you share with others, the app excludes it locally through .git/info/exclude, so the repo's own .gitignore stays untouched.

## Milestones
Six milestones deliver the v1 scope in an order that makes the app usable daily from M1. No dates are set yet.
Each gate is the short form of the Done-when column below. A milestone starts only when the gate before it is passed.
Milestone
Delivers
Done when
M0 Toolkit spike
Diff view, terminal pane and web panel in Rust + GPUI on all three systems; core and shell as two processes
A 5,000-line diff scrolls smoothly and a hunk can be edited in place. The terminal runs a full-screen editor correctly, including resize. A web panel renders an MCP Apps view with a WebGL canvas, and docking behavior is recorded per system. Cold start stays under 500 ms and idle memory under 200 MB, for core plus shell without sessions or web panels. Linux is judged on Wayland; X11 must run. If a criterion fails on any system, the shell falls back to Qt.
M1 Daily core
Claude adapter, parallel sessions in worktrees, permission routing, working agreement presets, review queue, cleanup, terminal, event log
You finish one real task as Implementer and one as Advisor inside the app. Every agent write appears in review. Take over and Hand back work. Two implementing sessions run at once and both land in the review queue. After merge and discard, no worktree, branch or process is left behind.
M2 Gateway, board, usage
Gateway with the discovery tool, external MCP connections, file-backed board, usage view
A fresh project's session reports exactly one tool from the app at start. One external MCP server is connected and its cost shown. A session starts from a card with the card as context.
M3 Plugins
Plugin host, manifest, activation, panels via MCP Apps, reload on edit, library
The agent builds a 3D preview panel on request. It appears after one activation click, reloads on edit, and is reused in a second project from the library.
M4 Audit loop
Signals, hints, on-demand audit, proposals inbox, checks, reference-repo extraction, manual guide
After 10 recorded sessions a hint appears, and the audit you start yields at least one proposal with cited evidence. A renamed path is flagged as a dead reference. A reference repo yields rules that each cite a file. The run pauses at its token limit and asks.
M5 ACP adapter
Codex and Copilot through ACP, capability view, guideline rendering per backend
The same card runs on each of the three backends. A feature a backend lacks is shown as unavailable.
The adapter interface is designed against the Claude, ACP and Codex protocols on paper during M1, so the first adapter does not shape it alone. Two items wait until after M5: projects inside WSL on Windows, and operating-system sandboxing for backends and plugins.

## Risks and open questions
Eleven risks are known today, of which the first three could change the plan. Two questions are open; the eight from the first draft are answered in the decision record.
Risks
Risk
Effect
Response
GPUI is pre-1.0, and its web view component is experimental and lacks Linux support
Shell rework; panels as separate windows on Linux
M0 spike on all three systems; Qt as fallback; the core does not depend on the shell
The plan-login route for headless Claude Code narrows. The docs call --bare the recommended mode for scripted calls and announce it as the future default for -p; bare mode does not use the plan login
Daily use moves to API pricing
Auth is swappable per adapter; the ACP adapter adds two other backends
The first adapter shapes the adapter interface
Later backends fit badly
Design the interface against three protocols on paper in M1
ACP has two protocol versions
Agents on different versions; more adapter code
Negotiate at initialize; support v2 first, v1 only if a needed agent requires it
Agent-written plugin code runs with your user rights
A faulty or manipulated plugin can damage files
Activation click with the code shown; capability changes ask again; OS sandbox as later work
The trust boundary is not containment
An agent with a shell can go around app rules
Three enforcement layers; the tamper check reports; the limit is stated openly
Token numbers are partly estimates
The usage view misleads
Label every estimate; reconcile with the backend's totals per session
The audit loop adds rules faster than it removes them
Context grows; instructions reinforce themselves
Removal proposals; cost shown on every proposal; audits run only when you start them
v1 contains every feature
No usable version for a long time
Fixed sequence; M1 alone must be worth using
Parallel changesets touch the same files
A later merge conflicts
The queue marks it as needing an update; its session resumes to rebase and the checks rerun
Parallel sessions reach plan rate limits sooner
Sessions stall mid-task
An optional cap per project; a stalled session resumes when the limit resets
Open questions
A backend's own agent messaging stays inside that backend. When two different backends should work together, is a second session you start enough, or is a bridge wanted later?

After M5, which comes first: projects inside WSL, or sandboxing for backends and plugins?

## Sources
All pages were read on 16 November 2026.
Run Claude Code programmatically (headless mode)

Claude Agent SDK overview

Claude support: Agent SDK usage with a Claude plan

Agent Client Protocol v2 overview

Agent Client Protocol v2 session setup

Codex app-server, read in part: the first 100,000 of about 156,000 characters

GitHub Copilot SDK README

MCP Apps overview

gpui-wry crate page (GPUI web view component)

GPUI README, snapshot of the Zed repository

