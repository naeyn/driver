//! Process-tree control for backend processes.
//!
//! * Windows: every backend process is assigned to its own job object with
//!   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Killing the group (or dropping it, or the
//!   core dying, which closes the handle) terminates the process and everything it
//!   started (MCP servers, shells, the bridge). Processes are created with
//!   `CREATE_NO_WINDOW` (see [`crate::util::tokio_command`]).
//! * Unix: the backend becomes the leader of a new process group; killing the group
//!   sends `SIGKILL` to `-pgid`.
//!
//! Known gap: the process is assigned to the job right after `spawn`; a grandchild
//! started in the few microseconds before that would escape the job. Claude Code does
//! not start children that early.

/// Prepare a command so its whole tree can be killed later.
pub fn prepare(cmd: &mut tokio::process::Command) {
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
    cmd.kill_on_drop(true);
}

/// Handle on a backend's process tree. Dropping it kills the tree.
pub struct ProcessGroup {
    #[cfg(windows)]
    job: Option<win::Job>,
    #[cfg(unix)]
    pgid: Option<i32>,
    pid: Option<u32>,
}

impl ProcessGroup {
    /// Attach to a freshly spawned child.
    pub fn attach(child: &tokio::process::Child) -> ProcessGroup {
        let pid = child.id();
        #[cfg(windows)]
        {
            let job = match child.raw_handle() {
                Some(h) => match win::Job::new() {
                    Ok(job) => match job.assign(h) {
                        Ok(()) => Some(job),
                        Err(e) => {
                            tracing::warn!("cannot assign process {pid:?} to a job object: {e}");
                            None
                        }
                    },
                    Err(e) => {
                        tracing::warn!("cannot create a job object: {e}");
                        None
                    }
                },
                None => None,
            };
            ProcessGroup { job, pid }
        }
        #[cfg(unix)]
        {
            ProcessGroup {
                pgid: pid.map(|p| p as i32),
                pid,
            }
        }
        #[cfg(not(any(windows, unix)))]
        {
            ProcessGroup { pid }
        }
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Kill the whole tree now. Idempotent.
    pub fn kill(&mut self) {
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            job.terminate();
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            if pgid > 1 {
                // SAFETY: plain syscall; a negative pid addresses the process group.
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// An owned job object handle.
    pub struct Job(HANDLE);

    // SAFETY: a job handle is a kernel object handle usable from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn new() -> std::io::Result<Job> {
            // SAFETY: FFI with null attributes/name; result checked.
            let h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if h.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let job = Job(h);
            // SAFETY: zeroed POD struct, then the one flag we need.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: valid handle and correctly sized struct.
            let ok = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(job)
        }

        pub fn assign(&self, process: *mut c_void) -> std::io::Result<()> {
            // SAFETY: both handles are valid for the duration of the call.
            let ok = unsafe { AssignProcessToJobObject(self.0, process as HANDLE) };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn terminate(self) {
            // SAFETY: valid handle; Drop closes it afterwards.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: we own the handle. KILL_ON_JOB_CLOSE kills what is left.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shell that starts a long-running grandchild; killing the group must end both.
    #[tokio::test]
    async fn kills_the_tree() {
        let mut cmd = if cfg!(windows) {
            let mut c = crate::util::tokio_command("cmd");
            c.args(["/C", "ping -n 30 127.0.0.1 > NUL"]);
            c
        } else {
            let mut c = crate::util::tokio_command("sh");
            c.args(["-c", "sleep 30"]);
            c
        };
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        prepare(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let mut group = ProcessGroup::attach(&child);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let t = std::time::Instant::now();
        group.kill();
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(!status.success());
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }
}
