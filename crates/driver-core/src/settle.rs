//! Settle hooks: when an Implementer's work is settled (its changeset merged, or its card
//! sent to done by `session.stop` or `review.discard`), the project's `settle_command`
//! runs in its worktree before the worktree is removed, e.g. `docker compose down`. With
//! `stop_on_settle`, processes the core started that still run from the worktree are
//! stopped as well.
//!
//! Hooks run one at a time across the core (two merges back to back do not tear down
//! shared services at once), and each is recorded on the session like the worktree
//! setup: `task_started` / `task_finished` with task id [`SETTLE_TASK`], kind `settle`.
//! A failure is recorded and logged; it never stops the merge or the removal.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use driver_proto::audit::CheckStatus;
use driver_proto::{EventData, Preset, SessionId, WorkspaceKind};

use crate::app::{App, ProjectCtx};
use crate::review::blocking;
use crate::sessions::SessionEntry;
use crate::util;

/// `task_id` of the settle hook's task events.
pub const SETTLE_TASK: &str = "worktree-settle";

/// How long `settle_command` may run.
pub const SETTLE_TIMEOUT: Duration = Duration::from_secs(300);

/// One hook at a time, across all projects.
static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// [`run`] for an Implementer session in a worktree; nothing for other sessions.
pub async fn for_session(app: &Arc<App>, s: &Arc<SessionEntry>, why: &str) {
    let rec = s.snapshot();
    if rec.preset != Preset::Implementer || rec.workspace.kind != WorkspaceKind::Worktree {
        return;
    }
    run(app, &s.project, &s.id, Path::new(&rec.workspace.path), why).await;
}

/// Run the project's settle hook for session `sid` in `worktree` (`why`: e.g. `merged`).
/// Nothing happens without `settle_command` and `stop_on_settle`, or when the worktree is
/// gone or not in the project's worktree area.
pub async fn run(app: &Arc<App>, p: &Arc<ProjectCtx>, sid: &SessionId, worktree: &Path, why: &str) {
    let settings = p.settings();
    let command = settings
        .settle_command
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    if command.is_none() && !settings.stop_on_settle {
        return;
    }
    // Only ever a session worktree: never the user's checkout.
    if !worktree.is_dir() || !worktree.starts_with(app.paths.worktrees_dir(&p.id)) {
        return;
    }
    let _one = RUNNING.lock().await;
    let what = match (&command, settings.stop_on_settle) {
        (Some(c), true) => format!("{c} (then stop processes running from the worktree)"),
        (Some(c), false) => c.clone(),
        (None, _) => "stop processes running from the worktree".to_string(),
    };
    app.record(
        p,
        Some(sid),
        EventData::TaskStarted {
            task_id: SETTLE_TASK.into(),
            tool_use_id: None,
            description: what,
            kind: Some("settle".into()),
            background: false,
        },
    );
    let mut status = "completed";
    let mut notes: Vec<String> = Vec::new();
    if let Some(c) = command.clone() {
        let dir = worktree.to_path_buf();
        let r = blocking(move || {
            Ok(driver_audit::checks::run_command("settle", &c, &dir, SETTLE_TIMEOUT, 16 * 1024))
        })
        .await;
        match r {
            Ok(r) => {
                tracing::info!(session = %sid, status = ?r.status, ms = r.duration_ms, "settle ({why}): {}", command.as_deref().unwrap_or(""));
                status = match r.status {
                    CheckStatus::Passed => "completed",
                    CheckStatus::TimedOut => "timed out",
                    _ => "failed",
                };
                if !r.message.is_empty() {
                    notes.push(r.message);
                }
            }
            Err(e) => {
                status = "failed";
                notes.push(e.to_string());
            }
        }
    }
    if settings.stop_on_settle {
        match stop_processes_in(worktree).await {
            Ok(stopped) if stopped.is_empty() => notes.push("No processes were running from the worktree.".into()),
            Ok(stopped) => notes.push(format!("Stopped {}.", stopped.join(", "))),
            Err(e) => {
                tracing::warn!(session = %sid, "settle: cannot stop processes: {e}");
                notes.push(format!("Could not stop processes: {e}"));
            }
        }
    }
    app.record(
        p,
        Some(sid),
        EventData::TaskFinished {
            task_id: SETTLE_TASK.into(),
            status: status.into(),
            summary: (!notes.is_empty()).then(|| notes.join("\n")),
        },
    );
}

/// Stop the processes the core started (descendants of this process) that run from `dir`:
/// executable in it or command line naming it (Windows), working directory or executable
/// in it (Linux). A program the user opened on the worktree (an editor, a terminal) is not
/// a descendant and is left alone. Returns `<pid> <name>` of each. Never this process.
pub async fn stop_processes_in(dir: &Path) -> std::io::Result<Vec<String>> {
    let dir = dir.to_path_buf();
    if dir.as_os_str().is_empty() || !dir.is_absolute() {
        return Ok(Vec::new());
    }
    stop_in(dir).await
}

#[cfg(windows)]
async fn stop_in(dir: PathBuf) -> std::io::Result<Vec<String>> {
    let back = dir.to_string_lossy().trim_end_matches(['\\', '/']).replace('/', "\\").to_lowercase();
    let fwd = back.replace('\\', "/");
    let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
    // A process counts as the core's when walking up ParentProcessId reaches the core.
    // CreationDate guards against a reused pid: a parent must be older than its child.
    let script = format!(
        "$b = {b}; $f = {f}; $me = {me}; \
         $all = @{{}}; Get-CimInstance Win32_Process | ForEach-Object {{ $all[[int]$_.ProcessId] = $_ }}; \
         function Test-Ours($p) {{ for ($i = 0; $i -lt 64; $i++) {{ \
           $pp = $all[[int]$p.ParentProcessId]; \
           if (-not $pp -or $pp.ProcessId -eq $p.ProcessId -or $pp.CreationDate -gt $p.CreationDate) {{ return $false }}; \
           if ($pp.ProcessId -eq $me) {{ return $true }}; $p = $pp }}; return $false }}; \
         $all.Values | Where-Object {{ $_.ProcessId -ne $PID -and $_.ProcessId -ne $me -and \
         (($_.ExecutablePath -and $_.ExecutablePath.ToLowerInvariant().StartsWith($b + '\\')) -or \
         ($_.CommandLine -and ($_.CommandLine.ToLowerInvariant().Contains($b) -or $_.CommandLine.ToLowerInvariant().Contains($f)))) -and \
         (Test-Ours $_) }} | \
         ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue; \"$($_.ProcessId) $($_.Name)\" }}",
        b = quote(&back),
        f = quote(&fwd),
        me = std::process::id(),
    );
    let mut cmd = util::tokio_command("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "listing processes timed out"))??;
    if !out.status.success() {
        return Err(std::io::Error::other(util::one_line(&String::from_utf8_lossy(&out.stderr), 300)));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

#[cfg(unix)]
async fn stop_in(dir: PathBuf) -> std::io::Result<Vec<String>> {
    blocking_io(move || {
        let me = std::process::id();
        let mut stopped = Vec::new();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Ok(stopped); // no procfs (macOS): nothing to look at
        };
        for e in entries.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            if pid == me {
                continue;
            }
            let inside = |link: &str| {
                std::fs::read_link(e.path().join(link)).is_ok_and(|p| p.starts_with(&dir))
            };
            if (inside("cwd") || inside("exe")) && descends_from(pid, me) {
                let name = std::fs::read_to_string(e.path().join("comm")).unwrap_or_default();
                // SAFETY: plain syscall on a pid we just read.
                if unsafe { libc::kill(pid as i32, libc::SIGKILL) } == 0 {
                    stopped.push(format!("{pid} {}", name.trim()));
                }
            }
        }
        Ok(stopped)
    })
    .await
}

/// Whether walking up the parents of `pid` (from `/proc/<pid>/stat`) reaches `ancestor`.
#[cfg(unix)]
fn descends_from(mut pid: u32, ancestor: u32) -> bool {
    for _ in 0..64 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        // `pid (comm) state ppid ...`; comm may hold spaces and parens, so split after the last ')'.
        let Some(ppid) = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .and_then(|p| p.parse::<u32>().ok())
        else {
            return false;
        };
        if ppid == ancestor {
            return true;
        }
        if ppid <= 1 || ppid == pid {
            return false;
        }
        pid = ppid;
    }
    false
}

#[cfg(unix)]
async fn blocking_io<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?
}

#[cfg(not(any(windows, unix)))]
async fn stop_in(_dir: PathBuf) -> std::io::Result<Vec<String>> {
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process whose command line names the directory is stopped; one elsewhere is not.
    #[cfg(windows)]
    #[tokio::test]
    async fn processes_running_from_a_directory_are_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let start = |d: &Path| {
            // A comment naming the directory puts it on the command line.
            let mut c = util::tokio_command("powershell");
            c.args(["-NoProfile", "-Command", &format!("Start-Sleep 60 # {}", d.display())])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            c.spawn().unwrap()
        };
        let mut inside = start(dir.path());
        let mut outside = start(other.path());
        tokio::time::sleep(Duration::from_millis(500)).await;
        let stopped = stop_processes_in(dir.path()).await.unwrap();
        let pid = inside.id().unwrap();
        assert!(stopped.iter().any(|l| l.starts_with(&format!("{pid} "))), "{stopped:?}");
        let status = tokio::time::timeout(Duration::from_secs(10), inside.wait()).await.unwrap().unwrap();
        assert!(!status.success());
        assert!(outside.try_wait().unwrap().is_none(), "the other one still runs");
        outside.kill().await.unwrap();
    }

    /// A process naming the directory that the core did not start (here: started by WMI,
    /// so its parent is the WMI host) is left alone.
    #[cfg(windows)]
    #[tokio::test]
    async fn processes_the_core_did_not_start_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let line = format!("powershell -NoProfile -Command Start-Sleep 60 # {}", dir.path().display());
        let script = format!(
            "(Invoke-CimMethod Win32_Process -MethodName Create -Arguments @{{CommandLine = '{}'}}).ProcessId",
            line.replace('\'', "''")
        );
        let out = util::tokio_command("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .await
            .unwrap();
        let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let stopped = stop_processes_in(dir.path()).await.unwrap();
        let alive = util::tokio_command("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &format!("[bool](Get-Process -Id {pid} -ErrorAction SilentlyContinue)")])
            .output()
            .await
            .unwrap();
        let _ = util::tokio_command("taskkill").args(["/F", "/PID", &pid.to_string()]).output().await;
        assert!(!stopped.iter().any(|l| l.starts_with(&format!("{pid} "))), "{stopped:?}");
        assert_eq!(String::from_utf8_lossy(&alive.stdout).trim(), "True");
    }
}
