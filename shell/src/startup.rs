//! Startup timing: time from process creation (as recorded by the OS) to the first presented frame.

use std::time::{SystemTime, UNIX_EPOCH};

fn now_unix_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
}

/// Process creation time in Unix milliseconds, from the OS. Includes loader time before `main`.
#[cfg(windows)]
fn process_created_unix_ms() -> Option<f64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: GetCurrentProcess returns a pseudo handle; all out-pointers are valid FILETIMEs.
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    let ticks = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
    // FILETIME counts 100 ns ticks since 1601-01-01.
    const EPOCH_DIFF_MS: f64 = 11_644_473_600_000.0;
    Some(ticks as f64 / 10_000.0 - EPOCH_DIFF_MS)
}

#[cfg(not(windows))]
fn process_created_unix_ms() -> Option<f64> {
    None
}

/// Milliseconds since the process was created, or since `fallback` (main entry) if the OS time is
/// unavailable.
pub fn elapsed_since_process_start(fallback: std::time::Instant) -> (f64, &'static str) {
    match process_created_unix_ms() {
        Some(created) => (now_unix_ms() - created, "process creation"),
        None => (fallback.elapsed().as_secs_f64() * 1000.0, "main()"),
    }
}

/// Startup probe: append `label ms` to the file named by `DRIVER_PROBE_OUT`, if set.
pub fn probe_mark(label: &str, fallback: std::time::Instant) {
    let (ms, _) = elapsed_since_process_start(fallback);
    if let Ok(p) = std::env::var("DRIVER_PROBE_OUT") {
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{label} {ms:.1}
").as_bytes()));
    }
}
