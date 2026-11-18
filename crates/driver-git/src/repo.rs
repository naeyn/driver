//! Opening a repository and read-only inspection, plus the internal plumbing helpers
//! every other module builds on.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Error, Result};
use crate::runner::{GitCmd, GitOptions, Runner};
use crate::types::{GitVersion, Identity, Oid, StatusEntry};
use crate::util::{self, lossy, native_path, split_nul};

/// Minimum git version: `merge-tree --write-tree --merge-base` needs 2.40.
pub const MIN_GIT_VERSION: (u32, u32) = (2, 40);

/// A handle on one repository, opened at one of its working trees (normally the
/// user's main checkout). Cheap to share across threads (`Send + Sync`); every method
/// is a blocking call that runs one or more git processes.
#[derive(Debug)]
pub struct Repo {
    pub(crate) root: PathBuf,
    pub(crate) git_dir: PathBuf,
    pub(crate) common_dir: PathBuf,
    pub(crate) runner: Runner,
    pub(crate) version: GitVersion,
}

/// One reference-transaction step for [`Repo::ref_transaction`].
#[derive(Clone, Debug)]
pub(crate) enum RefOp {
    /// Create; fails if the ref exists.
    Create { refname: String, new: Oid },
    /// Update; `old` = expected current value (compare-and-swap).
    Update {
        refname: String,
        new: Oid,
        old: Option<Oid>,
    },
    /// Delete; `old` = expected current value.
    Delete { refname: String, old: Option<Oid> },
}

impl RefOp {
    fn refname(&self) -> &str {
        match self {
            RefOp::Create { refname, .. }
            | RefOp::Update { refname, .. }
            | RefOp::Delete { refname, .. } => refname,
        }
    }
}

/// A temporary index file in a git dir; deleted (with its lock) on drop.
pub(crate) struct TempIndex {
    pub path: PathBuf,
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let mut lock = self.path.clone().into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(PathBuf::from(lock));
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn parse_version(s: &str) -> Option<GitVersion> {
    let raw = s.trim().strip_prefix("git version ")?.trim().to_string();
    let mut nums = raw.split(|c: char| !c.is_ascii_digit());
    let major = nums.next()?.parse().ok()?;
    let minor = nums.next()?.parse().ok()?;
    let patch = nums.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    Some(GitVersion {
        major,
        minor,
        patch,
        raw,
    })
}

impl Repo {
    /// Opens the repository whose working tree contains `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Repo> {
        Self::open_with(path, GitOptions::default())
    }

    /// Like [`Repo::open`] with explicit git options (executable, extra environment).
    pub fn open_with(path: impl AsRef<Path>, opts: GitOptions) -> Result<Repo> {
        let path = path.as_ref();
        if !path.is_dir() {
            return Err(Error::NotARepository {
                path: path.to_path_buf(),
                detail: "not a directory".into(),
            });
        }
        let runner = Runner::new(opts);
        let vout = runner.cmd(path).arg("version").stdout()?;
        let version = parse_version(&vout)
            .ok_or_else(|| Error::Parse(format!("unexpected `git version` output: {vout}")))?;
        if (version.major, version.minor) < MIN_GIT_VERSION {
            return Err(Error::GitTooOld {
                found: version.raw.clone(),
                required: format!("{}.{}", MIN_GIT_VERSION.0, MIN_GIT_VERSION.1),
            });
        }
        let out = runner
            .cmd(path)
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--show-toplevel",
                "--absolute-git-dir",
                "--git-common-dir",
            ])
            .output()?;
        if !out.success() {
            return Err(Error::NotARepository {
                path: path.to_path_buf(),
                detail: out.stderr_string(),
            });
        }
        let text = lossy(&out.stdout);
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() != 3 || lines.iter().any(|l| l.is_empty()) {
            return Err(Error::NotARepository {
                path: path.to_path_buf(),
                detail: format!("unexpected rev-parse output: {text:?}"),
            });
        }
        Ok(Repo {
            root: native_path(lines[0]),
            git_dir: native_path(lines[1]),
            common_dir: native_path(lines[2]),
            runner,
            version,
        })
    }

    /// Whether `path` lies inside a git working tree.
    pub fn is_repo(path: impl AsRef<Path>) -> bool {
        Self::is_repo_with(path, &GitOptions::default())
    }

    pub fn is_repo_with(path: impl AsRef<Path>, opts: &GitOptions) -> bool {
        let path = path.as_ref();
        if !path.is_dir() {
            return false;
        }
        let runner = Runner::new(opts.clone());
        matches!(
            runner.cmd(path).args(["rev-parse", "--is-inside-work-tree"]).output(),
            Ok(o) if o.success() && o.stdout_trimmed() == "true"
        )
    }

    /// Top level of the working tree this handle was opened on.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The git directory of that working tree (`.git`, or `.git/worktrees/<name>`).
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// The repository's shared git directory.
    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    pub fn git_version(&self) -> &GitVersion {
        &self.version
    }

    /// Current branch of the checkout (short name); `None` when HEAD is detached.
    /// An unborn branch (no commits yet) is still returned.
    pub fn current_branch(&self) -> Result<Option<String>> {
        let out = self
            .git()
            .args(["symbolic-ref", "-q", "HEAD"])
            .run_ok(&[0, 1])?;
        if out.code == Some(1) {
            return Ok(None);
        }
        Ok(Some(util::short_branch(&out.stdout_trimmed())))
    }

    /// The commit checked out in the checkout; `None` on an unborn branch.
    pub fn head(&self) -> Result<Option<Oid>> {
        self.rev_parse_opt("HEAD^{commit}")
    }

    /// Uncommitted changes in the checkout: staged, unstaged and untracked (ignored
    /// files excluded). Read-only: does not refresh or lock the index.
    pub fn status(&self) -> Result<Vec<StatusEntry>> {
        self.status_at(&self.root)
    }

    pub fn is_dirty(&self) -> Result<bool> {
        Ok(!self.status()?.is_empty())
    }

    /// The branch a new session should target: the branch checked out right now.
    /// Fails with [`Error::DetachedHead`] when HEAD is detached.
    pub fn default_target_branch(&self) -> Result<String> {
        self.current_branch()?.ok_or(Error::DetachedHead)
    }

    /// Resolves any commit-ish (branch, tag, oid, `HEAD~2`, ...) to a commit id.
    pub fn resolve_commit(&self, rev: &str) -> Result<Oid> {
        self.rev_parse_opt(&format!("{rev}^{{commit}}"))?
            .ok_or_else(|| Error::InvalidRevision(rev.to_string()))
    }

    /// Tip of a local branch (short name or full ref); `None` if it does not exist.
    pub fn branch_tip(&self, branch: &str) -> Result<Option<Oid>> {
        let r = util::branch_ref(branch)?;
        self.ref_tip(&r)
    }

    /// The identity used for commits made on the user's behalf (inline edits, merges):
    /// `author.*`/`user.*` from the repository's configuration, falling back to the
    /// OS user name and `EMAIL`, or `<name>@localhost`.
    pub fn user_identity(&self) -> Identity {
        let mut name = None;
        let mut email = None;
        let mut author_name = None;
        let mut author_email = None;
        if let Ok(out) = self
            .git()
            .args([
                "config",
                "-z",
                "--get-regexp",
                r"^(user|author)\.(name|email)$",
            ])
            .output()
        {
            if out.success() {
                for rec in split_nul(&out.stdout) {
                    let rec = lossy(rec);
                    let (key, value) = rec.split_once('\n').unwrap_or((&rec, ""));
                    let value = sanitize_ident(value);
                    if value.is_empty() {
                        continue;
                    }
                    match key.to_ascii_lowercase().as_str() {
                        "user.name" => name = Some(value),
                        "user.email" => email = Some(value),
                        "author.name" => author_name = Some(value),
                        "author.email" => author_email = Some(value),
                        _ => {}
                    }
                }
            }
        }
        let name = author_name
            .or(name)
            .or_else(|| {
                std::env::var("USERNAME")
                    .or_else(|_| std::env::var("USER"))
                    .ok()
                    .map(|n| sanitize_ident(&n))
                    .filter(|n| !n.is_empty())
            })
            .unwrap_or_else(|| "Driver User".to_string());
        let email = author_email
            .or(email)
            .or_else(|| {
                std::env::var("EMAIL")
                    .ok()
                    .map(|e| sanitize_ident(&e))
                    .filter(|e| !e.is_empty())
            })
            .unwrap_or_else(|| {
                let local: String = name
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                    .collect();
                let local = if local.is_empty() {
                    "user".into()
                } else {
                    local
                };
                format!("{local}@localhost")
            });
        Identity { name, email }
    }

    // ----- internal helpers -------------------------------------------------------

    /// A git command in the checkout.
    pub(crate) fn git(&self) -> GitCmd<'_> {
        self.runner.cmd(&self.root)
    }

    /// A git command in another directory (e.g. a session worktree).
    pub(crate) fn git_in(&self, dir: &Path) -> GitCmd<'_> {
        self.runner.cmd(dir)
    }

    pub(crate) fn rev_parse_opt(&self, rev: &str) -> Result<Option<Oid>> {
        if rev.starts_with('-') {
            return Err(Error::InvalidRevision(rev.to_string()));
        }
        let out = self
            .git()
            .args(["rev-parse", "-q", "--verify", "--end-of-options", rev])
            .output()?;
        if !out.success() {
            return Ok(None);
        }
        let s = out.stdout_trimmed();
        Oid::parse(&s)
            .map(Some)
            .ok_or_else(|| Error::Parse(format!("rev-parse returned {s:?}")))
    }

    /// Value of a full ref, peeled to a commit; `None` if missing.
    pub(crate) fn ref_tip(&self, refname: &str) -> Result<Option<Oid>> {
        self.rev_parse_opt(&format!("{refname}^{{commit}}"))
    }

    pub(crate) fn tree_of(&self, rev: &str) -> Result<Oid> {
        self.rev_parse_opt(&format!("{rev}^{{tree}}"))?
            .ok_or_else(|| Error::InvalidRevision(rev.to_string()))
    }

    /// `a` is an ancestor of (or equal to) `b`.
    pub(crate) fn is_ancestor(&self, a: &Oid, b: &Oid) -> Result<bool> {
        let out = self
            .git()
            .args(["merge-base", "--is-ancestor"])
            .arg(a)
            .arg(b)
            .run_ok(&[0, 1])?;
        Ok(out.code == Some(0))
    }

    pub(crate) fn merge_base(&self, a: &Oid, b: &Oid) -> Result<Option<Oid>> {
        let out = self.git().arg("merge-base").arg(a).arg(b).run_ok(&[0, 1])?;
        if out.code == Some(1) {
            return Ok(None);
        }
        let s = out.stdout_trimmed();
        Oid::parse(s.lines().next().unwrap_or(""))
            .map(Some)
            .ok_or_else(|| Error::Parse(format!("merge-base returned {s:?}")))
    }

    /// The empty tree, written to the object store (works for SHA-1 and SHA-256).
    pub(crate) fn empty_tree(&self) -> Result<Oid> {
        let s = self
            .git()
            .args(["hash-object", "-t", "tree", "-w", "--stdin"])
            .stdin(Vec::new())
            .stdout()?;
        Oid::parse(&s).ok_or_else(|| Error::Parse(format!("hash-object returned {s:?}")))
    }

    /// Number of commits reachable from `from` but not from `not`.
    pub(crate) fn count_commits(&self, from: &Oid, not: &Oid) -> Result<u32> {
        let s = self
            .git()
            .args(["rev-list", "--count"])
            .arg(from)
            .arg("--not")
            .arg(not)
            .stdout()?;
        s.trim()
            .parse()
            .map_err(|_| Error::Parse(format!("rev-list --count returned {s:?}")))
    }

    /// `git status` of any working tree: staged, unstaged, untracked; no ignored files.
    pub(crate) fn status_at(&self, dir: &Path) -> Result<Vec<StatusEntry>> {
        let out = self
            .git_in(dir)
            .args([
                "status",
                "--porcelain=v2",
                "-z",
                "--no-renames",
                "--untracked-files=all",
                "--ignore-submodules=dirty",
            ])
            .run()?;
        parse_status_v2(&out.stdout)
    }

    /// The git dir of a working tree.
    pub(crate) fn admin_dir_of(&self, worktree: &Path) -> Result<PathBuf> {
        let s = self
            .git_in(worktree)
            .args(["rev-parse", "--absolute-git-dir"])
            .stdout()?;
        Ok(native_path(&s))
    }

    /// A merge, rebase, cherry-pick, revert or bisect in progress in a worktree.
    pub(crate) fn operation_in_progress(&self, admin_dir: &Path) -> Option<String> {
        let checks: [(&str, &str); 7] = [
            ("rebase-merge", "rebase"),
            ("rebase-apply", "rebase"),
            ("MERGE_HEAD", "merge"),
            ("CHERRY_PICK_HEAD", "cherry-pick"),
            ("REVERT_HEAD", "revert"),
            ("sequencer", "cherry-pick/revert sequence"),
            ("BISECT_START", "bisect"),
        ];
        checks
            .iter()
            .find(|(f, _)| admin_dir.join(f).exists())
            .map(|(_, op)| op.to_string())
    }

    /// Branch (full ref) being rebased or bisected in the worktree with this admin dir.
    pub(crate) fn branch_under_operation(&self, admin_dir: &Path) -> Option<(String, String)> {
        for (dir, op) in [("rebase-merge", "rebase"), ("rebase-apply", "rebase")] {
            if let Ok(s) = std::fs::read_to_string(admin_dir.join(dir).join("head-name")) {
                let s = s.trim();
                if s.starts_with("refs/heads/") {
                    return Some((s.to_string(), op.to_string()));
                }
            }
        }
        if let Ok(s) = std::fs::read_to_string(admin_dir.join("BISECT_START")) {
            let s = s.trim();
            if !s.is_empty() && Oid::parse(s).is_none() {
                return Some((format!("refs/heads/{s}"), "bisect".to_string()));
            }
        }
        None
    }

    /// Applies ref updates atomically with compare-and-swap semantics.
    pub(crate) fn ref_transaction(&self, ops: &[RefOp], reason: &str) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let mut input: Vec<u8> = Vec::new();
        let none = String::new();
        for op in ops {
            match op {
                RefOp::Create { refname, new } => {
                    input.extend_from_slice(format!("create {refname}\0{new}\0").as_bytes());
                }
                RefOp::Update { refname, new, old } => {
                    let old = old.as_ref().map(|o| o.to_string()).unwrap_or(none.clone());
                    input.extend_from_slice(format!("update {refname}\0{new}\0{old}\0").as_bytes());
                }
                RefOp::Delete { refname, old } => {
                    let old = old.as_ref().map(|o| o.to_string()).unwrap_or(none.clone());
                    input.extend_from_slice(format!("delete {refname}\0{old}\0").as_bytes());
                }
            }
        }
        let out = self
            .git()
            .args(["update-ref", "--stdin", "-z", "-m", reason])
            .stdin(input)
            .output()?;
        if out.success() {
            return Ok(());
        }
        let stderr = out.stderr_string();
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("expected")
            || lower.contains("already exists")
            || lower.contains("unable to resolve reference")
            || lower.contains("file exists")
            || lower.contains("cannot lock ref")
        {
            return Err(Error::ConcurrentUpdate {
                refname: ops[0].refname().to_string(),
                detail: stderr,
            });
        }
        Err(Error::Git {
            args: "update-ref --stdin -z".into(),
            cwd: self.root.clone(),
            code: out.code,
            stderr,
        })
    }

    /// Creates a commit object with an explicit identity; hooks and signing never run.
    /// `author_date` is git's internal format (`<unix> <+hhmm>`), default now.
    pub(crate) fn commit_tree(
        &self,
        tree: &Oid,
        parents: &[&Oid],
        message: &[u8],
        author: &Identity,
        committer: &Identity,
        author_date: Option<&str>,
    ) -> Result<Oid> {
        let mut msg = message.to_vec();
        while msg.last().is_some_and(|b| b.is_ascii_whitespace()) {
            msg.pop();
        }
        msg.push(b'\n');
        let mut cmd = self.git().args(["commit-tree", "--no-gpg-sign"]).arg(tree);
        for p in parents {
            cmd = cmd.arg("-p").arg(p);
        }
        cmd = cmd
            .args(["-F", "-"])
            .env("GIT_AUTHOR_NAME", sanitize_ident(&author.name))
            .env("GIT_AUTHOR_EMAIL", sanitize_ident(&author.email))
            .env("GIT_COMMITTER_NAME", sanitize_ident(&committer.name))
            .env("GIT_COMMITTER_EMAIL", sanitize_ident(&committer.email));
        if let Some(d) = author_date {
            cmd = cmd.env("GIT_AUTHOR_DATE", d);
        }
        let s = cmd.stdin(msg).stdout()?;
        Oid::parse(&s).ok_or_else(|| Error::Parse(format!("commit-tree returned {s:?}")))
    }

    /// `(refname, oid)` of all refs under `prefix`, sorted by refname.
    pub(crate) fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Oid)>> {
        let out = self
            .git()
            .args(["for-each-ref", "--format=%(refname)%09%(objectname)"])
            .arg(prefix)
            .run()?;
        let mut v = Vec::new();
        for line in lossy(&out.stdout).lines() {
            let Some((r, o)) = line.split_once('\t') else {
                continue;
            };
            if let Some(oid) = Oid::parse(o) {
                v.push((r.to_string(), oid));
            }
        }
        v.sort();
        Ok(v)
    }

    /// A temporary index file in `admin_dir`, optionally seeded with a copy of that
    /// worktree's real index (so unchanged files need not be re-hashed).
    pub(crate) fn temp_index(&self, admin_dir: &Path, seed: bool) -> Result<TempIndex> {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = admin_dir.join(format!("driver-index-{}-{n}", std::process::id()));
        let tmp = TempIndex { path };
        let _ = std::fs::remove_file(&tmp.path);
        if seed {
            let real = admin_dir.join("index");
            if real.exists() {
                std::fs::copy(&real, &tmp.path).map_err(|e| Error::io(&real, e))?;
            }
        }
        Ok(tmp)
    }

    /// Tree of a working tree's current content (tracked + untracked, ignored files
    /// excluded), built in a temporary index; neither the real index nor any file is
    /// modified.
    pub(crate) fn working_tree_tree(&self, dir: &Path) -> Result<Oid> {
        let admin = self.admin_dir_of(dir)?;
        let tmp = self.temp_index(&admin, true)?;
        self.git_in(dir)
            .env("GIT_INDEX_FILE", &tmp.path)
            .args(["add", "-A"])
            .run()?;
        let s = self
            .git_in(dir)
            .env("GIT_INDEX_FILE", &tmp.path)
            .arg("write-tree")
            .stdout()?;
        drop(tmp);
        Oid::parse(&s).ok_or_else(|| Error::Parse(format!("write-tree returned {s:?}")))
    }
}

/// Removes characters git rejects or strips in identities.
pub(crate) fn sanitize_ident(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '<' | '>' | '\n' | '\r' | '\0'))
        .collect::<String>()
        .trim()
        .to_string()
}

fn xy(code: &str) -> String {
    code.chars()
        .take(2)
        .map(|c| if c == '.' { ' ' } else { c })
        .collect()
}

/// Parses `git status --porcelain=v2 -z`.
pub(crate) fn parse_status_v2(data: &[u8]) -> Result<Vec<StatusEntry>> {
    let recs = split_nul(data);
    let mut out = Vec::new();
    let mut i = 0;
    while i < recs.len() {
        let rec = lossy(recs[i]);
        i += 1;
        let bad = || Error::Parse(format!("unexpected status record {rec:?}"));
        match rec.as_bytes().first() {
            Some(b'1') => {
                let f: Vec<&str> = rec.splitn(9, ' ').collect();
                if f.len() != 9 {
                    return Err(bad());
                }
                out.push(StatusEntry {
                    path: f[8].to_string(),
                    code: xy(f[1]),
                });
            }
            Some(b'2') => {
                let f: Vec<&str> = rec.splitn(10, ' ').collect();
                if f.len() != 10 {
                    return Err(bad());
                }
                out.push(StatusEntry {
                    path: f[9].to_string(),
                    code: xy(f[1]),
                });
                // The original path follows as its own record.
                if i < recs.len() {
                    out.push(StatusEntry {
                        path: lossy(recs[i]),
                        code: "D ".into(),
                    });
                    i += 1;
                }
            }
            Some(b'u') => {
                let f: Vec<&str> = rec.splitn(11, ' ').collect();
                if f.len() != 11 {
                    return Err(bad());
                }
                out.push(StatusEntry {
                    path: f[10].to_string(),
                    code: xy(f[1]),
                });
            }
            Some(b'?') => out.push(StatusEntry {
                path: rec.get(2..).unwrap_or("").to_string(),
                code: "??".into(),
            }),
            Some(b'!') | Some(b'#') => {}
            _ => return Err(bad()),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        let v = parse_version("git version 2.51.0.windows.1\n").unwrap();
        assert_eq!((v.major, v.minor, v.patch), (2, 51, 0));
        let v = parse_version("git version 2.39.5 (Apple Git-154)").unwrap();
        assert_eq!((v.major, v.minor, v.patch), (2, 39, 5));
    }

    #[test]
    fn status_records() {
        let data = b"1 .M N... 100644 100644 100644 aaa aaa a b.txt\0? new file.txt\0u UU N... 100644 100644 100644 100644 a b c conf.txt\0";
        let s = parse_status_v2(data).unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].path, "a b.txt");
        assert_eq!(s[0].code, " M");
        assert_eq!(s[1].code, "??");
        assert_eq!(s[1].path, "new file.txt");
        assert_eq!(s[2].code, "UU");
        assert_eq!(s[2].path, "conf.txt");
    }

    #[test]
    fn ident_sanitizing() {
        assert_eq!(sanitize_ident(" A <b>\n"), "A b");
    }
}
