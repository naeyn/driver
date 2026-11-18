#![allow(dead_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use driver_git::{GitOptions, Repo};

/// A throwaway repository with isolated git configuration (no system or global config,
/// so no identity and no autocrlf), plus a separate directory for worktrees.
pub struct TestRepo {
    pub base: tempfile::TempDir,
    pub root: PathBuf,
    pub wt_root: PathBuf,
    pub repo: Repo,
    pub opts: GitOptions,
    env: Vec<(OsString, OsString)>,
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        make_writable(self.base.path());
    }
}

/// Git marks object files read-only; clear that so the temp dir can be deleted.
fn make_writable(p: &Path) {
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let path = e.path();
            if let Ok(md) = std::fs::symlink_metadata(&path) {
                if md.is_dir() {
                    make_writable(&path);
                } else {
                    let mut perm = md.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    perm.set_readonly(false);
                    let _ = std::fs::set_permissions(&path, perm);
                }
            }
        }
    }
}

pub fn isolation_env(base: &Path) -> Vec<(OsString, OsString)> {
    let empty = base.join("empty-gitconfig");
    if !empty.exists() {
        std::fs::write(&empty, b"").unwrap();
    }
    let tmp = std::env::temp_dir();
    let ceiling = tmp
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_string();
    vec![
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_GLOBAL".into(), empty.into_os_string()),
        ("GIT_CEILING_DIRECTORIES".into(), ceiling.into()),
    ]
}

impl TestRepo {
    /// `main` with one commit containing `README.md`.
    pub fn new() -> TestRepo {
        let t = Self::empty();
        t.write("README.md", "hello\n");
        t.commit_all("initial");
        t
    }

    /// An initialised repository without commits, on unborn `main`.
    pub fn empty() -> TestRepo {
        let base = tempfile::Builder::new()
            .prefix("drvgit-")
            .tempdir()
            .unwrap();
        let root = base.path().join("repo dir");
        let wt_root = base.path().join("worktrees ä");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&wt_root).unwrap();
        let env = isolation_env(base.path());
        let opts = GitOptions {
            extra_env: env.clone(),
            ..GitOptions::default()
        };
        run_git(&env, &root, &["init", "-q", "-b", "main"]);
        let repo = Repo::open_with(&root, opts.clone()).unwrap();
        TestRepo {
            base,
            root,
            wt_root,
            repo,
            opts,
            env,
        }
    }

    pub fn reopen(&self) -> Repo {
        Repo::open_with(&self.root, self.opts.clone()).unwrap()
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    pub fn write(&self, rel: &str, content: impl AsRef<[u8]>) {
        write_in(&self.root, rel, content);
    }

    pub fn read(&self, rel: &str) -> Vec<u8> {
        std::fs::read(self.root.join(rel)).unwrap()
    }

    pub fn read_str(&self, rel: &str) -> String {
        String::from_utf8(self.read(rel)).unwrap()
    }

    /// Runs git in the checkout with test isolation and a fixed test identity.
    pub fn git(&self, args: &[&str]) -> String {
        run_git(&self.env, &self.root, args)
    }

    pub fn git_in(&self, dir: &Path, args: &[&str]) -> String {
        run_git(&self.env, dir, args)
    }

    /// Runs git and returns (exit code, stdout, stderr) without asserting success.
    pub fn git_try(&self, dir: &Path, args: &[&str]) -> (i32, String, String) {
        let out = git_command(&self.env, dir, args).output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    pub fn commit_all(&self, msg: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--no-verify", "-m", msg]);
        self.git(&["rev-parse", "HEAD"])
    }

    pub fn commit_all_in(&self, dir: &Path, msg: &str) -> String {
        self.git_in(dir, &["add", "-A"]);
        self.git_in(dir, &["commit", "-q", "--no-verify", "-m", msg]);
        self.git_in(dir, &["rev-parse", "HEAD"])
    }

    pub fn rev(&self, rev: &str) -> String {
        self.git(&["rev-parse", rev])
    }

    /// `git status --porcelain=v1` lines, sorted.
    pub fn status_lines(&self, dir: &Path) -> Vec<String> {
        let out = git_command(
            &self.env,
            dir,
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )
        .output()
        .unwrap();
        let mut v: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.to_string())
            .collect();
        v.sort();
        v
    }

    pub fn wt_dir(&self, name: &str) -> PathBuf {
        self.wt_root.join(name)
    }

    /// Creates session worktree `sid` at `main`.
    pub fn session(&self, sid: &str) -> PathBuf {
        let dir = self.wt_dir(sid);
        self.repo.create_worktree(sid, "main", &dir).unwrap();
        dir
    }

    /// Writes files in a session worktree and commits them there (as the agent would).
    pub fn agent_commit(&self, dir: &Path, files: &[(&str, &str)], msg: &str) -> String {
        for (rel, content) in files {
            write_in(dir, rel, content);
        }
        self.commit_all_in(dir, msg)
    }

    pub fn ref_exists(&self, refname: &str) -> bool {
        self.git_try(&self.root, &["rev-parse", "-q", "--verify", refname])
            .0
            == 0
    }

    /// `git log -1 --format=<fmt> <rev>`.
    pub fn show(&self, rev: &str, fmt: &str) -> String {
        self.git(&["log", "-1", &format!("--format={fmt}"), rev])
    }

    /// Sets `user.name`/`user.email` in the repository's own config.
    pub fn set_user(&self, name: &str, email: &str) {
        self.git(&["config", "user.name", name]);
        self.git(&["config", "user.email", email]);
    }

    /// Bytes of the checkout's index file (to prove it was not touched).
    pub fn index_bytes(&self) -> Vec<u8> {
        std::fs::read(self.root.join(".git").join("index")).unwrap_or_default()
    }
}

/// Canonical form of an existing path, for comparisons.
pub fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|e| panic!("canonicalize {}: {e}", p.display()))
}

pub fn same_dir(a: &Path, b: &Path) -> bool {
    canon(a) == canon(b)
}

/// `n` numbered lines `line <i>` with `\n` endings.
pub fn numbered(n: usize) -> String {
    (1..=n).map(|i| format!("line {i}\n")).collect()
}

pub fn write_in(dir: &Path, rel: &str, content: impl AsRef<[u8]>) {
    let p = dir.join(rel);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(p, content).unwrap();
}

fn git_command(env: &[(OsString, OsString)], dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new("git");
    c.current_dir(dir);
    for k in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        c.env_remove(k);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    c.env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_AUTHOR_NAME", "Test Setup")
        .env("GIT_AUTHOR_EMAIL", "setup@example.com")
        .env("GIT_COMMITTER_NAME", "Test Setup")
        .env("GIT_COMMITTER_EMAIL", "setup@example.com")
        .args(["-c", "core.quotepath=false", "-c", "core.longpaths=true"])
        .args(args);
    c
}

pub fn run_git(env: &[(OsString, OsString)], dir: &Path, args: &[&str]) -> String {
    let out = git_command(env, dir, args).output().unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed in {}: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}
