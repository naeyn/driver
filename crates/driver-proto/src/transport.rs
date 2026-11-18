//! How a client finds and talks to the core.
//!
//! * **Socket name.** By default the core listens on a per-user local socket named
//!   `agentic-driver-core-<user>` where `<user>` is the login name reduced to
//!   `[A-Za-z0-9_-]` (see [`default_socket_name`]). On Windows that is the named pipe
//!   `\\.\pipe\agentic-driver-core-<user>`; on Linux an abstract unix socket of that
//!   name; on macOS and other unixes without an abstract namespace the socket file
//!   `/tmp/agentic-driver-core-<user>` (what `interprocess`' namespaced names map to).
//!   A test or a second instance passes another name with `--socket <name>` or the
//!   environment variable [`SOCKET_ENV`]. A name containing a path separator is taken
//!   as a socket file path.
//! * **Framing.** One JSON-RPC 2.0 message per line, UTF-8, `\n` terminated.
//! * **Single instance.** `driver-core serve` first tries to connect to its socket and
//!   exits with status 3 ([`EXIT_ALREADY_RUNNING`]) if a core answers there.
//! * **Startup by the shell.** If connecting fails, the shell starts
//!   `driver-core serve` (detached, no console window) and retries for a few seconds.

/// Environment variable that overrides the socket name for both core and clients.
pub const SOCKET_ENV: &str = "DRIVER_SOCKET";

/// Environment variable that overrides the app-data directory (tests use it).
pub const DATA_DIR_ENV: &str = "DRIVER_DATA_DIR";

/// Prefix of the default socket name.
pub const SOCKET_PREFIX: &str = "agentic-driver-core";

/// File in the app-data root that holds the caller token of the running core. The core
/// writes a new random token there at every start (user-only permissions). A client
/// that sends it in `initialize` is a user client; see [`crate::methods::InitializeAuth`].
pub const TOKEN_FILE: &str = "core.token";

/// Environment variable through which the core hands the per-session secret to the
/// `mcp-bridge` it configures for a backend process.
pub const BRIDGE_SECRET_ENV: &str = "DRIVER_BRIDGE_SECRET";

/// The token file inside an app-data root (`<data_dir>/core.token`).
pub fn token_file(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join(TOKEN_FILE)
}

/// Exit status of `driver-core serve` when another core already owns the socket.
pub const EXIT_ALREADY_RUNNING: i32 = 3;

/// The default socket name for a login name: `agentic-driver-core-<user>`, with every
/// character outside `[A-Za-z0-9_-]` replaced by `_`.
pub fn default_socket_name(user: &str) -> String {
    let clean: String = user
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(
        "{SOCKET_PREFIX}-{}",
        if clean.is_empty() {
            "user".into()
        } else {
            clean
        }
    )
}
