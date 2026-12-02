//! The project manager: which session it is, how its settings read, its reports. Pure.

use crate::core::{ManagerCards, ManagerDispatch, ManagerNewCards, ManagerReport, Session};

/// The project's manager: a session in the manage scope that has not ended. The core allows one
/// per project. An idle manager still counts: it wakes when something happens.
pub fn manager(sessions: &[Session]) -> Option<&Session> {
    sessions.iter().find(|s| s.is_manager() && !s.state.is_final())
}

/// How it starts sessions, in the order Settings lists them: the value, the setting's label and
/// the short form the board's pill shows.
pub const DISPATCH: [(ManagerDispatch, &str, &str); 3] = [
    (ManagerDispatch::Auto, "Starts sessions itself", "starts sessions"),
    (ManagerDispatch::Confirm, "Asks me before each start", "asks first"),
    (ManagerDispatch::Off, "Only watches and reports", "watches only"),
];

/// Which ready cards it may start, with Settings' labels.
pub const CARDS: [(ManagerCards, &str); 3] = [
    (ManagerCards::All, "Every ready card"),
    (ManagerCards::Agent, "Only cards an agent wrote"),
    (ManagerCards::User, "Only cards I wrote"),
];

/// Where the cards it creates go, with Settings' labels.
pub const NEW_CARDS: [(ManagerNewCards, &str); 2] = [
    (ManagerNewCards::Backlog, "Backlog: I move them to Ready"),
    (ManagerNewCards::Ready, "Ready: it may start them itself"),
];

/// The pill's short form of a dispatch mode.
pub fn dispatch_short(d: ManagerDispatch) -> &'static str {
    DISPATCH.iter().find(|(x, _, _)| *x == d).map_or("", |(_, _, short)| *short)
}

/// Adds reports to `list`, newest first. A report already there (same seq) is kept once, so a
/// fetch that races the live notifications cannot double one.
pub fn merge_reports(list: &mut Vec<ManagerReport>, new: impl IntoIterator<Item = ManagerReport>) {
    for r in new {
        match list.iter_mut().find(|x| x.seq == r.seq) {
            Some(x) => *x = r,
            None => list.push(r),
        }
    }
    list.sort_by(|a, b| b.seq.cmp(&a.seq));
}

/// Reports that ask the user to act.
pub fn needs_user(list: &[ManagerReport]) -> usize {
    list.iter().filter(|r| r.needs_user).count()
}

/// The setting's label of a dispatch mode.
pub fn dispatch_label(d: ManagerDispatch) -> &'static str {
    DISPATCH.iter().find(|(x, _, _)| *x == d).map_or("", |(_, label, _)| *label)
}

/// How long ago `at_ms` was, at `now_ms`: "just now", "4 min ago", "3 h ago", "2 d ago".
pub fn ago(now_ms: i64, at_ms: i64) -> String {
    let s = (now_ms - at_ms).max(0) / 1000;
    match s {
        0..=44 => "just now".into(),
        45..=3599 => format!("{} min ago", (s + 30) / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86_400),
    }
}

/// Now, in milliseconds since the epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{fixtures, SessionState, ToolScope};

    fn report(seq: i64, summary: &str) -> ManagerReport {
        ManagerReport { seq, session_id: "s-pm".into(), at_ms: seq * 1000, summary: summary.into(), details: String::new(), needs_user: false }
    }

    fn seqs(list: &[ManagerReport]) -> Vec<i64> {
        list.iter().map(|r| r.seq).collect()
    }

    #[test]
    fn reports_are_newest_first_and_kept_once() {
        let mut list = Vec::new();
        // Oldest first, as `events.query` returns them.
        merge_reports(&mut list, [report(3, "a"), report(8, "b"), report(5, "c")]);
        assert_eq!(seqs(&list), [8, 5, 3]);
        // A live report, then the same ones again from a fetch that raced it.
        merge_reports(&mut list, [report(12, "d")]);
        merge_reports(&mut list, [report(3, "a"), report(5, "c"), report(8, "b"), report(12, "d")]);
        assert_eq!(seqs(&list), [12, 8, 5, 3]);
        assert_eq!(list[0].summary, "d");
    }

    #[test]
    fn the_manager_is_its_open_manage_scope_session() {
        let mut sessions = fixtures::sessions();
        sessions.retain(|s| !s.is_manager());
        assert!(manager(&sessions).is_none(), "no manager in the list");
        sessions[1].tool_scope = ToolScope::Manage;
        sessions[1].card_id = None;
        assert_eq!(manager(&sessions).map(|s| s.id.as_str()), Some(sessions[1].id.as_str()));
        sessions[1].state = SessionState::Idle;
        assert!(manager(&sessions).is_some(), "idle still runs");
        sessions[1].state = SessionState::Finished;
        assert!(manager(&sessions).is_none(), "ended");
    }

    #[test]
    fn every_dispatch_mode_has_a_label() {
        for d in [ManagerDispatch::Auto, ManagerDispatch::Confirm, ManagerDispatch::Off] {
            assert!(!dispatch_short(d).is_empty());
            assert!(!dispatch_label(d).is_empty());
        }
        assert_eq!(dispatch_label(ManagerDispatch::default()), "Asks me before each start");
    }

    #[test]
    fn report_times_read_as_ago() {
        let now = 10_000_000_000;
        assert_eq!(ago(now, now - 10_000), "just now");
        assert_eq!(ago(now, now - 6 * 60_000), "6 min ago");
        assert_eq!(ago(now, now - 3 * 3_600_000), "3 h ago");
        assert_eq!(ago(now, now - 50 * 3_600_000), "2 d ago");
        assert_eq!(ago(now, now + 5_000), "just now", "a clock a little ahead");
    }

    #[test]
    fn the_mock_manager_has_reports_and_one_needs_you() {
        let turns = fixtures::manager_turns();
        assert!((3..=4).contains(&turns.len()));
        assert_eq!(turns.iter().filter(|t| t.needs_user).count(), 1);
        assert!(fixtures::sessions().iter().any(|s| s.is_manager() && s.card_id.is_none()));
    }
}
