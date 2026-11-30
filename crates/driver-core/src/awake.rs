//! Keeps the computer awake while sessions work.
//!
//! While a session of a project with `keep_awake` (default on) is starting or running,
//! has background tasks, or has a resume armed for the reset of a usage limit, the core
//! asks Windows not to sleep (`SetThreadExecutionState(ES_CONTINUOUS |
//! ES_SYSTEM_REQUIRED)`). The display may still turn off. The request belongs to the thread
//! that made it, so one dedicated thread holds it and takes its orders over a channel; it
//! is released [`GRACE`] after the last such session stopped, and when the core exits.
//! Other platforms do nothing.

use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use driver_proto::{LimitAction, Session, SessionState};

use crate::app::App;

/// How long the hold outlasts the last working session (a session between two turns
/// should not let the machine fall asleep).
pub const GRACE: Duration = Duration::from_secs(120);
/// How often the sessions are looked at.
const POLL: Duration = Duration::from_secs(15);

/// Whether a session keeps the machine awake.
pub fn wants_awake(s: &Session) -> bool {
    matches!(s.state, SessionState::Starting | SessionState::Running)
        || s.background_tasks > 0
        || s
            .usage_limit
            .as_ref()
            .is_some_and(|u| u.action == LimitAction::Resume)
}

/// Hold or release, with the grace period after the last active moment.
#[derive(Debug, Default)]
pub struct Hold {
    held: bool,
    idle_since: Option<Instant>,
}

impl Hold {
    /// One look at the sessions at `now`. Returns the new state when it changes.
    pub fn step(&mut self, active: bool, now: Instant, grace: Duration) -> Option<bool> {
        if active {
            self.idle_since = None;
            if self.held {
                return None;
            }
            self.held = true;
            return Some(true);
        }
        if !self.held {
            return None;
        }
        let since = *self.idle_since.get_or_insert(now);
        if now.duration_since(since) < grace {
            return None;
        }
        self.held = false;
        self.idle_since = None;
        Some(false)
    }
}

/// Start the holder thread and the task that watches the sessions.
pub fn start(app: &Arc<App>) {
    let (tx, rx) = mpsc::channel::<bool>();
    if let Err(e) = std::thread::Builder::new()
        .name("keep-awake".into())
        .spawn(move || {
            while let Ok(on) = rx.recv() {
                let _ = set(on);
            }
            let _ = set(false);
        })
    {
        tracing::warn!("cannot start the keep-awake thread: {e}");
        return;
    }
    let weak = Arc::downgrade(app);
    let mut stop = app.shutdown_rx();
    tokio::spawn(async move {
        let mut hold = Hold::default();
        let mut tick = tokio::time::interval(POLL);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = stop.changed() => break,
            }
            let Some(app) = weak.upgrade() else { break };
            let active = app
                .sessions_of(None)
                .iter()
                .any(|s| s.project.settings().keep_awake && wants_awake(&s.snapshot()));
            if let Some(on) = hold.step(active, Instant::now(), GRACE) {
                tracing::info!("{} the machine awake", if on { "keeping" } else { "no longer keeping" });
                if tx.send(on).is_err() {
                    break;
                }
            }
        }
        // Dropping the sender ends the thread, which releases the hold.
    });
}

#[cfg(windows)]
fn set(on: bool) -> bool {
    use windows_sys::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
    let flags = if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
    // SAFETY: no pointers; it only changes this thread's execution state.
    let ok = unsafe { SetThreadExecutionState(flags) } != 0;
    if !ok {
        tracing::warn!("SetThreadExecutionState failed");
    }
    ok
}

#[cfg(not(windows))]
fn set(_on: bool) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hold_can_be_taken_and_released() {
        // On its own thread, like the holder: the request ends with the thread anyway.
        std::thread::spawn(|| assert!(set(true) && set(false))).join().unwrap();
    }

    #[test]
    fn hold_starts_at_once_and_ends_after_the_grace() {
        let grace = Duration::from_secs(120);
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut h = Hold::default();
        assert_eq!(h.step(false, at(0), grace), None, "nothing runs: nothing to release");
        assert_eq!(h.step(true, at(15), grace), Some(true));
        assert_eq!(h.step(true, at(30), grace), None);
        assert_eq!(h.step(false, at(45), grace), None, "grace starts");
        assert_eq!(h.step(false, at(150), grace), None);
        // Active again inside the grace: the grace starts over afterwards.
        assert_eq!(h.step(true, at(160), grace), None);
        assert_eq!(h.step(false, at(175), grace), None);
        assert_eq!(h.step(false, at(290), grace), None);
        assert_eq!(h.step(false, at(295), grace), Some(false));
        assert_eq!(h.step(false, at(400), grace), None);
        assert_eq!(h.step(true, at(415), grace), Some(true));
    }

    #[test]
    fn working_sessions_and_armed_resumes_keep_it_awake() {
        let mut s: Session = serde_json::from_value(serde_json::json!({
            "id": "s1", "project_id": "p", "card_id": null, "title": "t", "backend": "fake",
            "preset": "implementer", "model": null, "state": "idle", "live": true,
            "workspace": {"kind": "checkout", "path": "x", "branch": null, "base_branch": null, "base_commit": null},
            "backend_session_id": null, "changeset_id": null, "usage": serde_json::to_value(driver_proto::Usage::default()).unwrap(),
            "created": "2026-11-30T10:00:00Z", "updated": "2026-11-30T10:00:00Z"
        }))
        .unwrap();
        assert!(!wants_awake(&s));
        s.state = SessionState::Running;
        assert!(wants_awake(&s));
        s.state = SessionState::WaitingPermission;
        assert!(!wants_awake(&s), "waiting for the user is not work");
        s.state = SessionState::Idle;
        s.background_tasks = 1;
        assert!(wants_awake(&s));
        s.background_tasks = 0;
        let mut stop = driver_proto::UsageLimitStop {
            resets_at: "2026-11-30T14:00:00Z".into(),
            turn: 1,
            action: LimitAction::Snooze,
            fire_at: "2026-11-30T14:01:30Z".into(),
            limit_type: None,
        };
        s.usage_limit = Some(stop.clone());
        assert!(!wants_awake(&s), "a snooze needs no awake machine");
        stop.action = LimitAction::Resume;
        s.usage_limit = Some(stop);
        assert!(wants_awake(&s));
    }
}
