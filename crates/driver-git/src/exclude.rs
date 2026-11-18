//! Local ignore rules in `.git/info/exclude`.

use std::io::Write;

use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::util::{self, native_path};

impl Repo {
    /// Adds `pattern` as a line of the repository's `info/exclude` unless an identical
    /// line exists. Returns whether the file was changed.
    pub fn ensure_excluded(&self, pattern: &str) -> Result<bool> {
        let pattern = pattern.trim();
        if pattern.is_empty() || pattern.contains(['\n', '\r', '\0']) {
            return Err(Error::InvalidPath(pattern.to_string()));
        }
        let s = self
            .git()
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "info/exclude",
            ])
            .stdout()?;
        let path = native_path(&s);
        let existing = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(Error::io(&path, e)),
        };
        let text = String::from_utf8_lossy(&existing);
        if text.lines().any(|l| l.trim_end() == pattern) {
            return Ok(false);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| Error::io(&path, e))?;
        let mut add = String::new();
        if !existing.is_empty() && !existing.ends_with(b"\n") {
            add.push('\n');
        }
        add.push_str(pattern);
        add.push('\n');
        f.write_all(add.as_bytes())
            .map_err(|e| Error::io(&path, e))?;
        Ok(true)
    }

    /// [`Repo::ensure_excluded`] for `.driver/`.
    pub fn ensure_driver_excluded(&self) -> Result<bool> {
        self.ensure_excluded(util::DRIVER_EXCLUDE_PATTERN)
    }
}
