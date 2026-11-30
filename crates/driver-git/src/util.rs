//! Naming rules, path handling and small parsing helpers.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};

/// Short-name prefix of session branches: `driver/<session-id>`.
pub const SESSION_BRANCH_PREFIX: &str = "driver/";
/// Full-ref prefix of session branches.
pub const SESSION_REF_PREFIX: &str = "refs/heads/driver/";
/// Namespace of discarded changesets: `refs/driver/discarded/<session>/<unix-seconds>`.
pub const DISCARDED_NS: &str = "refs/driver/discarded/";
/// Namespace of checkout snapshots: `refs/driver/snapshots/<session>/<seq>`.
pub const SNAPSHOT_NS: &str = "refs/driver/snapshots/";
/// Namespace of per-turn worktree checkpoints: `refs/driver/checkpoints/<session>/turn/<n>`.
pub const CHECKPOINT_NS: &str = "refs/driver/checkpoints/";
/// Pattern added to `.git/info/exclude` by [`Repo::ensure_driver_excluded`](crate::Repo::ensure_driver_excluded).
pub const DRIVER_EXCLUDE_PATTERN: &str = ".driver/";

/// Checks a session id: 1-100 chars of `[A-Za-z0-9._-]`, not starting with `.` or `-`,
/// no `..`, not ending in `.` or `.lock`. Such ids are valid ref components and
/// directory names on every platform.
pub fn validate_session_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !id.starts_with('.')
        && !id.starts_with('-')
        && !id.ends_with('.')
        && !id.ends_with(".lock")
        && !id.contains("..");
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidSessionId(id.to_string()))
    }
}

/// `driver/<session-id>`.
pub fn session_branch(session_id: &str) -> String {
    format!("{SESSION_BRANCH_PREFIX}{session_id}")
}

pub(crate) fn session_ref(session_id: &str) -> String {
    format!("{SESSION_REF_PREFIX}{session_id}")
}

/// The session id of a session branch, given as short name or full ref.
pub fn session_id_of_branch(branch: &str) -> Option<String> {
    let rest = branch
        .strip_prefix(SESSION_REF_PREFIX)
        .or_else(|| branch.strip_prefix(SESSION_BRANCH_PREFIX))?;
    validate_session_id(rest).ok()?;
    Some(rest.to_string())
}

/// Full ref of a branch given as `main` or `refs/heads/main`.
pub(crate) fn branch_ref(branch: &str) -> Result<String> {
    let name = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    if name.is_empty()
        || name.starts_with('-')
        || name
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b" ~^:?*[\\".contains(&b))
        || name.contains("..")
        || name.contains("@{")
        || name.ends_with('/')
        || name.ends_with(".lock")
    {
        return Err(Error::InvalidRevision(branch.to_string()));
    }
    Ok(format!("refs/heads/{name}"))
}

/// Short name of a full branch ref.
pub(crate) fn short_branch(refname: &str) -> String {
    refname
        .strip_prefix("refs/heads/")
        .unwrap_or(refname)
        .to_string()
}

pub(crate) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Validates a repository-relative path and returns it with `/` separators.
/// Rejects empty, absolute, drive-qualified, `.`/`..` components and anything
/// inside `.git`.
pub(crate) fn validate_rel_path(p: &str) -> Result<String> {
    let bad = || Error::InvalidPath(p.to_string());
    if p.is_empty() || p.contains('\0') {
        return Err(bad());
    }
    let s = if cfg!(windows) {
        p.replace('\\', "/")
    } else {
        p.to_string()
    };
    if s.starts_with('/') || (cfg!(windows) && s.contains(':')) {
        return Err(bad());
    }
    for comp in s.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." || comp.eq_ignore_ascii_case(".git") {
            return Err(bad());
        }
        if cfg!(windows) && (comp.ends_with('.') || comp.ends_with(' ')) {
            // Windows silently strips these, which could alias another path.
            return Err(bad());
        }
    }
    Ok(s)
}

/// Joins a validated repo-relative path (with `/`) onto a directory.
pub(crate) fn join_rel(dir: &Path, rel: &str) -> PathBuf {
    let mut p = dir.to_path_buf();
    for comp in rel.split('/') {
        p.push(comp);
    }
    p
}

/// Removes now-empty directories from `file`'s parent up to (not including) `root`.
pub(crate) fn prune_empty_parents(root: &Path, file: &Path) {
    let mut dir = file.parent();
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) {
            break;
        }
        if std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// Converts a path printed by git (forward slashes on Windows) to a native path.
pub(crate) fn native_path(s: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(s.replace('/', "\\"))
    } else {
        PathBuf::from(s)
    }
}

fn strip_verbatim(p: PathBuf) -> PathBuf {
    if !cfg!(windows) {
        return p;
    }
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p
    }
}

/// Absolute, symlink- and 8.3-resolved form of `p` for comparisons. Works for paths that
/// do not exist yet by resolving the nearest existing ancestor.
pub(crate) fn normalize_path(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(c) => c.join(p),
            Err(_) => p.to_path_buf(),
        }
    };
    let mut existing: &Path = &abs;
    let mut rest: Vec<OsString> = Vec::new();
    loop {
        if let Ok(c) = std::fs::canonicalize(existing) {
            let mut out = strip_verbatim(c);
            for comp in rest.iter().rev() {
                out.push(comp);
            }
            return out;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => return abs,
        }
    }
}

fn comp_key(c: Component<'_>) -> String {
    let s = c.as_os_str().to_string_lossy();
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s.into_owned()
    }
}

fn components(p: &Path) -> Vec<String> {
    p.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(comp_key)
        .collect()
}

/// Whether two paths name the same location (case-insensitive on Windows).
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    components(&normalize_path(a)) == components(&normalize_path(b))
}

/// Whether `child` is `parent` or lies below it.
pub(crate) fn path_within(child: &Path, parent: &Path) -> bool {
    let c = components(&normalize_path(child));
    let p = components(&normalize_path(parent));
    c.len() >= p.len() && c[..p.len()] == p[..]
}

/// Case-folding used when comparing repository paths for overlap. Windows and macOS
/// file systems are usually case-insensitive, so be conservative there.
pub(crate) fn path_key(p: &str) -> String {
    if cfg!(any(windows, target_os = "macos")) {
        p.to_lowercase()
    } else {
        p.to_string()
    }
}

/// Splits NUL-terminated records; a trailing empty record is dropped.
pub(crate) fn split_nul(data: &[u8]) -> Vec<&[u8]> {
    let mut v: Vec<&[u8]> = data.split(|b| *b == 0).collect();
    if v.last().is_some_and(|l| l.is_empty()) {
        v.pop();
    }
    v
}

pub(crate) fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids() {
        for ok in ["abc", "a-b_c.d", "S1", "0123456789"] {
            assert!(validate_session_id(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", ".a", "-a", "a..b", "a.", "a.lock", "a/b", "a b", "ä", "a:b", "a\\b",
        ] {
            assert!(validate_session_id(bad).is_err(), "{bad}");
        }
        assert!(validate_session_id(&"x".repeat(101)).is_err());
    }

    #[test]
    fn rel_paths() {
        assert_eq!(validate_rel_path("a/b c/ä.txt").unwrap(), "a/b c/ä.txt");
        for bad in [
            "",
            "/abs",
            "../x",
            "a/../b",
            "a//b",
            ".git/config",
            "x/.GIT/y",
            "./a",
        ] {
            assert!(validate_rel_path(bad).is_err(), "{bad}");
        }
        #[cfg(windows)]
        {
            assert_eq!(validate_rel_path(r"a\b").unwrap(), "a/b");
            assert!(validate_rel_path("C:/x").is_err());
            assert!(validate_rel_path("a./b").is_err());
        }
    }

    #[test]
    fn branch_refs() {
        assert_eq!(branch_ref("main").unwrap(), "refs/heads/main");
        assert_eq!(branch_ref("refs/heads/x/y").unwrap(), "refs/heads/x/y");
        assert!(branch_ref("-x").is_err());
        assert!(branch_ref("a..b").is_err());
        assert_eq!(
            session_id_of_branch("refs/heads/driver/s1").as_deref(),
            Some("s1")
        );
        assert_eq!(session_id_of_branch("driver/s1").as_deref(), Some("s1"));
        assert_eq!(session_id_of_branch("driver/a/b"), None);
    }
}
