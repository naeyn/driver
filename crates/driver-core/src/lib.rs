//! Headless core of Agentic Driver.
//!
//! The binary `driver-core` (see `main.rs`) runs [`server::run`]; `driverctl` and the
//! `mcp-bridge` subcommand use [`client::Client`]. Integration tests start the server
//! in-process with a fake backend.
//!
//! Module map:
//! * [`server`], [`transport`], [`client`], [`notify`]: JSON-RPC over a local socket;
//!   [`auth`]: caller roles (token file, bridge secrets).
//! * [`app`]: shared state of a running core; [`handlers`]: one function per method.
//! * [`inbox`]: things that need the user.
//! * [`project`], [`board`], [`agreement`], [`store`]: per-project state on disk.
//! * [`adapter`]: backend adapters (Claude Code, fake) behind one trait.
//! * [`sessions`]: one actor per session driving an adapter.
//! * [`permissions`], [`bridge`]: permission routing; the bridge also serves the
//!   `driver` gateway tool.
//! * [`gateway`]: the tool registry behind the `driver` tool (find / describe / call),
//!   token accounting and the result budget; [`usage`]: the usage summary over it.
//! * [`plugins`]: project plugins (`.driver/plugins/<name>/`): detection, approval,
//!   MCP server processes, the plugin library and panels.
//! * [`review`]: the git boundary (worktrees, diffs, merges) and the review flow.
//! * [`cleanup`]: startup reconciliation and retention.
//! * [`logging`]: stderr and the log file (`DRIVER_LOG`).

pub mod adapter;
pub mod agreement;
pub mod app;
pub mod audit;
pub mod auth;
pub mod awake;
pub mod blobs;
pub mod board;
pub mod bridge;
pub mod btw;
pub mod cleanup;
pub mod client;
pub mod connections;
pub mod diffutil;
pub mod error;
pub mod gateway;
pub mod handlers;
pub mod inbox;
pub mod limits;
pub mod logging;
pub mod manage;
pub mod notify;
pub mod paths;
pub mod permissions;
pub mod plan;
pub mod plugins;
pub mod procs;
pub mod project;
pub mod questions;
pub mod quick;
pub mod review;
pub mod secrets;
pub mod server;
pub mod settle;
pub mod sessions;
pub mod store;
pub mod transport;
pub mod untrusted;
pub mod usage;
pub mod util;

pub use error::{CoreError, CoreResult};
