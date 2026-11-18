//! File-system helpers: atomic writes, name and path validation that makes path
//! traversal impossible, symlink refusal, and a repository file index.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// Windows device names that cannot be used as file names (with any extension).
const RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "com0", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
    "lpt0", "conin$", "conout$",
];

/// Validate one path component chosen by untrusted input (skill, guideline or check
/// name). Allowed: ASCII letters, digits, `-`, `_`, `.`; must start with a letter or
/// digit; no `..`; no trailing dot; not a Windows device name; at most 64 bytes.
pub fn validate_component(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("name is empty".into());
    }
    if name.len() > 64 {
        return Err(format!("name {name:?} is longer than 64 characters"));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(format!(
            "name {name:?} may only contain letters, digits, '-', '_' and '.'"
        ));
    }
    if !name.as_bytes()[0].is_ascii_alphanumeric() {
        return Err(format!("name {name:?} must start with a letter or digit"));
    }
    if name.contains("..") {
        return Err(format!("name {name:?} contains '..'"));
    }
    if name.ends_with('.') {
        return Err(format!("name {name:?} ends with '.'"));
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_lowercase();
    if RESERVED.contains(&stem.as_str()) {
        return Err(format!("name {name:?} is a reserved device name on Windows"));
    }
    Ok(())
}

/// Validate a relative path from untrusted input (`/` or `\` separators) and return
/// its components. Rejects absolute paths, drive prefixes, `..`, `.`, empty
/// components and anything [`validate_component`] rejects.
pub fn validate_rel_path(rel: &str) -> Result<Vec<String>, String> {
    if rel.is_empty() {
        return Err("path is empty".into());
    }
    if rel.len() > 512 {
        return Err("path is longer than 512 characters".into());
    }
    if rel.starts_with('/') || rel.starts_with('\\') || rel.contains(':') {
        return Err(format!("path {rel:?} must be relative"));
    }
    let parts: Vec<String> = rel.split(['/', '\\']).map(str::to_string).collect();
    if parts.len() > 8 {
        return Err(format!("path {rel:?} is nested too deeply"));
    }
    for p in &parts {
        validate_component(p).map_err(|e| format!("path {rel:?}: {e}"))?;
    }
    Ok(parts)
}

/// Is this file a symlink or another reparse point (junction)?
pub fn is_link(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// Fail if any existing component of `root/rel` (below `root`) is a symlink or
/// junction, so a write can never be redirected outside `root`.
pub fn ensure_no_links(root: &Path, rel_parts: &[String]) -> Result<(), String> {
    let mut p = root.to_path_buf();
    for part in rel_parts {
        p.push(part);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if is_link(&m) => {
                return Err(format!("{} is a link; refusing to write through it", p.display()))
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Ok(())
}

/// Write `bytes` to `path` atomically: a temporary file in the same directory, synced,
/// then renamed over the target. The parent directory must exist. Never sets an
/// executable bit (unix: mode 0644).
pub fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("path has no parent directory"))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".driver-tmp-")
        .tempfile_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o644))?;
    }
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// `a/b/c` from a relative path, `/` separators.
pub fn to_slash(p: &Path) -> String {
    let mut out = String::new();
    for c in p.components() {
        if let Component::Normal(s) = c {
            if !out.is_empty() {
                out.push('/');
            }
            out.push_str(&s.to_string_lossy());
        }
    }
    out
}

/// Lexically normalise a `/`-separated relative path: drops `.`, resolves `..`
/// (returns `None` when it climbs above the start).
pub fn normalize_rel(p: &str) -> Option<String> {
    let mut out: Vec<&str> = Vec::new();
    for part in p.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            s => out.push(s),
        }
    }
    Some(out.join("/"))
}

/// Directories never indexed (build output, dependencies, VCS data).
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".tox",
    ".next",
    ".turbo",
    ".cache",
    "dist",
    "build",
    "out",
    ".gradle",
    ".idea",
    ".vs",
];

fn skip_dir(name: &str) -> bool {
    SKIP_DIRS.contains(&name) || name.starts_with("target-")
}

/// The files and directories of a repository (repository-relative, `/` separators).
#[derive(Clone, Debug, Default)]
pub struct RepoIndex {
    files: BTreeSet<String>,
    dirs: BTreeSet<String>,
    lower: BTreeMap<String, String>,
    by_name: BTreeMap<String, Vec<String>>,
    /// The scan stopped at the file limit.
    pub truncated: bool,
}

impl RepoIndex {
    /// Maximum files indexed by [`RepoIndex::scan`].
    pub const MAX_FILES: usize = 200_000;

    /// Walk `root` (no symlink following, skipping [`SKIP_DIRS`] and `target-*`).
    pub fn scan(root: &Path) -> RepoIndex {
        let mut idx = RepoIndex::default();
        let mut stack = vec![(root.to_path_buf(), String::new(), 0usize)];
        while let Some((dir, rel, depth)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let name = e.file_name().to_string_lossy().into_owned();
                let Ok(meta) = std::fs::symlink_metadata(e.path()) else { continue };
                let r = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{rel}/{name}")
                };
                if meta.is_dir() && !is_link(&meta) {
                    if skip_dir(&name) || depth >= 16 {
                        continue;
                    }
                    idx.add_dir(&r);
                    stack.push((e.path(), r, depth + 1));
                } else {
                    if idx.files.len() >= Self::MAX_FILES {
                        idx.truncated = true;
                        return idx;
                    }
                    idx.add_file(&r);
                }
            }
        }
        idx
    }

    /// Build from a list of files (e.g. `git ls-files` output). Parent directories
    /// are derived.
    pub fn from_files<I, S>(files: I) -> RepoIndex
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut idx = RepoIndex::default();
        for f in files {
            let f = f.as_ref().replace('\\', "/");
            let f = f.trim_matches('/');
            if f.is_empty() {
                continue;
            }
            let mut acc = String::new();
            let parts: Vec<&str> = f.split('/').collect();
            for p in &parts[..parts.len() - 1] {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(p);
                idx.add_dir(&acc.clone());
            }
            idx.add_file(f);
        }
        idx
    }

    fn add_dir(&mut self, r: &str) {
        if self.dirs.insert(r.to_string()) {
            self.lower.insert(r.to_lowercase(), r.to_string());
        }
    }

    fn add_file(&mut self, r: &str) {
        if self.files.insert(r.to_string()) {
            self.lower.insert(r.to_lowercase(), r.to_string());
            let name = r.rsplit('/').next().unwrap_or(r).to_string();
            self.by_name.entry(name).or_default().push(r.to_string());
        }
    }

    pub fn has_file(&self, rel: &str) -> bool {
        self.files.contains(rel)
    }

    pub fn has_dir(&self, rel: &str) -> bool {
        rel.is_empty() || self.dirs.contains(rel)
    }

    /// File or directory, exact case.
    pub fn exists(&self, rel: &str) -> bool {
        self.has_file(rel) || self.has_dir(rel)
    }

    /// The real spelling when only the case differs.
    pub fn case_variant(&self, rel: &str) -> Option<&str> {
        self.lower.get(&rel.to_lowercase()).map(String::as_str)
    }

    /// Files with this file name anywhere in the repository.
    pub fn files_named(&self, name: &str) -> &[String] {
        self.by_name.get(name).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(String::as_str)
    }

    pub fn dirs(&self) -> impl Iterator<Item = &str> {
        self.dirs.iter().map(String::as_str)
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }
}

/// `root` joined with validated components.
pub fn join_parts(root: &Path, parts: &[String]) -> PathBuf {
    let mut p = root.to_path_buf();
    for part in parts {
        p.push(part);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_names_are_rejected() {
        for bad in [
            "",
            "..",
            ".",
            "../x",
            "a/b",
            "a\\b",
            "C:x",
            ".hidden",
            "-flag",
            "con",
            "CON.txt",
            "nul.ps1",
            "Lpt1",
            "x.",
            "a..b",
            "name with space",
            "x\0y",
            "ü",
            "a:stream",
            &"a".repeat(65),
        ] {
            assert!(validate_component(bad).is_err(), "{bad:?} accepted");
        }
        for good in ["naming", "no-todo.ps1", "a_b.c", "v2", "Check1.sh"] {
            assert!(validate_component(good).is_ok(), "{good:?} rejected");
        }
    }

    #[test]
    fn hostile_paths_are_rejected() {
        for bad in [
            "/etc/passwd",
            "\\\\server\\share",
            "C:\\x",
            "a/../../b",
            "a//b",
            "./a",
            "a/./b",
            "scripts/",
            "..\\..\\windows",
        ] {
            assert!(validate_rel_path(bad).is_err(), "{bad:?} accepted");
        }
        assert_eq!(
            validate_rel_path("scripts/run.py").unwrap(),
            vec!["scripts", "run.py"]
        );
    }

    #[test]
    fn atomic_write_replaces() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f.txt");
        atomic_write(&p, b"one").unwrap();
        atomic_write(&p, b"two").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "two");
        let leftovers: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".driver-tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn normalize() {
        assert_eq!(normalize_rel("a/./b/../c").as_deref(), Some("a/c"));
        assert_eq!(normalize_rel("../x"), None);
        assert_eq!(normalize_rel("a\\b").as_deref(), Some("a/b"));
    }

    #[test]
    fn index_scan_and_list() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("src/sub")).unwrap();
        std::fs::create_dir_all(d.path().join("target/debug")).unwrap();
        std::fs::create_dir_all(d.path().join("node_modules/x")).unwrap();
        std::fs::write(d.path().join("src/sub/Main.rs"), "").unwrap();
        std::fs::write(d.path().join("target/debug/x"), "").unwrap();
        std::fs::write(d.path().join("README.md"), "").unwrap();
        let idx = RepoIndex::scan(d.path());
        assert!(idx.has_file("src/sub/Main.rs"));
        assert!(idx.has_dir("src/sub"));
        assert!(!idx.exists("target/debug/x"));
        assert!(!idx.exists("node_modules"));
        assert_eq!(idx.case_variant("SRC/sub/main.rs"), Some("src/sub/Main.rs"));
        assert_eq!(idx.files_named("Main.rs"), ["src/sub/Main.rs".to_string()]);

        let l = RepoIndex::from_files(["a\\b\\c.txt", "d.md"]);
        assert!(l.has_dir("a/b"));
        assert!(l.has_file("a/b/c.txt"));
    }

    #[cfg(windows)]
    #[test]
    fn junctions_count_as_links() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("target-dir");
        std::fs::create_dir(&target).unwrap();
        let link = d.path().join("j");
        let ok = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return; // mklink unavailable; nothing to test
        }
        assert!(ensure_no_links(d.path(), &["j".into(), "x".into()]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_refused() {
        let d = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/tmp", d.path().join("l")).unwrap();
        assert!(ensure_no_links(d.path(), &["l".into(), "x".into()]).is_err());
    }
}
