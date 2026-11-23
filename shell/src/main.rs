// Release builds are a GUI app (no console window); debug builds keep the console for logs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod actions;
mod app;
mod assets;
mod core;
mod model;
mod panels;
mod startup;
mod store;
mod terminal;
mod ui_state;
mod views;

use std::sync::Arc;
use std::time::Instant;

use gpui_kit::*;

use crate::core::mock::{MockCore, MockOptions};
use crate::core::real::{RealCore, RealOptions};

const HELP: &str = "driver-shell [--socket NAME] [--data-dir DIR] [--theme dark|light] [--mock]

  --socket NAME    core socket (default: DRIVER_SOCKET, else the per-user default)
  --data-dir DIR   core data dir for a core this window starts (default: DRIVER_DATA_DIR,
                   else the per-user app-data dir); also where the caller token is read
  --theme T        force dark or light instead of following the OS
  --mock           use the built-in fake core (UI work, no driver-core needed)

Web panels (testing):
  --panel P/ID     open plugin P's panel ID on start (e.g. bridge-test/main)
  --panel-popout   show that panel in its own window
  --panel-log F    append the panel bridge log to F (JSON lines)
  --panel-selftest ask the bridge-test panel to run its checks

The shell connects to a running core, or starts driver-core (found next to this executable,
then DRIVER_CORE, then the repository's target-core build).";

/// Command-line options. Most exist to drive the app into a given state for screenshots and
/// measurements; a normal start needs none.
#[derive(Clone, Debug, Default)]
pub struct Opts {
    /// Use the built-in fake core instead of `driver-core` (UI work, screenshots).
    pub mock: bool,
    /// Initial view: board | sessions | session:<id> | review-queue | review:<id> | inbox | welcome | settings | agreement
    pub view: Option<String>,
    /// Force a theme instead of following the OS: dark | light
    pub theme: Option<String>,
    /// Open a dialog on start: new-card | edit-card | start-session | delete-card | git-refusal
    pub dialog: Option<String>,
    /// Open the terminal pane on start.
    pub terminal: bool,
    /// Command line to type into the first terminal tab after start (e.g. "vim Cargo.toml").
    pub term_cmd: Option<String>,
    /// Take over the session shown by --view session:<id> on start.
    pub takeover: bool,
    /// Show the session from --view session:<id> as Trails.
    pub trails: bool,
    /// Print time to first frame and exit (see SPIKE.md).
    pub probe_startup: bool,
    pub exit_after_ms: Option<u64>,
    /// Scroll the open review diff top to bottom and print frame timings.
    pub scroll_test: bool,
    pub size: Option<(f32, f32)>,
    pub live: bool,
    pub first_start: bool,
    /// Mock: open projects with an empty board (reverse-mode prompt).
    pub empty_board: bool,
    pub long_transcript: Option<usize>,
    /// Core socket (overrides `DRIVER_SOCKET`); passed on to a core this shell starts.
    pub socket: Option<String>,
    /// Core data dir (overrides `DRIVER_DATA_DIR`) for a core this shell starts and for
    /// finding its caller token.
    pub data_dir: Option<std::path::PathBuf>,
    /// Open a web panel on start: `<plugin>/<panel id>`.
    pub panel: Option<String>,
    /// Show the `--panel` panel popped out.
    pub panel_popout: bool,
    /// Append the panel bridge log (JSON lines) to this file.
    pub panel_log: Option<std::path::PathBuf>,
    /// Tell panels to run their self test (`hostContext.driver.selftest`).
    pub panel_selftest: bool,
}

impl Global for Opts {}

impl Opts {
    fn parse() -> Self {
        let mut o = Opts { live: true, ..Default::default() };
        let mut args = std::env::args().skip(1);
        while let Some(a) = args.next() {
            match a.as_str() {
                "--mock" => o.mock = true,
                "--view" => o.view = args.next(),
                "--theme" => o.theme = args.next(),
                "--dialog" => o.dialog = args.next(),
                "--terminal" => o.terminal = true,
                "--term-cmd" => {
                    o.term_cmd = args.next();
                    o.terminal = true;
                }
                "--takeover" => o.takeover = true,
                "--trails" => o.trails = true,
                "--probe-startup" => o.probe_startup = true,
                "--exit-after" => o.exit_after_ms = args.next().and_then(|v| v.parse().ok()),
                "--scroll-test" => o.scroll_test = true,
                "--size" => {
                    o.size = args.next().and_then(|v| {
                        let (w, h) = v.split_once('x')?;
                        Some((w.parse().ok()?, h.parse().ok()?))
                    })
                }
                "--no-live" => o.live = false,
                "--first-start" => o.first_start = true,
                "--empty-board" => o.empty_board = true,
                "--long-transcript" => o.long_transcript = args.next().and_then(|v| v.parse().ok()),
                "--socket" => o.socket = args.next(),
                "--data-dir" => o.data_dir = args.next().map(Into::into),
                "--panel" => o.panel = args.next(),
                "--panel-popout" => o.panel_popout = true,
                "--panel-log" => o.panel_log = args.next().map(Into::into),
                "--panel-selftest" => o.panel_selftest = true,
                "--help" | "-h" => {
                    println!("{}", HELP);
                    std::process::exit(0);
                }
                other => eprintln!("driver-shell: ignoring unknown argument {other}"),
            }
        }
        o
    }
}

fn main() {
    let started = Instant::now();
    let opts = Opts::parse();
    if opts.probe_startup {
        startup::probe_mark("main", started);
    }
    let core: Arc<dyn crate::core::CoreClient> = if opts.mock {
        Arc::new(MockCore::new(MockOptions {
            live: opts.live,
            pace: 1.0,
            long_transcript: opts.long_transcript,
            first_start: opts.first_start,
            empty_board: opts.empty_board,
        }))
    } else {
        Arc::new(RealCore::new(RealOptions { socket: opts.socket.clone(), data_dir: opts.data_dir.clone() }))
    };

    gpui_kit::application().with_assets(assets::AppAssets).run(move |cx| {
        if opts.probe_startup {
            startup::probe_mark("app_ready", started);
        }
        gpui_kit::init(cx);
        actions::bind_keys(cx);
        terminal::init(cx);
        cx.set_global(opts.clone());
        cx.on_action(|_: &actions::Quit, cx| cx.quit());
        // Diagnostics: DRIVER_KEYLOG=<file> appends every resolved keystroke with its action and
        // the key contexts it was dispatched in (which view had the keyboard).
        if let Some(path) = std::env::var_os("DRIVER_KEYLOG") {
            cx.observe_keystrokes(move |ev, window, cx| {
                use std::io::Write;
                let contexts: Vec<String> = ev.context_stack.iter().map(|c| format!("{c:?}")).collect();
                let line = format!(
                    "{} -> {} | focused: {} | contexts: {}\n",
                    ev.keystroke.unparse(cx.platform_info().os),
                    ev.action.as_ref().map(|a| a.name()).unwrap_or("-"),
                    window.focused(cx).is_some(),
                    contexts.join(" > "),
                );
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                    let _ = f.write_all(line.as_bytes());
                }
            })
            .detach();
        }

        // The real core's runs remember window placement and the last view; the mock never does.
        let prefs = ui_state::UiPrefs::load(!opts.mock, opts.data_dir.as_deref());
        let window_bounds = match opts.size {
            Some((w, h)) => WindowBounds::Windowed(Bounds::centered(None, size(px(w), px(h)), cx)),
            None => prefs
                .restore_bounds(cx)
                .unwrap_or_else(|| WindowBounds::Windowed(Bounds::centered(None, size(px(1440.), px(900.)), cx))),
        };
        cx.set_global(prefs);
        let options = WindowOptions {
            window_bounds: Some(window_bounds),
            titlebar: Some(TitlebarOptions { title: Some("Agentic Driver".into()), ..Default::default() }),
            window_min_size: Some(size(px(900.), px(560.))),
            ..Default::default()
        };
        let core = core.clone();
        gpui_kit::open_window(options, cx, move |window, cx| cx.new(|cx| app::Workspace::new(core, started, window, cx)))
            .expect("failed to open the main window");
        if opts.probe_startup {
            startup::probe_mark("window_open", started);
        }
        cx.activate(true);
    });
}
