//! App-data layout (spec "Storage layout") and socket naming.
//!
//! The root is `DRIVER_DATA_DIR`, else `<local data dir>/agentic-driver`: on Windows
//! `%LOCALAPPDATA%\agentic-driver` (not the roaming profile: the event log and the
//! worktrees are machine-local), on Linux `$XDG_DATA_HOME/agentic-driver` (default
//! `~/.local/share/agentic-driver`), on macOS `~/Library/Application Support/agentic-driver`.
//!
//! ```text
//! <root>/
//!   core.token                    caller token of the running core (user-only)
//!   projects.toml                 registry: checkout path -> project id
//!   logs/core.log                 core log (`DRIVER_LOG`; rotated at 10 MB to core.log.1)
//!   projects/<project-id>/
//!     events.db                   SQLite event log + session/changeset/inbox state
//!     agreement.toml              working agreement (user-only)
//!     sessions/<session-id>/      generated per-session files (MCP config with the
//!                                 bridge secret, CLI settings; user-only)
//!     spill/<short-id>/           gateway results over the project's size limit; the
//!                                 session may read them; removed when it finishes
//!     plugin-approvals.toml       approved plugin commands/capabilities (user-only,
//!                                 tamper-checked like agreement.toml)
//!     plugin-logs/<name>.log      stderr of each plugin server
//!     removed-plugins/<name>-<t>/ plugin folders moved out by `plugin.remove`
//!     connections.toml            the project's external MCP servers and switches for
//!                                 global ones (user-only, tamper-checked)
//!     mcp-cache/<name>.json       last tool list of each external MCP server
//!     mcp-logs/<name>.log         stderr of each stdio MCP server
//!   connections.toml              global external MCP servers (user-only)
//!   blobs/<sha256>.<ext>          images sent with messages or found in tool results,
//!                                 one file per content (events carry the hash)
//!   library/plugins/<name>/       the personal plugin library (user-only)
//!   wt/<project-id>/<short-id>/   implementer worktrees; `<short-id>` is the session id's
//!                                 first 12 alphanumerics (short paths stay clear of
//!                                 Windows MAX_PATH)
//! ```

use std::path::{Path, PathBuf};

use driver_proto::transport::{default_socket_name, DATA_DIR_ENV, SOCKET_ENV};
use driver_proto::ProjectId;

/// Root of the app data.
#[derive(Clone, Debug)]
pub struct AppPaths {
    pub root: PathBuf,
}

impl AppPaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        AppPaths { root: root.into() }
    }

    /// `DRIVER_DATA_DIR`, else `dirs::data_local_dir()/agentic-driver`.
    pub fn default_root() -> PathBuf {
        if let Ok(d) = std::env::var(DATA_DIR_ENV) {
            if !d.is_empty() {
                return PathBuf::from(d);
            }
        }
        dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("agentic-driver")
    }

    pub fn registry_file(&self) -> PathBuf {
        self.root.join("projects.toml")
    }
    pub fn project_dir(&self, id: &ProjectId) -> PathBuf {
        self.root.join("projects").join(id.as_str())
    }
    pub fn events_db(&self, id: &ProjectId) -> PathBuf {
        self.project_dir(id).join("events.db")
    }
    pub fn agreement_file(&self, id: &ProjectId) -> PathBuf {
        self.project_dir(id).join("agreement.toml")
    }
    /// The project's worktree area (`<root>/wt/<project-id>`); every directory in it
    /// belongs to this project.
    pub fn worktrees_dir(&self, id: &ProjectId) -> PathBuf {
        self.root.join("wt").join(id.as_str())
    }
    /// A session's worktree: `<root>/wt/<project-id>/<short-id>`.
    pub fn worktree(&self, id: &ProjectId, session: &str) -> PathBuf {
        self.worktrees_dir(id).join(short_session_dir(session))
    }
    /// Generated per-session files (MCP config, CLI settings).
    pub fn session_dir(&self, id: &ProjectId, session: &str) -> PathBuf {
        self.project_dir(id).join("sessions").join(session)
    }
    /// The project's spill area (one directory per session).
    pub fn spill_root(&self, id: &ProjectId) -> PathBuf {
        self.project_dir(id).join("spill")
    }
    /// Gateway results of one session that were too large for its context.
    pub fn spill_dir(&self, id: &ProjectId, session: &str) -> PathBuf {
        self.spill_root(id).join(short_session_dir(session))
    }
    pub fn plugin_approvals(&self, id: &ProjectId) -> PathBuf {
        self.project_dir(id).join("plugin-approvals.toml")
    }
    pub fn plugin_logs(&self, id: &ProjectId) -> PathBuf {
        self.project_dir(id).join("plugin-logs")
    }
    pub fn removed_plugins(&self, id: &ProjectId) -> PathBuf {
        self.project_dir(id).join("removed-plugins")
    }
    /// Image blobs (`<root>/blobs`).
    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs")
    }
    /// The personal plugin library.
    pub fn library_dir(&self) -> PathBuf {
        self.root.join("library").join("plugins")
    }
    /// Global external MCP servers (`connections.toml`).
    pub fn connections_global(&self) -> PathBuf {
        self.root.join("connections.toml")
    }
    /// The project's external MCP servers (tamper-checked).
    pub fn connections_file(&self, id: &ProjectId) -> PathBuf {
        self.project_dir(id).join("connections.toml")
    }
    /// Cached tool lists of the project's external MCP servers.
    pub fn mcp_cache(&self, id: &ProjectId) -> PathBuf {
        self.project_dir(id).join("mcp-cache")
    }
    /// stderr of the project's stdio MCP servers.
    pub fn mcp_logs(&self, id: &ProjectId) -> PathBuf {
        self.project_dir(id).join("mcp-logs")
    }
    pub fn is_inside(&self, p: &Path) -> bool {
        crate::util::relative_to(&p.to_string_lossy(), &self.root.to_string_lossy()).is_some()
    }
}

/// Directory name of a session's worktree: the first 12 ASCII alphanumerics of its id
/// (a UUID gives 48 random bits, so two sessions of one project do not collide).
pub fn short_session_dir(session: &str) -> String {
    let s: String = session
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect();
    if s.is_empty() {
        "s".to_string()
    } else {
        s
    }
}

/// `DRIVER_SOCKET`, else `agentic-driver-core-<user>`.
pub fn default_socket() -> String {
    match std::env::var(SOCKET_ENV) {
        Ok(s) if !s.is_empty() => s,
        _ => default_socket_name(&crate::util::user_name()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_worktree_paths() {
        let paths = AppPaths::new("/data");
        let pid = ProjectId::new("p-3f9a1b2c4d5e");
        let wt = paths.worktree(&pid, "0f8c1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b");
        assert_eq!(
            crate::util::slash(&wt),
            "/data/wt/p-3f9a1b2c4d5e/0f8c1a2b3c4d"
        );
        assert!(wt.starts_with(paths.worktrees_dir(&pid)));
        assert_eq!(short_session_dir("s1"), "s1");
        assert_eq!(short_session_dir("--"), "s");
    }
}
