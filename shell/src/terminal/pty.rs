//! A shell on a pseudo console (ConPTY on Windows), parsed by alacritty_terminal on its own
//! reader thread. The UI thread only locks the grid to paint and to apply selection or resize.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::tty;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};

/// Lines kept above the screen.
pub const SCROLLBACK: usize = 10_000;

/// Forwards terminal events from the reader thread to the UI.
#[derive(Clone)]
pub struct Listener(UnboundedSender<Event>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let _ = self.0.unbounded_send(event);
    }
}

/// Grid size in cells plus the cell size in pixels (programs may ask for both).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub cols: u16,
    pub rows: u16,
    pub cell_w: u16,
    pub cell_h: u16,
}

impl Default for GridSize {
    fn default() -> Self {
        Self { cols: 100, rows: 24, cell_w: 8, cell_h: 17 }
    }
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows as usize
    }
    fn screen_lines(&self) -> usize {
        self.rows as usize
    }
    fn columns(&self) -> usize {
        self.cols as usize
    }
}

impl From<GridSize> for WindowSize {
    fn from(s: GridSize) -> Self {
        WindowSize { num_lines: s.rows, num_cols: s.cols, cell_width: s.cell_w, cell_height: s.cell_h }
    }
}

pub type SharedTerm = Arc<FairMutex<Term<Listener>>>;

pub struct Pty {
    pub term: SharedTerm,
    sender: EventLoopSender,
    size: GridSize,
}

/// Program and arguments for an interactive shell, optionally running `cmd` first.
pub fn shell_command(cmd: Option<&str>) -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        // PowerShell 7 when installed, Windows PowerShell otherwise.
        let program = if on_path("pwsh.exe") { "pwsh.exe" } else { "powershell.exe" };
        let mut args = vec!["-NoLogo".to_string()];
        if let Some(cmd) = cmd {
            args.extend(["-NoExit".to_string(), "-Command".to_string(), cmd.to_string()]);
        }
        (program.to_string(), args)
    }
    #[cfg(not(windows))]
    {
        let program = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let args = match cmd {
            Some(cmd) => vec!["-c".to_string(), format!("{cmd}; exec \"{program}\"")],
            None => vec!["-l".to_string()],
        };
        (program, args)
    }
}

#[cfg(windows)]
fn on_path(exe: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(exe).is_file()))
        .unwrap_or(false)
}

impl Pty {
    /// Start a shell in `cwd`. Events (output ready, title, exit, clipboard) arrive on the
    /// returned receiver.
    pub fn spawn(cwd: &Path, cmd: Option<&str>, size: GridSize) -> std::io::Result<(Self, UnboundedReceiver<Event>)> {
        let (tx, rx) = unbounded();
        let listener = Listener(tx);
        let (program, args) = shell_command(cmd);
        let mut env = HashMap::new();
        env.insert("TERM".to_string(), "xterm-256color".to_string());
        env.insert("COLORTERM".to_string(), "truecolor".to_string());
        env.insert("TERM_PROGRAM".to_string(), "driver".to_string());
        let options = tty::Options {
            shell: Some(tty::Shell::new(program, args)),
            working_directory: Some(PathBuf::from(cwd)),
            drain_on_exit: true,
            env,
            #[cfg(windows)]
            escape_args: true,
        };
        let pty = tty::new(&options, size.into(), 0)?;
        let config = Config { scrolling_history: SCROLLBACK, ..Config::default() };
        let term = Arc::new(FairMutex::new(Term::new(config, &size, listener.clone())));
        let event_loop = EventLoop::new(term.clone(), listener, pty, true, false)?;
        let sender = event_loop.channel();
        event_loop.spawn();
        Ok((Self { term, sender, size }, rx))
    }

    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let _ = self.sender.send(Msg::Input(bytes.into()));
    }

    pub fn size(&self) -> GridSize {
        self.size
    }

    /// Resize the grid (reflowing it) and the pseudo console.
    pub fn resize(&mut self, size: GridSize) {
        if size == self.size {
            return;
        }
        self.size = size;
        self.term.lock().resize(size);
        let _ = self.sender.send(Msg::Resize(size.into()));
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Ends the reader thread; closing the pseudo console ends the shell and its children.
        let _ = self.sender.send(Msg::Shutdown);
    }
}
