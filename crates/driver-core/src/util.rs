//! Small helpers: time, ids, paths, child-process commands.

use std::path::{Path, PathBuf};

use driver_proto::Timestamp;

/// Current time as an RFC 3339 UTC string with milliseconds.
pub fn now() -> Timestamp {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `now() + days`.
pub fn days_from_now(days: i64) -> Timestamp {
    (chrono::Utc::now() + chrono::Duration::days(days))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Parse a [`Timestamp`].
pub fn parse_ts(ts: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|t| t.with_timezone(&chrono::Utc))
}

/// Unix seconds to [`Timestamp`].
pub fn ts_from_unix(secs: i64) -> Option<Timestamp> {
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// `prefix-xxxxxxxx` with 8 random hex chars.
pub fn short_id(prefix: &str) -> String {
    let u = uuid::Uuid::new_v4().simple().to_string();
    format!("{prefix}-{}", &u[..8])
}

/// `prefix-` and 12 random hex chars.
pub fn long_id(prefix: &str) -> String {
    let u = uuid::Uuid::new_v4().simple().to_string();
    format!("{prefix}-{}", &u[..12])
}

/// A fresh UUID v4 (hyphenated).
pub fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Truncate to at most `max` bytes on a char boundary, appending a marker.
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [truncated {} bytes]", &s[..end], s.len() - end)
}

/// First line, cut to `max` chars.
pub fn one_line(s: &str, max: usize) -> String {
    let line = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() <= max {
        line.to_string()
    } else {
        let cut: String = line.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

/// Strip the `\\?\` verbatim prefix Windows' canonicalize adds.
pub fn simplify_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    p.to_path_buf()
}

/// Canonicalize without the verbatim prefix; falls back to the input.
pub fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p)
        .map(|c| simplify_path(&c))
        .unwrap_or_else(|_| p.to_path_buf())
}

/// Path as a string with `/` separators (for matching and display).
pub fn slash(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// Normalize a path string for comparison: `/` separators, no trailing slash, and
/// lower case on Windows (case-insensitive file system).
pub fn path_key(p: &str) -> String {
    let mut s = p.replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    if cfg!(windows) {
        s = s.to_lowercase();
    }
    s
}

/// `child` relative to `base` (`/` separators) when inside it.
pub fn relative_to(child: &str, base: &str) -> Option<String> {
    let c = path_key(child);
    let b = path_key(base);
    if c == b {
        return Some(String::new());
    }
    let prefix = format!("{b}/");
    if c.starts_with(&prefix) {
        // Use the original casing of the child.
        let orig = child.replace('\\', "/");
        Some(orig[prefix.len()..].to_string())
    } else {
        None
    }
}

/// Windows process creation flag that suppresses console windows.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A `std::process::Command` that never opens a console window on Windows.
pub fn std_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut c = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// A `tokio::process::Command` that never opens a console window on Windows.
pub fn tokio_command(program: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
    #[allow(unused_mut)]
    let mut c = tokio::process::Command::new(program);
    #[cfg(windows)]
    {
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// Login name of the current user.
pub fn user_name() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative() {
        assert_eq!(relative_to("C:/a/b/c.txt", "C:/a"), Some("b/c.txt".into()));
        assert_eq!(relative_to("/x/y", "/x/y"), Some(String::new()));
        assert_eq!(relative_to("/x/yz", "/x/y"), None);
        if cfg!(windows) {
            assert_eq!(
                relative_to(r"c:\A\B\File.rs", "C:/a"),
                Some("B/File.rs".into())
            );
        }
    }

    #[test]
    fn truncation() {
        assert_eq!(truncate("hello", 10), "hello");
        assert!(truncate("hello world", 5).starts_with("hello…"));
        assert_eq!(one_line("\n  first line \nsecond", 50), "first line");
    }
}
