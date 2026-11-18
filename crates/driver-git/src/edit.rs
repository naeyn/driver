//! Inline edits the user makes during review, committed separately on the session branch.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::error::{Error, Result};
use crate::repo::{RefOp, Repo};
use crate::types::{FileEdit, Identity, Oid};
use crate::util;

impl Repo {
    /// Applies the user's inline edits to the session worktree and records them as one
    /// commit on `driver/<session_id>`, authored and committed by `author` (default:
    /// [`Repo::user_identity`]).
    ///
    /// The worktree must be clean ([`Error::WorktreeDirty`] otherwise; capture first) so the
    /// commit contains exactly the edits. Edits apply in order, later ones seeing the
    /// result of earlier ones; all of them are validated in memory before any file is
    /// written. Returns `None` when the edits change nothing.
    pub fn commit_user_edits(
        &self,
        session_id: &str,
        edits: &[FileEdit],
        message: &str,
        author: Option<&Identity>,
    ) -> Result<Option<Oid>> {
        let wt = self.require_session_worktree(session_id)?;
        let admin = self.admin_dir_of(&wt.path)?;
        if let Some(op) = self.operation_in_progress(&admin) {
            return Err(Error::OperationInProgress {
                path: wt.path,
                operation: op,
            });
        }
        let status = self.status_at(&wt.path)?;
        if !status.is_empty() {
            return Err(Error::WorktreeDirty {
                path: wt.path,
                paths: status.into_iter().map(|e| e.path).collect(),
            });
        }
        let bref = util::session_ref(session_id);
        let head = self
            .ref_tip(&bref)?
            .ok_or_else(|| Error::NotFound(bref.clone()))?;

        // Compute every file's new content first.
        let mut state: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
        for edit in edits {
            let rel = util::validate_rel_path(edit.path())?;
            let abs = util::join_rel(&wt.path, &rel);
            let current: Option<Vec<u8>> = match state.get(&rel) {
                Some(c) => c.clone(),
                None => read_file_opt(&abs)?,
            };
            let new = match edit {
                FileEdit::ReplaceFile { content, .. } => {
                    Some(adapt_eol(current.as_deref(), content.as_bytes()))
                }
                FileEdit::DeleteFile { .. } => {
                    if current.is_none() {
                        return Err(Error::StaleEdit {
                            path: rel,
                            reason: "file does not exist".into(),
                        });
                    }
                    None
                }
                FileEdit::ReplaceLines {
                    start_line,
                    old_line_count,
                    new_lines,
                    expected_old_lines,
                    ..
                } => {
                    let Some(cur) = current else {
                        return Err(Error::StaleEdit {
                            path: rel,
                            reason: "file does not exist".into(),
                        });
                    };
                    Some(
                        replace_lines(
                            &cur,
                            *start_line,
                            *old_line_count,
                            new_lines,
                            expected_old_lines.as_deref(),
                        )
                        .map_err(|reason| Error::StaleEdit {
                            path: rel.clone(),
                            reason,
                        })?,
                    )
                }
            };
            state.insert(rel, new);
        }
        if state.is_empty() {
            return Ok(None);
        }

        // Write them.
        for (rel, content) in &state {
            let abs = util::join_rel(&wt.path, rel);
            match content {
                Some(bytes) => {
                    if let Some(parent) = abs.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
                    }
                    if abs.is_dir() {
                        return Err(Error::StaleEdit {
                            path: rel.clone(),
                            reason: "a directory exists at this path".into(),
                        });
                    }
                    std::fs::write(&abs, bytes).map_err(|e| Error::io(&abs, e))?;
                }
                None => {
                    if abs.exists() || abs.symlink_metadata().is_ok() {
                        std::fs::remove_file(&abs).map_err(|e| Error::io(&abs, e))?;
                    }
                }
            }
        }

        // Stage exactly these paths and commit.
        let mut spec = Vec::new();
        for rel in state.keys() {
            spec.extend_from_slice(rel.as_bytes());
            spec.push(0);
        }
        self.git_in(&wt.path)
            .args(["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"])
            .stdin(spec)
            .run()?;
        let tree = self.git_in(&wt.path).arg("write-tree").stdout()?;
        let tree = Oid::parse(&tree)
            .ok_or_else(|| Error::Parse(format!("write-tree returned {tree:?}")))?;
        if tree == self.tree_of(head.as_str())? {
            return Ok(None);
        }
        let ident = author.cloned().unwrap_or_else(|| self.user_identity());
        let commit = self.commit_tree(&tree, &[&head], message.as_bytes(), &ident, &ident, None)?;
        self.ref_transaction(
            &[RefOp::Update {
                refname: bref,
                new: commit.clone(),
                old: Some(head),
            }],
            "driver: user edits",
        )?;
        Ok(Some(commit))
    }
}

fn read_file_opt(p: &PathBuf) -> Result<Option<Vec<u8>>> {
    match std::fs::read(p) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(p, e)),
    }
}

/// If the existing file uses CRLF and the new content has only bare LFs, convert the
/// new content to CRLF so a whole-file replacement does not rewrite every line ending.
fn adapt_eol(current: Option<&[u8]>, new: &[u8]) -> Vec<u8> {
    let Some(cur) = current else {
        return new.to_vec();
    };
    if dominant_eol(cur) != b"\r\n" || new.windows(2).any(|w| w == b"\r\n") {
        return new.to_vec();
    }
    let mut out = Vec::with_capacity(new.len() + new.len() / 32);
    for &b in new {
        if b == b'\n' {
            out.push(b'\r');
        }
        out.push(b);
    }
    out
}

fn dominant_eol(data: &[u8]) -> &'static [u8] {
    let lf = data.iter().filter(|b| **b == b'\n').count();
    let crlf = data.windows(2).filter(|w| *w == b"\r\n").count();
    if crlf > 0 && crlf * 2 >= lf {
        b"\r\n"
    } else {
        b"\n"
    }
}

/// Splits into (content, terminator) pairs; the terminator is `\n`, `\r\n` or empty
/// (last line without final newline).
fn split_terminated(data: &[u8]) -> Vec<(&[u8], &[u8])> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < data.len() {
        match data[start..].iter().position(|b| *b == b'\n') {
            Some(i) => {
                let end = start + i;
                if end > start && data[end - 1] == b'\r' {
                    out.push((&data[start..end - 1], &data[end - 1..=end]));
                } else {
                    out.push((&data[start..end], &data[end..=end]));
                }
                start = end + 1;
            }
            None => {
                out.push((&data[start..], &data[data.len()..]));
                start = data.len();
            }
        }
    }
    out
}

fn strip_cr(s: &str) -> &str {
    s.strip_suffix('\r').unwrap_or(s)
}

/// Replaces `count` lines at 1-based `start` with `new_lines`, keeping each untouched
/// line's terminator, the file's dominant EOL for new lines, and its final-newline state.
pub(crate) fn replace_lines(
    data: &[u8],
    start: u32,
    count: u32,
    new_lines: &[String],
    expected: Option<&[String]>,
) -> std::result::Result<Vec<u8>, String> {
    let lines = split_terminated(data);
    let n = lines.len();
    let (start, count) = (start as usize, count as usize);
    if start == 0 {
        return Err("line numbers start at 1".into());
    }
    let first = start - 1;
    if first > n || first + count > n {
        return Err(format!(
            "lines {start}..{} are outside the file ({n} lines)",
            start + count.max(1) - 1
        ));
    }
    if let Some(exp) = expected {
        let actual: Vec<&[u8]> = lines[first..first + count].iter().map(|l| l.0).collect();
        let same = exp.len() == actual.len()
            && exp
                .iter()
                .zip(&actual)
                .all(|(e, a)| strip_cr(e).as_bytes() == *a);
        if !same {
            return Err(format!(
                "lines {start}..{} no longer match the reviewed content",
                start + count.max(1) - 1
            ));
        }
    }
    let eol = dominant_eol(data);
    let final_newline = n == 0 || !lines[n - 1].1.is_empty();
    let mut out_lines: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(n + new_lines.len());
    for l in &lines[..first] {
        out_lines.push((l.0.to_vec(), l.1.to_vec()));
    }
    for l in new_lines {
        out_lines.push((strip_cr(l).as_bytes().to_vec(), eol.to_vec()));
    }
    for l in &lines[first + count..] {
        out_lines.push((l.0.to_vec(), l.1.to_vec()));
    }
    let len = out_lines.len();
    for (i, l) in out_lines.iter_mut().enumerate() {
        if i + 1 < len {
            if l.1.is_empty() {
                l.1 = eol.to_vec();
            }
        } else if !final_newline {
            l.1.clear();
        } else if l.1.is_empty() {
            l.1 = eol.to_vec();
        }
    }
    let mut out = Vec::with_capacity(data.len() + 64);
    for (c, t) in out_lines {
        out.extend_from_slice(&c);
        out.extend_from_slice(&t);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn replace_keeps_crlf_and_eof_state() {
        let data = b"a\r\nb\r\nc";
        let out = replace_lines(data, 2, 1, &s(&["B", "B2"]), Some(&s(&["b"]))).unwrap();
        assert_eq!(out, b"a\r\nB\r\nB2\r\nc");
        let out = replace_lines(data, 3, 1, &s(&["C"]), None).unwrap();
        assert_eq!(out, b"a\r\nb\r\nC");
        let out = replace_lines(data, 4, 0, &s(&["d"]), None).unwrap();
        assert_eq!(out, b"a\r\nb\r\nc\r\nd");
        let out = replace_lines(b"x\ny\n", 1, 2, &[], None).unwrap();
        assert_eq!(out, b"");
        let out = replace_lines(b"", 1, 0, &s(&["new"]), None).unwrap();
        assert_eq!(out, b"new\n");
    }

    #[test]
    fn stale_and_out_of_range() {
        assert!(replace_lines(b"a\nb\n", 2, 1, &s(&["x"]), Some(&s(&["zzz"]))).is_err());
        assert!(replace_lines(b"a\nb\n", 3, 1, &s(&["x"]), None).is_err());
        assert!(replace_lines(b"a\nb\n", 0, 1, &s(&["x"]), None).is_err());
        assert!(replace_lines(b"a\nb\n", 3, 0, &s(&["x"]), None).is_ok());
    }

    #[test]
    fn eol_adaptation() {
        assert_eq!(adapt_eol(Some(b"a\r\nb\r\n"), b"x\ny\n"), b"x\r\ny\r\n");
        assert_eq!(adapt_eol(Some(b"a\nb\n"), b"x\ny\n"), b"x\ny\n");
        assert_eq!(adapt_eol(None, b"x\n"), b"x\n");
    }
}
