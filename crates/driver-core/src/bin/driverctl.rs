//! `driverctl`: call any core method from the command line and watch notifications.
//!
//! ```text
//! driverctl call project.open '{"path":"C:/src/app"}'
//! driverctl call card.create '{"project_id":"p-…","title":"Fix the login bug"}'
//! driverctl tail --events
//! driverctl methods
//! ```
//!
//! It authenticates as a user client with the caller token in `<data dir>/core.token`
//! (see `--data-dir` and docs/RPC.md §1).

use clap::{Parser, Subcommand};
use driver_core::client::{Client, ClientError};
use driver_core::paths::default_socket;
use driver_proto::methods::{Subscribe, SubscribeParams};
use driver_proto::{ProjectId, SessionId};
use serde_json::Value;

#[derive(Parser)]
#[command(
    name = "driverctl",
    version,
    about = "Call Agentic Driver core methods"
)]
struct Cli {
    /// Socket name (default: DRIVER_SOCKET, else agentic-driver-core-<user>).
    #[arg(long, global = true)]
    socket: Option<String>,
    /// App-data dir holding the core's caller token `core.token` (default:
    /// DRIVER_DATA_DIR, else the local app-data dir; the data dir the core reports in
    /// `initialize` is tried next).
    #[arg(long, global = true)]
    data_dir: Option<std::path::PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Call a method; prints the result as JSON. Exit code 2 on an RPC error.
    Call {
        method: String,
        /// Params as JSON (default `{}`); `-` reads stdin.
        params: Option<String>,
        /// Keep printing notifications after the result (subscribes first).
        #[arg(long)]
        follow: bool,
    },
    /// Print notifications as JSON lines until the core exits.
    Tail {
        /// Include event-log entries.
        #[arg(long)]
        events: bool,
        /// Only these projects.
        #[arg(long = "project")]
        projects: Vec<String>,
        /// Only events of these sessions.
        #[arg(long = "session")]
        sessions: Vec<String>,
    },
    /// List method and notification names.
    Methods,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let socket = cli.socket.unwrap_or_else(default_socket);
    let _ = DATA_DIR.set(cli.data_dir);
    let code = match cli.command {
        Command::Methods => {
            println!("methods:");
            for m in driver_proto::methods::ALL {
                println!("  {m}");
            }
            println!("notifications:");
            for n in driver_proto::notifications::ALL {
                println!("  {n}");
            }
            0
        }
        Command::Call {
            method,
            params,
            follow,
        } => call(&socket, &method, params, follow).await,
        Command::Tail {
            events,
            projects,
            sessions,
        } => {
            let sub = SubscribeParams {
                project_ids: (!projects.is_empty())
                    .then(|| projects.into_iter().map(ProjectId::new).collect()),
                events,
                session_ids: (!sessions.is_empty())
                    .then(|| sessions.into_iter().map(SessionId::new).collect()),
            };
            tail(&socket, sub).await
        }
    };
    std::process::exit(code);
}

static DATA_DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();

async fn connect(socket: &str) -> Result<Client, i32> {
    let data_dir = DATA_DIR.get().cloned().flatten();
    match Client::connect_user(socket, "driverctl", data_dir.as_deref()).await {
        Ok((c, _)) => Ok(c),
        Err(ClientError::Io(e)) => {
            eprintln!("driverctl: no core on {socket}: {e}");
            Err(1)
        }
        Err(e) => {
            eprintln!("driverctl: {e}");
            Err(1)
        }
    }
}

async fn call(socket: &str, method: &str, params: Option<String>, follow: bool) -> i32 {
    let text = match params.as_deref() {
        Some("-") => {
            let mut s = String::new();
            if let Err(e) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut s) {
                eprintln!("driverctl: cannot read stdin: {e}");
                return 1;
            }
            s
        }
        Some(p) => p.to_string(),
        None => "{}".to_string(),
    };
    let params: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("driverctl: params are not JSON: {e}");
            return 1;
        }
    };
    let c = match connect(socket).await {
        Ok(c) => c,
        Err(code) => return code,
    };
    let notes = if follow {
        if let Err(e) = c
            .call::<Subscribe>(SubscribeParams {
                events: true,
                ..Default::default()
            })
            .await
        {
            eprintln!("driverctl: subscribe failed: {e}");
        }
        c.take_notifications()
    } else {
        None
    };
    let code = match c.call_value(method, params).await {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            0
        }
        Err(ClientError::Rpc(e)) => {
            let v = serde_json::to_value(&e).unwrap_or_default();
            eprintln!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            2
        }
        Err(e) => {
            eprintln!("driverctl: {e}");
            1
        }
    };
    if let Some(mut rx) = notes {
        while let Some(n) = rx.recv().await {
            println!("{}", serde_json::to_string(&n).unwrap_or_default());
        }
    }
    code
}

async fn tail(socket: &str, sub: SubscribeParams) -> i32 {
    let c = match connect(socket).await {
        Ok(c) => c,
        Err(code) => return code,
    };
    let Some(mut rx) = c.take_notifications() else {
        return 1;
    };
    if let Err(e) = c.call::<Subscribe>(sub).await {
        eprintln!("driverctl: subscribe failed: {e}");
        return 1;
    }
    while let Some(n) = rx.recv().await {
        println!("{}", serde_json::to_string(&n).unwrap_or_default());
    }
    0
}
