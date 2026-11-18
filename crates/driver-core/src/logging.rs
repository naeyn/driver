//! Logging: stderr, plus `<data-dir>/logs/core.log` for `serve`.
//!
//! The filter is `DRIVER_LOG` (`tracing` EnvFilter syntax, e.g. `debug` or
//! `info,driver_core::rpc=debug`), else `info,driver_git=warn`; it applies to both
//! outputs. Each RPC request is logged at debug under the target [`RPC_TARGET`]. The
//! file is appended to; at start a file over [`ROTATE_BYTES`] becomes `core.log.1`
//! (replacing the previous one).

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter, Layer};

/// Environment variable with the log filter.
pub const LOG_ENV: &str = "DRIVER_LOG";
/// Target of the per-request lines (method, role, duration, error code).
pub const RPC_TARGET: &str = "driver_core::rpc";
/// Size at which the log file is rotated at start.
pub const ROTATE_BYTES: u64 = 10 * 1024 * 1024;

/// `<data-dir>/logs/core.log`.
pub fn log_file(data_dir: &Path) -> PathBuf {
    data_dir.join("logs").join("core.log")
}

fn filter(default: &str) -> EnvFilter {
    EnvFilter::try_from_env(LOG_ENV)
        .unwrap_or_else(|_| EnvFilter::new(format!("{default},driver_git=warn")))
}

/// Stderr only (the mcp-bridge: its stdout is the MCP channel).
pub fn init_stderr(default: &str) {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter(default))
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

/// `serve`: stderr and the log file. Returns the file, or why it could not be opened
/// (logging then goes to stderr only).
pub fn init_serve(data_dir: &Path) -> Result<PathBuf, String> {
    let path = log_file(data_dir);
    let (to_file, result) = match open(&path) {
        Ok(f) => (
            Some(
                fmt::layer()
                    .with_writer(Mutex::new(f))
                    .with_ansi(false)
                    .with_filter(filter("info")),
            ),
            Ok(path),
        ),
        Err(e) => (None, Err(format!("cannot open {}: {e}", path.display()))),
    };
    let stderr = fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_filter(filter("info"));
    let _ = tracing_subscriber::registry()
        .with(stderr)
        .with(to_file)
        .try_init();
    result
}

fn open(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > ROTATE_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("log.1"));
    }
    OpenOptions::new().create(true).append(true).open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_a_big_file() {
        let d = tempfile::tempdir().unwrap();
        let p = log_file(d.path());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, vec![b'x'; ROTATE_BYTES as usize + 1]).unwrap();
        let mut f = open(&p).unwrap();
        std::io::Write::write_all(&mut f, b"new\n").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new\n");
        assert!(p.with_extension("log.1").exists());
        // A small file is appended to.
        drop(f);
        let mut f = open(&p).unwrap();
        std::io::Write::write_all(&mut f, b"more\n").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new\nmore\n");
    }
}
