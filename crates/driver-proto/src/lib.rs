//! Wire contract between `driver-core` and its clients (the GPUI shell, `driverctl`,
//! the `mcp-bridge` subcommand).
//!
//! Everything here is plain serde data: no logic, no async, no I/O.
//!
//! # Transport
//!
//! The core listens on a local socket (a named pipe on Windows, a unix domain socket
//! elsewhere) and speaks JSON-RPC 2.0, one JSON object per line (`\n` terminated, UTF-8).
//! See [`transport`] for how a client finds the socket.
//!
//! # Shape of the API
//!
//! * Requests flow client → core. Every method has a marker type in [`methods`] that
//!   implements [`Method`], tying the method name to its params and result types.
//! * Notifications flow core → client after the client called [`methods::Subscribe`].
//!   Every notification has a marker type in [`notifications`] implementing
//!   [`NotificationMethod`].
//! * The first request of a connection should be [`methods::Initialize`], which
//!   checks [`PROTOCOL_VERSION`].
//!
//! # Stability
//!
//! Fields are only ever added. New optional fields use `#[serde(default)]` so older
//! payloads keep parsing. A breaking change bumps [`PROTOCOL_VERSION`].

pub mod agreement;
pub mod audit;
pub mod board;
pub mod diff;
pub mod event;
pub mod gateway;
pub mod ids;
pub mod inbox;
pub mod mcp;
pub mod methods;
pub mod notifications;
pub mod permission;
pub mod project;
pub mod question;
pub mod review;
pub mod rpc;
pub mod session;
pub mod transport;

pub use agreement::*;
pub use board::*;
pub use diff::*;
pub use event::*;
pub use gateway::*;
pub use ids::*;
pub use inbox::*;
pub use mcp::*;
pub use methods::Method;
pub use notifications::NotificationMethod;
pub use permission::*;
pub use project::*;
pub use question::*;
pub use review::*;
pub use rpc::{ErrorCode, Message, Notification, Request, RequestId, Response, RpcError};
pub use session::*;

/// Version of this wire contract. Client and core must agree on it exactly;
/// [`methods::Initialize`] fails with [`ErrorCode::VersionMismatch`] otherwise.
pub const PROTOCOL_VERSION: u32 = 1;

/// A point in time, RFC 3339 in UTC with millisecond precision, e.g.
/// `2026-11-16T14:47:00.123Z`. Strings in this format sort chronologically.
pub type Timestamp = String;
