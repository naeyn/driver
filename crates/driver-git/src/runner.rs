//! The single place that spawns git.
//!
//! Every invocation is non-interactive (no prompts, editor or pager), locale-stable,
//! hook-free, treats pathspecs literally, ignores repository-locating environment
//! variables inherited from the parent process, and on Windows never opens a console
//! window.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::{Error, Result};

/// How to run git. The defaults are right for production use.
#[derive(Clone, Debug)]
pub struct GitOptions {
    /// The git executable; `git` (looked up on `PATH`) by default.
    pub program: PathBuf,
    /// Extra environment variables for every git process, applied last
    /// (e.g. `GIT_CONFIG_GLOBAL` to isolate tests).
    pub extra_env: Vec<(OsString, OsString)>,
}

impl Default for GitOptions {
    fn default() -> Self {
        GitOptions {
            program: PathBuf::from("git"),
            extra_env: Vec::new(),
        }
    }
}

/// Inherited variables that would redirect git to another repository, index or
/// identity, or change its output.
const REMOVED_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_QUARANTINE_PATH",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
    "GIT_EXTERNAL_DIFF",
    "GIT_DIFF_OPTS",
    "GIT_REFLOG_ACTION",
    "GIT_ICASE_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "LANGUAGE",
];

const SET_ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GCM_INTERACTIVE", "never"),
    ("GIT_PAGER", "cat"),
    ("PAGER", "cat"),
    ("GIT_EDITOR", ":"),
    ("GIT_SEQUENCE_EDITOR", ":"),
    ("GIT_MERGE_AUTOEDIT", "no"),
    ("LC_ALL", "C"),
    ("LANG", "C"),
    ("GIT_LITERAL_PATHSPECS", "1"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_ADVICE", "0"),
];

/// `-c` overrides applied to every command. They neutralise user configuration that
/// would change output formats, prompt, sign, spawn background work, or run hooks.
fn base_config() -> Vec<String> {
    let mut c: Vec<String> = [
        "core.quotepath=false",
        "color.ui=false",
        "core.pager=cat",
        "core.fsmonitor=false",
        "core.safecrlf=false",
        "commit.gpgsign=false",
        "tag.gpgsign=false",
        "gc.auto=0",
        "maintenance.auto=false",
        "merge.autostash=false",
        "rebase.autostash=false",
        "log.showsignature=false",
        "i18n.logoutputencoding=UTF-8",
        "diff.suppressblankempty=false",
        "submodule.recurse=false",
        "branch.autosetupmerge=false",
        "worktree.guessremote=false",
        "advice.detachedhead=false",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    // Hooks are disabled by pointing hooksPath at a location that can never hold files.
    if cfg!(windows) {
        c.push("core.hookspath=NUL".into());
        c.push("core.longpaths=true".into());
    } else {
        c.push("core.hookspath=/dev/null".into());
    }
    c
}

#[derive(Debug)]
pub(crate) struct Runner {
    opts: GitOptions,
    config: Vec<String>,
}

pub(crate) struct Output {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
    pub fn stderr_string(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_string()
    }
    /// stdout as lossy UTF-8 with trailing newlines removed.
    pub fn stdout_trimmed(&self) -> String {
        let s = String::from_utf8_lossy(&self.stdout);
        s.trim_end_matches(['\n', '\r']).to_string()
    }
}

impl Runner {
    pub fn new(opts: GitOptions) -> Self {
        Runner {
            opts,
            config: base_config(),
        }
    }

    pub fn cmd(&self, cwd: &Path) -> GitCmd<'_> {
        GitCmd {
            runner: self,
            cwd: cwd.to_path_buf(),
            args: Vec::new(),
            env: Vec::new(),
            stdin: None,
        }
    }
}

pub(crate) struct GitCmd<'r> {
    runner: &'r Runner,
    cwd: PathBuf,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    stdin: Option<Vec<u8>>,
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

impl<'r> GitCmd<'r> {
    pub fn arg(mut self, a: impl AsRef<OsStr>) -> Self {
        self.args.push(a.as_ref().to_os_string());
        self
    }

    pub fn args<I, S>(mut self, it: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for a in it {
            self.args.push(a.as_ref().to_os_string());
        }
        self
    }

    pub fn env(mut self, k: impl AsRef<OsStr>, v: impl AsRef<OsStr>) -> Self {
        self.env
            .push((k.as_ref().to_os_string(), v.as_ref().to_os_string()));
        self
    }

    pub fn stdin(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(data.into());
        self
    }

    fn describe(&self) -> String {
        self.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn build(&self) -> Command {
        let mut c = Command::new(&self.runner.opts.program);
        c.current_dir(&self.cwd);
        for k in REMOVED_ENV {
            c.env_remove(k);
        }
        for (k, v) in SET_ENV {
            c.env(k, v);
        }
        for (k, v) in &self.runner.opts.extra_env {
            c.env(k, v);
        }
        for (k, v) in &self.env {
            c.env(k, v);
        }
        c.arg("--no-pager");
        for cfg in &self.runner.config {
            c.arg("-c").arg(cfg);
        }
        c.args(&self.args);
        c.stdin(if self.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        c.stdout(Stdio::piped());
        c.stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c
    }

    /// Runs the command and returns its output whatever the exit code.
    pub fn output(self) -> Result<Output> {
        let mut cmd = self.build();
        let spawn_err = |e: std::io::Error| Error::Spawn {
            program: self.runner.opts.program.display().to_string(),
            source: e,
        };
        let out = match &self.stdin {
            None => cmd.output().map_err(spawn_err)?,
            Some(data) => {
                let mut child = cmd.spawn().map_err(spawn_err)?;
                let mut pipe = child.stdin.take().expect("stdin was piped");
                let data = data.clone();
                // Write from a separate thread so a large stdout cannot deadlock us.
                let writer = std::thread::spawn(move || {
                    let _ = pipe.write_all(&data);
                    drop(pipe);
                });
                let out = child.wait_with_output().map_err(spawn_err)?;
                let _ = writer.join();
                out
            }
        };
        Ok(Output {
            code: out.status.code(),
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    /// Runs the command; a non-zero exit is an [`Error::Git`].
    pub fn run(self) -> Result<Output> {
        self.run_ok(&[0])
    }

    /// Runs the command; exit codes outside `ok` are an [`Error::Git`].
    pub fn run_ok(self, ok: &[i32]) -> Result<Output> {
        let args = self.describe();
        let cwd = self.cwd.clone();
        let out = self.output()?;
        match out.code {
            Some(c) if ok.contains(&c) => Ok(out),
            code => Err(Error::Git {
                args,
                cwd,
                code,
                stderr: out.stderr_string(),
            }),
        }
    }

    /// Runs the command and returns trimmed stdout.
    pub fn stdout(self) -> Result<String> {
        Ok(self.run()?.stdout_trimmed())
    }
}

/// Builds an [`Error::Git`] from a finished command, for callers using `output()`.
pub(crate) fn git_error(args: &str, cwd: &Path, out: &Output) -> Error {
    Error::Git {
        args: args.to_string(),
        cwd: cwd.to_path_buf(),
        code: out.code,
        stderr: out.stderr_string(),
    }
}
