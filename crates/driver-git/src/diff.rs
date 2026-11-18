//! Structured diffs (files, hunks, lines) parsed from `git diff-tree -z --raw --numstat -p`.

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::types::{Changeset, CommitInfo, Identity, Oid, SnapshotId};
use crate::util::{self, lossy};

fn is_false(b: &bool) -> bool {
    !*b
}

/// A diff between two trees.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diff {
    pub from_tree: Option<Oid>,
    pub to_tree: Option<Oid>,
    pub files: Vec<FileDiff>,
    /// Total added lines over all text files.
    pub additions: u64,
    /// Total removed lines over all text files.
    pub deletions: u64,
}

impl Diff {
    pub fn file(&self, path: &str) -> Option<&FileDiff> {
        self.files.iter().find(|f| f.path == path)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    /// File type changed (e.g. regular file to symlink).
    TypeChanged,
    Unknown,
}

/// One file in a diff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    pub status: FileStatus,
    /// Path after the change (the old path for deletions), `/`-separated, UTF-8.
    pub path: String,
    /// Path before the change, for renames and copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// Octal mode before (`None` when added), e.g. `100644`, `100755`, `120000` (symlink),
    /// `160000` (submodule).
    pub old_mode: Option<String>,
    pub new_mode: Option<String>,
    pub old_oid: Option<Oid>,
    pub new_oid: Option<Oid>,
    /// Rename/copy similarity in percent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub similarity: Option<u8>,
    /// Binary content: no hunks, and `additions`/`deletions` are 0.
    #[serde(default, skip_serializing_if = "is_false")]
    pub binary: bool,
    pub additions: u32,
    pub deletions: u32,
    pub hunks: Vec<Hunk>,
    /// Hunks were cut off at `DiffOptions::max_lines_per_file`; counts stay exact.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hunk {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    /// Function context git prints after `@@ ... @@`, if any.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub section: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineKind {
    Context,
    Add,
    Remove,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: LineKind,
    /// 1-based line number in the old file (context and removed lines).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_line: Option<u32>,
    /// 1-based line number in the new file (context and added lines).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_line: Option<u32>,
    /// The line without its terminator (`\n`, and `\r` when the line ended in CRLF).
    /// Invalid UTF-8 is replaced with U+FFFD.
    pub content: String,
    /// The line ended in CRLF.
    #[serde(default, skip_serializing_if = "is_false")]
    pub crlf: bool,
    /// The line is the last in its file and has no final newline.
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_newline_at_eof: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffOptions {
    /// Context lines around changes (git's `-U`), default 3.
    pub context_lines: u32,
    /// Detect renames (git's `-M`), default true.
    pub detect_renames: bool,
    /// Cut a file's hunks after this many lines (`FileDiff::truncated` is set).
    #[serde(default)]
    pub max_lines_per_file: Option<u32>,
}

impl Default for DiffOptions {
    fn default() -> Self {
        DiffOptions {
            context_lines: 3,
            detect_renames: true,
            max_lines_per_file: None,
        }
    }
}

/// One side of a diff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum DiffSide {
    /// Any tree-ish: branch, tag, commit or tree id, `HEAD~1`, ...
    Rev(String),
    Snapshot(SnapshotId),
    /// The user's checkout as it is on disk now (tracked + untracked, ignored excluded).
    WorkingTree,
    /// A session worktree as it is on disk now, including uncommitted changes.
    SessionWorktree(String),
    EmptyTree,
}

impl Repo {
    /// Diff between two sides, e.g. snapshot vs snapshot or snapshot vs working tree.
    /// Never modifies the index or any file.
    pub fn diff(&self, from: &DiffSide, to: &DiffSide, opts: &DiffOptions) -> Result<Diff> {
        let a = self.side_tree(from)?;
        let b = self.side_tree(to)?;
        self.diff_trees(&a, &b, opts)
    }

    pub(crate) fn side_tree(&self, side: &DiffSide) -> Result<Oid> {
        match side {
            DiffSide::Rev(r) => self.tree_of(r),
            DiffSide::Snapshot(id) => {
                util::validate_session_id(&id.session_id)?;
                let r = id.refname();
                self.rev_parse_opt(&format!("{r}^{{tree}}"))?
                    .ok_or(Error::NotFound(r))
            }
            DiffSide::WorkingTree => self.working_tree_tree(&self.root),
            DiffSide::SessionWorktree(sid) => {
                let wt = self.require_session_worktree(sid)?;
                self.working_tree_tree(&wt.path)
            }
            DiffSide::EmptyTree => self.empty_tree(),
        }
    }

    /// Structured diff between two trees (or tree-ish revisions).
    pub fn diff_trees(&self, from: &Oid, to: &Oid, opts: &DiffOptions) -> Result<Diff> {
        let from_tree = self.tree_of(from.as_str())?;
        let to_tree = self.tree_of(to.as_str())?;
        let out = self
            .git()
            .args([
                "diff-tree",
                "-r",
                "-z",
                "--raw",
                "--numstat",
                "-p",
                "--no-abbrev",
                "--full-index",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--ignore-submodules=none",
            ])
            .arg(format!("-U{}", opts.context_lines))
            .arg(if opts.detect_renames {
                "-M"
            } else {
                "--no-renames"
            })
            .arg(&from_tree)
            .arg(&to_tree)
            .run()?;
        let mut diff = parse_diff_tree(&out.stdout, opts)?;
        diff.from_tree = Some(from_tree);
        diff.to_tree = Some(to_tree);
        Ok(diff)
    }

    /// Commits in `tip` that `not` lacks, oldest first.
    pub(crate) fn commits_between(&self, tip: &Oid, not: Option<&Oid>) -> Result<Vec<CommitInfo>> {
        let mut cmd = self
            .git()
            .args([
                "rev-list",
                "--reverse",
                "--topo-order",
                "--no-commit-header",
                "--format=%H%x1f%P%x1f%an%x1f%ae%x1f%at%x1f%s",
            ])
            .arg(tip);
        if let Some(n) = not {
            cmd = cmd.arg("--not").arg(n);
        }
        let out = cmd.run()?;
        let mut v = Vec::new();
        for line in lossy(&out.stdout).lines() {
            if line.is_empty() {
                continue;
            }
            let f: Vec<&str> = line.splitn(6, '\x1f').collect();
            if f.len() != 6 {
                return Err(Error::Parse(format!("unexpected rev-list line {line:?}")));
            }
            let oid = Oid::parse(f[0]).ok_or_else(|| Error::Parse(line.to_string()))?;
            v.push(CommitInfo {
                oid,
                parents: f[1].split_whitespace().filter_map(Oid::parse).collect(),
                author: Identity::new(f[2], f[3]),
                authored_at: f[4].parse().unwrap_or(0),
                summary: f[5].to_string(),
            });
        }
        Ok(v)
    }

    /// The changeset of `branch` against `target`: the diff from their merge-base to the
    /// branch tip, and the branch's commits. Read-only; uncommitted worktree changes are
    /// not included (see [`Repo::session_changeset`]).
    pub fn changeset(&self, branch: &str, target: &str, opts: &DiffOptions) -> Result<Changeset> {
        let bref = util::branch_ref(branch)?;
        let tref = util::branch_ref(target)?;
        let tip = self
            .ref_tip(&bref)?
            .ok_or_else(|| Error::NotFound(bref.clone()))?;
        let target_tip = self
            .ref_tip(&tref)?
            .ok_or_else(|| Error::NotFound(tref.clone()))?;
        let merge_base = self.merge_base(&tip, &target_tip)?;
        let base_tree = match &merge_base {
            Some(b) => b.clone(),
            None => self.empty_tree()?,
        };
        let diff = self.diff_trees(&base_tree, &tip, opts)?;
        let commits = self.commits_between(&tip, Some(&target_tip))?;
        Ok(Changeset {
            branch: util::short_branch(&bref),
            tip,
            target: util::short_branch(&tref),
            target_tip,
            merge_base,
            commits,
            diff,
        })
    }

    /// Captures the session worktree's uncommitted work as a commit by the app
    /// ([`Identity::driver`]) and returns the session's changeset against `target`.
    pub fn session_changeset(
        &self,
        session_id: &str,
        target: &str,
        opts: &DiffOptions,
    ) -> Result<Changeset> {
        self.capture_worktree(session_id, "Uncommitted agent changes", &Identity::driver())?;
        self.changeset(&util::session_branch(session_id), target, opts)
    }
}

// ----- parsing ----------------------------------------------------------------------

struct RawEntry {
    old_mode: String,
    new_mode: String,
    old_oid: String,
    new_oid: String,
    status: u8,
    score: Option<u8>,
    src: String,
    dst: Option<String>,
}

fn mode_opt(m: &str) -> Option<String> {
    if m.bytes().all(|b| b == b'0') {
        None
    } else {
        Some(m.to_string())
    }
}

fn oid_opt(o: &str) -> Option<Oid> {
    Oid::parse(o).filter(|o| !o.is_zero())
}

/// Parses the combined `--raw --numstat -p` output of `diff-tree -z`.
pub(crate) fn parse_diff_tree(data: &[u8], opts: &DiffOptions) -> Result<Diff> {
    let mut pos = 0usize;
    let next_field = |pos: &mut usize| -> Result<&[u8]> {
        let rest = &data[*pos..];
        let end = rest
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| Error::Parse("unterminated diff-tree field".into()))?;
        *pos += end + 1;
        Ok(&rest[..end])
    };

    // 1. raw entries
    let mut raws: Vec<RawEntry> = Vec::new();
    while pos < data.len() && data[pos] == b':' {
        let head = lossy(next_field(&mut pos)?);
        let f: Vec<&str> = head[1..].split(' ').collect();
        if f.len() != 5 || f[4].is_empty() {
            return Err(Error::Parse(format!("bad raw diff record {head:?}")));
        }
        let status = f[4].as_bytes()[0];
        let score = f[4][1..].parse::<u8>().ok();
        let src = lossy(next_field(&mut pos)?);
        let dst = if matches!(status, b'R' | b'C') {
            Some(lossy(next_field(&mut pos)?))
        } else {
            None
        };
        raws.push(RawEntry {
            old_mode: f[0].to_string(),
            new_mode: f[1].to_string(),
            old_oid: f[2].to_string(),
            new_oid: f[3].to_string(),
            status,
            score,
            src,
            dst,
        });
    }

    // 2. numstat, one per raw entry, in the same order
    let mut stats: Vec<(Option<u32>, Option<u32>)> = Vec::with_capacity(raws.len());
    for _ in 0..raws.len() {
        let rec = lossy(next_field(&mut pos)?);
        let mut it = rec.splitn(3, '\t');
        let (a, d, p) = (it.next(), it.next(), it.next());
        let (Some(a), Some(d), Some(p)) = (a, d, p) else {
            return Err(Error::Parse(format!("bad numstat record {rec:?}")));
        };
        if p.is_empty() {
            // rename/copy: the two paths follow as separate fields
            next_field(&mut pos)?;
            next_field(&mut pos)?;
        }
        stats.push((a.parse().ok(), d.parse().ok()));
    }

    // 3. separator between the numstat and patch sections
    if !raws.is_empty() {
        if data.get(pos) == Some(&0) {
            pos += 1;
        } else {
            return Err(Error::Parse("missing separator before patch output".into()));
        }
    }

    // 4. patch sections, in raw order (a type change yields two sections)
    let patch = &data[pos..];
    let lines: Vec<&[u8]> = split_lines(patch);
    let mut li = 0usize;
    let mut files = Vec::with_capacity(raws.len());
    let mut total_add = 0u64;
    let mut total_del = 0u64;
    for (raw, (adds, dels)) in raws.into_iter().zip(stats) {
        let sections = if raw.status == b'T' { 2 } else { 1 };
        let mut fd = FileDiff {
            status: match raw.status {
                b'A' => FileStatus::Added,
                b'M' => FileStatus::Modified,
                b'D' => FileStatus::Deleted,
                b'R' => FileStatus::Renamed,
                b'C' => FileStatus::Copied,
                b'T' => FileStatus::TypeChanged,
                _ => FileStatus::Unknown,
            },
            path: raw.dst.clone().unwrap_or_else(|| raw.src.clone()),
            old_path: raw.dst.as_ref().map(|_| raw.src.clone()),
            old_mode: mode_opt(&raw.old_mode),
            new_mode: mode_opt(&raw.new_mode),
            old_oid: oid_opt(&raw.old_oid),
            new_oid: oid_opt(&raw.new_oid),
            similarity: if matches!(raw.status, b'R' | b'C') {
                raw.score
            } else {
                None
            },
            binary: adds.is_none() && dels.is_none(),
            additions: adds.unwrap_or(0),
            deletions: dels.unwrap_or(0),
            hunks: Vec::new(),
            truncated: false,
        };
        for _ in 0..sections {
            parse_section(&lines, &mut li, &mut fd, opts)?;
        }
        total_add += fd.additions as u64;
        total_del += fd.deletions as u64;
        files.push(fd);
    }
    if li < lines.len() {
        return Err(Error::Parse(format!(
            "unconsumed patch output starting at {:?}",
            lossy(lines[li])
        )));
    }
    Ok(Diff {
        from_tree: None,
        to_tree: None,
        files,
        additions: total_add,
        deletions: total_del,
    })
}

/// Splits on `\n`; the terminator is removed, a final empty piece is dropped.
fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut v: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
    if v.last().is_some_and(|l| l.is_empty()) {
        v.pop();
    }
    v
}

fn parse_range(s: &str) -> Option<(u32, u32)> {
    match s.split_once(',') {
        Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
        None => Some((s.parse().ok()?, 1)),
    }
}

/// `@@ -a,b +c,d @@ section`
fn parse_hunk_header(line: &str) -> Option<(u32, u32, u32, u32, String)> {
    let rest = line.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let (new, rest) = rest.split_once(" @@")?;
    let (os, ol) = parse_range(old)?;
    let (ns, nl) = parse_range(new)?;
    let section = rest.strip_prefix(' ').unwrap_or(rest).to_string();
    Some((os, ol, ns, nl, section))
}

fn parse_section(
    lines: &[&[u8]],
    li: &mut usize,
    fd: &mut FileDiff,
    opts: &DiffOptions,
) -> Result<()> {
    let start = lines
        .get(*li)
        .ok_or_else(|| Error::Parse(format!("missing patch section for {}", fd.path)))?;
    if !start.starts_with(b"diff --git ") {
        return Err(Error::Parse(format!(
            "expected `diff --git` for {}, got {:?}",
            fd.path,
            lossy(start)
        )));
    }
    *li += 1;
    // extended headers
    while let Some(l) = lines.get(*li) {
        if l.starts_with(b"@@ ") || l.starts_with(b"diff --git ") {
            break;
        }
        if l.starts_with(b"Binary files ") || l.starts_with(b"GIT binary patch") {
            fd.binary = true;
        }
        *li += 1;
    }
    let mut emitted: u32 = fd.hunks.iter().map(|h| h.lines.len() as u32).sum();
    while let Some(l) = lines.get(*li) {
        if !l.starts_with(b"@@ ") {
            break;
        }
        let header = lossy(l);
        let (old_start, old_lines, new_start, new_lines, section) = parse_hunk_header(&header)
            .ok_or_else(|| Error::Parse(format!("bad hunk header {header:?}")))?;
        *li += 1;
        let mut hunk = Hunk {
            old_start,
            old_lines,
            new_start,
            new_lines,
            section,
            lines: Vec::new(),
        };
        let (mut old_left, mut new_left) = (old_lines, new_lines);
        let (mut old_no, mut new_no) = (old_start, new_start);
        // Whether the previous patch line was kept (a `\ No newline` marker refers to it).
        let mut prev_kept = false;
        while let Some(l) = lines.get(*li) {
            if l.first() == Some(&b'\\') {
                if prev_kept {
                    if let Some(last) = hunk.lines.last_mut() {
                        last.no_newline_at_eof = true;
                    }
                }
                *li += 1;
                continue;
            }
            if old_left == 0 && new_left == 0 {
                break;
            }
            let (kind, body): (LineKind, &[u8]) = match l.first() {
                Some(b' ') => (LineKind::Context, &l[1..]),
                Some(b'+') => (LineKind::Add, &l[1..]),
                Some(b'-') => (LineKind::Remove, &l[1..]),
                // An empty line is a context line whose leading space was lost.
                None => (LineKind::Context, &l[..]),
                Some(_) => {
                    return Err(Error::Parse(format!(
                        "unexpected hunk line {:?} in {}",
                        lossy(l),
                        fd.path
                    )))
                }
            };
            *li += 1;
            let (crlf, body) = match body.last() {
                Some(b'\r') => (true, &body[..body.len() - 1]),
                _ => (false, body),
            };
            let (old_line, new_line) = match kind {
                LineKind::Context => {
                    if old_left == 0 || new_left == 0 {
                        return Err(Error::Parse(format!("hunk overrun in {}", fd.path)));
                    }
                    old_left -= 1;
                    new_left -= 1;
                    old_no += 1;
                    new_no += 1;
                    (Some(old_no - 1), Some(new_no - 1))
                }
                LineKind::Remove => {
                    if old_left == 0 {
                        return Err(Error::Parse(format!("hunk overrun in {}", fd.path)));
                    }
                    old_left -= 1;
                    old_no += 1;
                    (Some(old_no - 1), None)
                }
                LineKind::Add => {
                    if new_left == 0 {
                        return Err(Error::Parse(format!("hunk overrun in {}", fd.path)));
                    }
                    new_left -= 1;
                    new_no += 1;
                    (None, Some(new_no - 1))
                }
            };
            let keep = opts.max_lines_per_file.is_none_or(|max| emitted < max);
            prev_kept = keep;
            if keep {
                hunk.lines.push(DiffLine {
                    kind,
                    old_line,
                    new_line,
                    content: lossy(body),
                    crlf,
                    no_newline_at_eof: false,
                });
                emitted += 1;
            } else {
                fd.truncated = true;
            }
        }
        if old_left != 0 || new_left != 0 {
            return Err(Error::Parse(format!("truncated hunk in {}", fd.path)));
        }
        if !hunk.lines.is_empty() {
            fd.hunks.push(hunk);
        } else {
            fd.truncated = true;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_probe_output() {
        // Captured from git 2.51 (`diff-tree -r -z --raw --numstat -p -M`).
        let z = "0".repeat(40);
        let a = "1".repeat(40);
        let b = "2".repeat(40);
        let mut data = Vec::new();
        data.extend_from_slice(format!(":100644 100644 {a} {b} M\0crlf.txt\0").as_bytes());
        data.extend_from_slice(
            format!(":100644 100644 {a} {a} R100\0old name.txt\0new é.txt\0").as_bytes(),
        );
        data.extend_from_slice(format!(":000000 100644 {z} {b} A\0bin.dat\0").as_bytes());
        data.extend_from_slice(
            b"1\t1\tcrlf.txt\x000\t0\t\0old name.txt\0new \xc3\xa9.txt\0-\t-\tbin.dat\0\0",
        );
        data.extend_from_slice(
            b"diff --git a/crlf.txt b/crlf.txt\nindex 1..2 100644\n--- a/crlf.txt\n+++ b/crlf.txt\n@@ -1,2 +1,2 @@\n x\r\n-y\r\n\\ No newline at end of file\n+Y\r\n\\ No newline at end of file\n",
        );
        data.extend_from_slice(
            "diff --git a/old name.txt b/new é.txt\nsimilarity index 100%\nrename from old name.txt\nrename to new é.txt\n".as_bytes(),
        );
        data.extend_from_slice(
            b"diff --git a/bin.dat b/bin.dat\nnew file mode 100644\nindex 0..2\nBinary files /dev/null and b/bin.dat differ\n",
        );
        let d = parse_diff_tree(&data, &DiffOptions::default()).unwrap();
        assert_eq!(d.files.len(), 3);
        let f = &d.files[0];
        assert_eq!(f.status, FileStatus::Modified);
        assert_eq!((f.additions, f.deletions), (1, 1));
        let l = &f.hunks[0].lines;
        assert_eq!(l.len(), 3);
        assert!(l[0].crlf && l[0].content == "x");
        assert_eq!(
            (l[1].kind, l[1].old_line, l[1].new_line),
            (LineKind::Remove, Some(2), None)
        );
        assert!(l[1].no_newline_at_eof && l[2].no_newline_at_eof);
        let r = &d.files[1];
        assert_eq!(r.status, FileStatus::Renamed);
        assert_eq!(r.path, "new é.txt");
        assert_eq!(r.old_path.as_deref(), Some("old name.txt"));
        assert_eq!(r.similarity, Some(100));
        assert!(r.hunks.is_empty());
        let bf = &d.files[2];
        assert!(bf.binary && bf.old_oid.is_none() && bf.old_mode.is_none());
    }

    #[test]
    fn empty_output() {
        let d = parse_diff_tree(b"", &DiffOptions::default()).unwrap();
        assert!(d.files.is_empty());
    }
}
