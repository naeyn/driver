//! `driver-core`: the headless core of Agentic Driver.
//!
//! * `driver-core serve [--socket NAME] [--data-dir DIR]` runs the JSON-RPC server
//!   (exit 3 when another core already serves the socket).
//! * `driver-core mcp-bridge --session ID [--socket NAME]` is the stdio MCP server the
//!   backend starts for permission prompts; it forwards them to the core.
//! * `driver-core --version`.
//!
//! `serve` logs to stderr and to `<data-dir>/logs/core.log` (filter: `DRIVER_LOG`,
//! default `info`; `DRIVER_LOG=debug` adds one line per RPC request).

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use driver_core::app::AppConfig;
use driver_core::logging;
use driver_core::paths::{default_socket, AppPaths};
use driver_core::server;
use driver_proto::SessionId;

#[derive(Parser)]
#[command(
    name = "driver-core",
    version,
    about = "Headless core of Agentic Driver"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the core (JSON-RPC over a local socket).
    Serve {
        /// Socket name (default: DRIVER_SOCKET, else agentic-driver-core-<user>).
        #[arg(long)]
        socket: Option<String>,
        /// App-data directory (default: DRIVER_DATA_DIR, else the per-user data dir).
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Offer the scripted `fake` backend (tests).
        #[arg(long)]
        enable_fake_backend: bool,
        /// Claude Code executable (default: DRIVER_CLAUDE_BIN, else `claude` on PATH).
        #[arg(long)]
        claude_bin: Option<PathBuf>,
    },
    /// Stdio MCP server that routes a backend's permission prompts to the core.
    McpBridge {
        #[arg(long)]
        session: String,
        #[arg(long)]
        socket: Option<String>,
    },
}

fn main() {
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let code = match cli.command {
        Command::Serve {
            socket,
            data_dir,
            enable_fake_backend,
            claude_bin,
        } => {
            let core_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("driver-core"));
            let cfg = AppConfig {
                socket: socket.unwrap_or_else(default_socket),
                data_dir: data_dir.unwrap_or_else(AppPaths::default_root),
                core_exe,
                enable_fake: enable_fake_backend,
                claude_bin,
            };
            // The data dir first (owner-only on unix), then the log file inside it.
            let _ = server::create_data_dir(&cfg.data_dir);
            match logging::init_serve(&cfg.data_dir) {
                Ok(file) => tracing::info!(
                    "driver-core {} (pid {}), log file {}",
                    env!("CARGO_PKG_VERSION"),
                    std::process::id(),
                    file.display()
                ),
                Err(e) => tracing::warn!("logging to stderr only: {e}"),
            }
            rt.block_on(server::run(cfg, true))
        }
        Command::McpBridge { session, socket } => {
            // stdout is the MCP channel: logs go to stderr only, and quietly.
            logging::init_stderr("warn");
            match rt.block_on(driver_core::bridge::run(
                SessionId::new(session),
                socket.unwrap_or_else(default_socket),
            )) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("mcp-bridge: {e:#}");
                    1
                }
            }
        }
    };
    // Do not wait for detached blocking tasks.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    std::process::exit(code);
}
