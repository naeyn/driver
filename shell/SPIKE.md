# Shell spike: GPUI on Windows (M1 "Daily core")

Status: GPUI meets the four M1 shell criteria on the test machine. Qt is not needed for M1.
The caveats below are real; read them before relying on the numbers.

Everything here was measured on a release build of `driver-shell` against the in-memory mock core.
The real core is not wired in.

## Toolkit and pins

| Crate | Pin | Why |
|---|---|---|
| `gpui-kit` | `=0.10.0` | Bundles a fixed GPUI snapshot (`gpui-pre =0.3.12`, a crates.io snapshot of `zed-industries/zed@d2a4fb6`) and re-exports `gpui-component 0.10.0`: inputs, textareas, dialogs, select, command list, tooltips, notifications, theme. One pin fixes the whole UI stack, and it builds from crates.io without a git dependency on the Zed monorepo. |
| `alacritty_terminal` | `=0.26.0` | VT parser and grid, plus ConPTY on Windows (openpty on unix). Zed's terminal uses the same crate. Rendering is our own GPUI code. |
| `smol` | `=2.0.2` | Executor glue for the mock's timers and the PTY reader. GPUI has its own executors. |
| `futures`, `parking_lot`, `anyhow`, `serde`, `serde_json`, `dirs` | exact pins (see `Cargo.toml`) | Plumbing |
| `windows-sys` | `=0.59.0`, Windows only | Startup probe only: `GetProcessTimes` for the process creation time |
| `wry` | `=0.57.1`, Windows only, default features off plus `devtools` | Web panels: a WebView2 child window inside a GPUI window (`build_as_child`), custom scheme, IPC, reparenting. See "Web panels". |
| `webview2-com`, `windows`, `windows-core` | `=0.39.1`, `=0.62.2`, `=0.62.2`, Windows only | WebView2 calls wry does not wrap: frame navigation filter, process failure, accelerator keys, focus, hardening settings. Same versions wry resolves to. |

Toolchain: Rust 1.99 MSVC with the VS 2022 build tools. No cmake or other system tools are needed.
- Release profile: `debug = "line-tables-only"`.
- Dev profile: dependencies are built at opt-level 2, because unoptimised GPUI is too slow to judge.
- The release `driver-shell.exe` was 28.5 MB at the M1 spike. It is 35.7 MB with the real core client and the web panel code.

## Test machine

- CPU: AMD Ryzen 9 9900X3D, 12 cores / 24 threads
- RAM: 32 GB
- Disk: NVMe SSD (Crucial P3)
- GPU: NVIDIA RTX 5070 Ti on a 1920x1080 display at 300 Hz (the integrated Radeon is idle)
- OS: Windows 11 Pro, build 26200
- Keyboard: German layout

This is fast hardware. Expect slower numbers on a typical laptop, especially for startup.

## Method

The tools are in `shell/tools/`:
- `drive.ps1` drives the real window with keys, text, clicks, drags, wheel and resize, takes screenshots, and samples memory;
- `shot.ps1` and `snap.ps1` take screenshots.

**Probes built into the binary:**
- `--probe-startup` records timestamps relative to **OS process creation** (`GetProcessTimes`), so the time spent in the loader and the CRT counts. The marks are:
  - `main`
  - `app_ready`: GPUI platform initialised
  - `window_open`
  - `first_frame`: the first frame was drawn, in a `window.on_next_frame` callback
  - `content_frame`: the first frame showing the opened project's board, or the Welcome screen when no project is open

  After the content frame the app quits. Marks go to the file named by `DRIVER_PROBE_OUT`, because the release build has no console.
- `--scroll-test` (use with `--view review:cs-5`):
  - waits 1.5 s;
  - then scrolls the virtualised diff top to bottom by 200 px per frame (`ListState::scroll_by`);
  - records the interval between successive frames and prints avg/p50/p95/p99/max and the number of frames over 33 ms.
- `drive.ps1` step `mem:<label>` samples:
  - `WorkingSet64`, `PrivateMemorySize64`, CPU time, threads and handles from the process;
  - GPU memory from the `\GPU Process Memory(pid_<pid>_*)` performance counters.

**To reproduce** (release build, from `shell/`):

```
cargo build --release   # with CARGO_TARGET_DIR=C:/Users/nikla/Documents/repos/driver/shell/target
$env:DRIVER_PROBE_OUT="startup.txt"; target\release\driver-shell.exe --probe-startup        # repeat N times
$env:DRIVER_PROBE_OUT="scroll.txt";  target\release\driver-shell.exe --no-live --view review:cs-5 --scroll-test
powershell -File tools\drive.ps1 -Exe target\release\driver-shell.exe -OutDir out -ArgList "--no-live" -Steps "wait:5000;;mem:idle"
```

## Results

### Cold start: target < 500 ms. PASS (about 300 ms, warm)

15 consecutive launches of the release build. Each run opens the last project, which is instant against the mock, and shows the Board.

| Mark (ms since process creation) | min | median | p90 | max |
|---|---:|---:|---:|---:|
| `main` entered | 94 | 95 | 103 | 121 |
| `app_ready` (GPUI platform up) | 240 | 251 | 276 | 291 |
| `window_open` | 271 | 289 | 308 | 327 |
| `first_frame` | 273 | 291 | 310 | 331 |
| `content_frame` (Board with cards) | 281 | **300** | 318 | 343 |

Caveats:
- **Warm start only.** The binary and DLLs were in the file cache. A true cold start after a reboot was not measured.
- **About 155 ms is spent inside GPUI platform initialisation** (`main` to `app_ready`): DirectX, DirectWrite and window class setup. Our code cannot shorten it. The roughly 95 ms before `main` is loader, CRT and DLL work.
- **The mock answers `open_project` instantly.** With the real core, startup will also include connecting to the core and running `project.open` plus the board/session/queue/inbox reads. That leaves about 200 ms of budget on this machine.

### Idle memory: target < 200 MB. PASS (70-117 MB working set)

Release build at 1440x900, sampled after the UI settled.

| State | Working set | Private bytes | GPU dedicated |
|---|---:|---:|---:|
| Board, mock live updates off | 70 MB | 98-99 MB | 23 MB |
| Board, mock live updates on | 71 MB | 99 MB | 29 MB |
| After a full tour: every view, the 5k-line diff scrolled end to end, terminal open | 87 MB | 117 MB | 34 MB |
| Terminal open, before the output test | 70 MB | 106 MB | 35 MB |
| Terminal after 200k lines of coloured output (10k-line scrollback full) | 113 MB | 143 MB | 34 MB |

- The terminal row stays at 113 MB working set while idle afterwards; it does not keep growing.
- Thread count is 90-95; handle count is about 710.

**Idle CPU** is about 1.5% of one core:
- CPU time went from 4.25 s to 4.34 s over 6.2 s while the window was idle.
- Cause: GPUI's Windows `VSyncProvider` thread posts a frame request on every vblank, at 300 Hz on this display, even when nothing changed. This is upstream GPUI behaviour, and fixing it would mean patching GPUI. It does not threaten memory, but it is not zero.

### 5k-line diff scroll: PASS (smooth)

Changeset `cs-5`: 5,116 diff lines in 5,238 virtualised rows, with syntax tint, line numbers and hunk headers. Scrolled by 200 px per frame from top to bottom. Three release runs:

| Run | Frames | avg | p50 | p95 | p99 | max | frames > 33 ms |
|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | 525 | 5.31 ms | 5.97 | 6.63 | 6.94 | 7.18 | 0 |
| 2 | 525 | 5.32 ms | 5.96 | 6.66 | 6.98 | 7.31 | 0 |
| 3 | 525 | 5.30 ms | 5.95 | 6.63 | 6.89 | 7.19 | 0 |

- The slowest frame (7.3 ms) fits in a 120 Hz frame budget (8.3 ms) and well within 60 Hz (16.7 ms).
- The debug build (dependencies at opt-level 2) averaged 6.3 ms, p99 8.0, max 9.0.
- Caveats:
  - This measures frame-to-frame time on the UI thread with programmatic scrolling. Wheel and keyboard scrolling were checked by eye and in screenshots, not timed.
  - Long lines are truncated; there is no horizontal scroll.

### Terminal: PASS, with gaps listed below

Real ConPTY through `alacritty_terminal`, painted by our GPUI element. Verified by driving the window and reading screenshots.

The screenshots named below are in the spike session's scratchpad, under `shots/term/`. They are not committed to the repo.

| Area | Verified | Evidence |
|---|---|---|
| Shell start | PowerShell starts in the project dir or a session workspace | term/t1-t3 |
| Colours, cursor, alternate screen | Full-screen editors work | vim (msys, from Git for Windows): v1-v4; Microsoft Edit: e1-e3 |
| Resize | Grid and PTY resize; a full-screen editor reflows | e2-edit-resized, v3-vim-resized, r1, w1-w3 |
| Mouse reporting | Clicks reach the app in mouse mode | m1-m2 (Edit's menu and text) |
| Scrollback, selection, copy, paste | Wheel scrollback; drag selection; Ctrl+Shift+C / Ctrl+Shift+V. Bracketed paste when the app asks for it is unit-tested only | s1-s5, p1-p2 |
| Tabs | Tabs bound to directories; new tab, cycle, close; exit handling | k1-k5, x1-x3, n1-n4 |
| Take over | Opens a tab in the session's workspace | t1-session-terminal, t2-takeover |
| Toggle shortcut | Bound by physical key position: Ctrl+` on US, Ctrl+Ö on German | |

**Throughput:** `type` of a 14.8 MB file (200k coloured lines):
- in the shell's terminal: 6.72 s;
- in the default Windows console host: 5.37 s;
- about 3.5 s of CPU in driver-shell while streaming.

Output is coalesced to at most one repaint per 8 ms. GPUI repaints the whole window on each terminal frame.

**Gaps:**
- msys vim redraws after a resize only on the next key; Microsoft Edit redraws immediately.
- IME composition is not shown inline in the terminal.
- Focus in/out reporting and right-click paste were not verified.

## Verdict and the Qt question

On this machine, GPUI meets all four M1 shell criteria by a wide margin. Keep GPUI; do not start the Qt fallback.

Risks that could still change this:
1. **Upstream churn.** GPUI is pre-1.0. We pin a snapshot (`gpui-pre 0.3.12`) and a community component kit (`gpui-component 0.10.0`). Upgrading will cost real work, so plan to stay on the pin through M1.
2. **Idle CPU from vsync** (about 1.5% of one core). Acceptable for now, but a battery-powered laptop will notice. Fixing it means a GPUI patch or an upstream change.
3. **Startup headroom with the real core.** About 300 ms is warm on fast hardware. A slower machine, a true cold start, or core round trips could approach 500 ms. Measure again once the core is wired in.
4. **Accessibility.** GPUI does not expose a UI Automation tree to screen readers; Qt does. This was not tested here. If accessibility becomes a requirement, it is the strongest argument for Qt.

## Web panels

Plugin UIs (MCP Apps) run in WebView2. The question was whether to dock them inside the GPUI window or to open each in its own window.

**Decision: dock them.** The web view is a WebView2 child window inside the GPUI window (`wry` `build_as_child`). It sits in a dock on the right or at the bottom, with tabs. Any tab can pop out into its own GPUI window, which reparents the same web view, and dock back. The separate-windows fallback was not needed. The evidence is below.

Measured on the same machine and the same release build against the mock core. The screenshots and bridge logs are in this session's scratchpad under `shots/a1` to `shots/a5`; they are not committed.

### How it works

- **Lazy.** No WebView2 code runs until a panel opens. With `--probe-startup` and `--panel`, the app reaches its content frame and quits before any `msedgewebview2.exe` exists.
- **Three documents, three origins.**
  - The host page is `https://drv.host/host.html`. It is served from the custom `drv` scheme, which `with_https_scheme` maps to `https://drv.<host>/`. Only this page can talk to the shell.
  - The proxy is `https://drv.p-<plugin>/proxy.html`, a sandboxed iframe that is served with the panel's CSP header. It writes the panel HTML into a child iframe (`sandbox="allow-scripts allow-same-origin allow-forms"`).
  - Each plugin therefore gets its own origin. Two plugins' panels cannot read each other's storage.
- **Bridge.** The panel and the proxy exchange JSON-RPC over `postMessage`. The host page forwards to native IPC only messages that come from its own proxy window, tagged with a per-page token. Everything else is logged as `rejected`.
  - The shell implements the MCP Apps host side, protocol `2026-01-26`:
    - `ui/initialize` with the host context: theme, style variables, locale, time zone, dimensions, platform;
    - `tools/call` and `resources/read`, sent through `CoreClient` with the tab's own plugin id;
    - the notifications `tool-input`, `tool-result`, `size-changed` and `host-context-changed`, plus `ui/resource-teardown` on close;
    - `ui/message`, `ui/open-link` and `notifications/message` (logging).
  - `ui/message` becomes a **draft** in the prompt of the current session and is never sent. A notice says which plugin offered it.
  - `ui/open-link` asks the user first, in an "Open link?" dialog.
- **Placement.** Each frame, a GPUI canvas reports the dock's bounds in physical pixels. The web view is moved only when the bounds change, so window resizes, dock resizes, dock side, tab switches, terminal toggles and DPI changes all go through one path. The size change is debounced into `size-changed`. A theme change sets the web view's theme and background and sends `host-context-changed`.
- **Z-order.** A native child window always paints above GPUI. The shell handles each kind of overlay as follows:
  - Dialogs, sheets and the command palette: the web view is hidden while one is open, and the dock shows "<panel> is hidden while the dialog is open."
  - Notifications: they move left of a right-hand dock while a web view is shown.
  - The dock's own tooltips: they draw in the dock header, not over the page.
- **Pop-out.** The panel moves into its own window titled "<panel> - Agentic Driver", with Reload and Dock back. Closing that window docks the panel back instead of destroying it.
- **Reload.** `panel.reload` (or the Reload button or palette entry) reloads in place, keeping the dock side and the pop-out state.
- **Failure.** A crashed WebView2 process marks the tab failed, with Reload. A panel that navigates its own frame away is restored, at most 3 times, after which the tab fails.

### Measurements

| | Processes | WebView2 working set / private | Whole tree working set / private | Idle CPU, whole tree (% of one core) |
|---|---:|---:|---:|---:|
| No panel | 1 | none | 66 MB / 99 MB | 0.8-2.1 % |
| Static panel (bridge test), docked | 8 (7 WebView2) | 372 MB / 162 MB | 445 MB / 263 MB | 1.9 % |
| WebGL panel, animating | 8 | 435 MB / 245 MB | 509 MB / 346 MB | 21 % (the GPU and renderer processes drawing the animation) |

- **Startup with no panel: zero cost.** `content_frame` had a median of 300 ms over 5 runs without `--panel` and 304 ms over 5 runs with `--panel`. Both match the 300 ms baseline above. No WebView2 process was started in either case.
- **Opening a panel** (release build, warm WebView2 runtime): the web view is ready 209-217 ms after the panel opens, and the panel's `ui/initialize` arrives 267-271 ms after (3 runs).
- **The WebView2 processes:** browser, crashpad, GPU, two utility processes and two renderers (host page and panel).
  - The processes use the profile in `<data-dir>\webview2`, so they are isolated with the rest of the data dir.
  - None are left 2.5 s after the shell exits.
- Working set counts shared pages once per process, so the tree's working-set total overstates real use. Private bytes are the better figure.

**Idle CPU fix.** The first measurement had the shell process at 5.9 % of one core with a static panel docked, and 3.3 % with the dock hidden. A render counter showed GPUI re-rendered nothing while idle; the time was on the main thread.

The cause is GPUI's vsync thread. It calls `RedrawWindow(RDW_INVALIDATE)` on its windows on every vblank, 300 times a second here. Without `WS_CLIPCHILDREN`, that also invalidated WebView2's child windows, whose paint messages run on our UI thread.

The shell now sets `WS_CLIPCHILDREN` on any window that gets a web view (`clip_children` in `panels/web.rs`). Idle CPU with a docked static panel dropped to the no-panel baseline: 0.6-1.9 % for the shell. Docking, the palette over the dock, pop-out, resizing the pop-out, docking back, hiding and showing the dock, and the bottom dock were re-shot after the change (`shots/a5`).

### Verified by screenshot

| What | Screenshot |
|---|---|
| Docked right, dark theme | a2/01-docked-dark, a5/01-docked |
| Docked right, light theme | a3/01-docked-light, a4/03-webgl-light |
| Palette over the dock (the web view is hidden) | a2/03-palette-over-panel, a4/04-webgl-palette, a5/02-palette-over-panel |
| Open-link dialog over the dock | a3/t045, a3/t06 |
| Notification moved left of the dock | a3/t03 |
| Terminal open, then closed (the web view re-placed) | a2/04-terminal-open, a2/05-terminal-closed |
| Popped out; the pop-out resized; docked back | a2/06-09, a5/03-06 |
| Bottom dock; bottom dock after a reload | a2/10-bottom-dock, a2/11-bottom-after-reload, a5/09-bottom |
| Main window resized to 1100x760 | a2/12-resized |
| Dock hidden and shown again | a5/07-dock-hidden, a5/08-dock-shown |
| `ui/message` as a draft in the session prompt, not sent | a4/01-session-draft, a4/02-session-after |
| WebGL (three.js torus knot) and the WebGPU probe ("device ok") | a4/03-webgl-light |

### Security: what is verified and what is assumed

**Verified at run time** by the bridge-test panel's self test (`--panel-selftest`). Each line is a PASS in `shots/a4/bridge.jsonl`:

- **CSP `connect-src`:**
  - a fetch to the declared `https://example.com` is allowed;
  - fetches to the undeclared `https://example.org`, to `file:///C:/Windows/win.ini` and to the shell's own `https://drv.host` origin are blocked.
- **CSP `frame-src` and the native frame filter:** a nested iframe to `example.com` is blocked. The native `FrameNavigationStarting` filter also logs `blocked frame-nav`.
- **`window.open`** returns null, because the new-window handler denies it.
- **Top-level navigation** throws `SecurityError`, because the sandbox has no `allow-top-navigation`.
- **A panel navigating its own frame away** is cancelled natively, and the host restores the panel.
- **Bridge bypass:**
  - native IPC is not exposed inside the panel frame;
  - a `postMessage` from the panel window straight to the host page is rejected and logged.
- **`tools/call`:**
  - the plugin's own tool works;
  - a model-only tool is refused (-32000);
  - another plugin's tool is refused (-32602).
- **`resources/read`:** the plugin's own resource works; another plugin's resource is refused.
- **`ui/message`** becomes a draft. The screenshot shows it unsent.
- **`ui/open-link`** asks the user first. The decline path was verified; the self test declines after 4 s.

**Verified by unit tests:**
- the shell builds the CSP itself from the declared domains and drops bad sources (`panels/csp.rs`);
- the custom scheme serves only the host page and the proxy, and refuses paths outside them and `file:` URIs (`panels/mod.rs`);
- bridge sequencing: nothing is sent before `initialize`, and nothing after teardown (`panels/bridge.rs`);
- the frame navigation allow-list.

**Assumed (set in code, not tested by an attack):**
- **DevTools exist only in debug builds** (`with_devtools(cfg!(debug_assertions))`). Browser accelerator keys and default context menus also exist only in debug builds.
- **Settings and handlers that are off or deny:**
  - file drop (`SetAllowExternalDrop(false)`);
  - host objects, autofill, password saving, status bar, pinch zoom and swipe navigation;
  - every permission request;
  - every download.
- **Tool and resource scoping in the real core.** The refusals above came from the mock core, which mirrors the core gateway's checks. The shell always sends the tab's own plugin id, but enforcement belongs to the core.
- **The open-link accept path** (opening the default browser). It was not run, so that it would not open the user's browser.
- **A DPI change while running.** This is the same placement path as a resize, but there was only one display to test on.
- **WebView2's own process sandbox.**

### Gaps

- The dock hides the web view under dialogs, sheets and the palette. A GPUI popup menu from the main area that reaches into the dock's rectangle would still draw under the page. None does today.
- `tool-input` and `tool-result` are unit-tested only. The mock core never emits a model-side tool result for a panel.
- WebView2 costs about 160 MB of private memory for the first panel. Panels share one browser process, so later panels should cost mainly one renderer each; this was not measured with several panels.
