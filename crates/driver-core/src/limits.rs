//! Usage-limit stops: when the backend's usage limit stopped a turn (rate-limit status
//! `rejected`, or a turn error naming a reset time), the session records it in
//! `usage_limit` and, by the project's `usage_limit_action` or `session.limit_action`,
//! arms a timer for the reset plus [`MARGIN_SECS`]:
//!
//! - `resume`: the core resumes the session with [`LIMIT_CONTINUE_PROMPT`];
//! - `snooze`: nothing is sent; at the reset the core says the session can continue
//!   (an inbox notice and `session.limit_reset`);
//! - `off`: only offered.
//!
//! The timer lives in the session record, so it survives a core restart
//! ([`rearm`] from `sessions::recover`). One timer per (session, turn, reset time):
//! arming it again changes nothing, and a timer fires only while the record still
//! holds exactly the stop it was armed for. At fire time sessions that finished, were
//! stopped or taken over, are busy, wait for a permission or an answer, or paused at
//! their token gate are skipped.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use driver_proto::notifications::SessionLimitReset;
use driver_proto::notifications::SessionLimitResetParams;
use driver_proto::{
    EventData, LimitAction, MessageOrigin, Session, SessionState, Timestamp, TurnOutcome,
    UsageLimitStop,
};

use crate::app::App;
use crate::error::{CoreError, CoreResult};
use crate::sessions::{self, SessionEntry};
use crate::util;

/// Seconds after the reported reset before the core acts: the backend's clock and
/// ours differ a little, and a resume right at the reset can still be refused.
pub const MARGIN_SECS: i64 = 90;

/// Sent when the core resumes a session at the reset.
pub const LIMIT_CONTINUE_PROMPT: &str =
    "The usage limit has reset. Continue where you left off; your previous turn was stopped by the usage limit.";

/// Whether a turn was stopped by the usage limit, and when it resets. `hit`: a
/// `rejected` rate-limit status seen during the turn (reset time, window). Otherwise a
/// failed turn whose error names a usage limit and a reset time (see
/// [`reset_from_text`]).
pub fn detect(
    hit: Option<(Timestamp, Option<String>)>,
    outcome: TurnOutcome,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> Option<(Timestamp, Option<String>)> {
    if outcome == TurnOutcome::Completed {
        return None;
    }
    // A `rejected` status is kept until the stream reports another; one whose reset
    // is long past is stale.
    let stale = |at: &str| util::parse_ts(at).is_some_and(|t| t < now - Duration::minutes(30));
    if let Some(h) = hit.filter(|h| !stale(&h.0)) {
        return Some(h);
    }
    if outcome != TurnOutcome::Error {
        return None;
    }
    let at = reset_from_text(error?, now)?;
    Some((at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true), None))
}

/// The reset time in a usage-limit error, leniently: the text must name a limit
/// (`usage limit`, `rate limit`, `hit your limit`, `429`) and carry the time as unix
/// seconds (`...limit reached|1767225600`, `resets at 1767225600`) or as an RFC 3339
/// timestamp. Times more than a day in the past or more than eight days ahead are
/// ignored. `None` when there is no such time (the stop is then not recognised).
pub fn reset_from_text(text: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let lower = text.to_ascii_lowercase();
    let limit = ["usage limit", "rate limit", "rate_limit", "hit your limit", "429"]
        .iter()
        .any(|k| lower.contains(k));
    if !limit {
        return None;
    }
    let plausible = |t: DateTime<Utc>| t > now - Duration::days(1) && t < now + Duration::days(8);
    let tokens = text.split(|c: char| c.is_whitespace() || matches!(c, '|' | ',' | ';' | '(' | ')' | '"' | '\''));
    for tok in tokens {
        let tok = tok.trim_end_matches(['.', ':']);
        if tok.len() >= 10 && tok.len() <= 11 && tok.bytes().all(|b| b.is_ascii_digit()) {
            if let Some(t) = tok.parse::<i64>().ok().and_then(|s| DateTime::from_timestamp(s, 0)) {
                if plausible(t) {
                    return Some(t);
                }
            }
        }
        if let Ok(t) = DateTime::parse_from_rfc3339(tok) {
            let t = t.with_timezone(&Utc);
            if plausible(t) {
                return Some(t);
            }
        }
    }
    None
}

/// When the core acts for a reset at `resets_at`.
pub fn fire_at(resets_at: &str) -> Option<DateTime<Utc>> {
    util::parse_ts(resets_at).map(|t| t + Duration::seconds(MARGIN_SECS))
}

/// The stop to record for a limit seen at the end of turn `turn`; `None` when the
/// session already holds the stop for this turn and reset (arming is idempotent).
pub fn next_stop(
    current: Option<&UsageLimitStop>,
    turn: u32,
    resets_at: &str,
    limit_type: Option<String>,
    action: LimitAction,
) -> Option<UsageLimitStop> {
    if current.is_some_and(|u| u.turn == turn && u.resets_at == resets_at) {
        return None;
    }
    let fire = fire_at(resets_at)?;
    Some(UsageLimitStop {
        resets_at: resets_at.to_string(),
        turn,
        action,
        fire_at: fire.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        limit_type,
    })
}

/// Why an armed timer does nothing for this session now; `None`: go ahead.
pub fn skip_reason(rec: &Session) -> Option<&'static str> {
    if rec.state == SessionState::Finished {
        return Some("the session has finished");
    }
    if rec.state == SessionState::TakenOver {
        return Some("the session is taken over");
    }
    if rec.stopping {
        return Some("the session is stopping");
    }
    if rec.state.is_waiting() {
        return Some("the session waits for a permission or an answer");
    }
    if rec.state.is_busy() {
        return Some("the session is already working");
    }
    if rec.token_gate.is_some_and(|g| g.pause) {
        return Some("the session paused at its token limit");
    }
    None
}

/// A turn of `s` was stopped by the usage limit (called when the turn ends).
pub fn stopped(app: &Arc<App>, s: &Arc<SessionEntry>, resets_at: Timestamp, limit_type: Option<String>) {
    let action = s.project.settings().usage_limit_action;
    let rec = s.snapshot();
    let turn = rec.usage.turns + rec.usage.partial_turns;
    let Some(stop) = next_stop(rec.usage_limit.as_ref(), turn, &resets_at, limit_type, action) else {
        return;
    };
    tracing::info!(session = %s.id, resets_at = %stop.resets_at, action = action.as_str(), "turn stopped by the usage limit");
    s.update(app, |r| r.usage_limit = Some(stop.clone()));
    schedule(app, s, stop);
}

/// `session.limit_action`.
pub fn set_action(app: &Arc<App>, s: &Arc<SessionEntry>, action: LimitAction) -> CoreResult<Session> {
    let rec = s.snapshot();
    let Some(mut stop) = rec.usage_limit.clone() else {
        return Err(CoreError::invalid_state("no usage limit stopped this session"));
    };
    if stop.action == action {
        return Ok(rec);
    }
    stop.action = action;
    let now = s.update(app, |r| r.usage_limit = Some(stop.clone()));
    schedule(app, s, stop);
    Ok(now)
}

/// The usage-limit stop is over (a new message, a stop): forget it and its timer.
pub fn clear(app: &App, s: &SessionEntry) {
    if s.snapshot().usage_limit.is_some() {
        s.update(app, |r| r.usage_limit = None);
    }
}

/// After a core restart: arm the timer the record holds (fires at once when overdue).
pub fn rearm(app: &Arc<App>, s: &Arc<SessionEntry>) {
    if let Some(stop) = s.snapshot().usage_limit {
        schedule(app, s, stop);
    }
}

/// Sessions whose usage-limit timer will resume them (keeps the machine awake).
pub fn armed_resumes(app: &App) -> usize {
    app.sessions_of(None)
        .iter()
        .filter(|s| {
            s.snapshot()
                .usage_limit
                .is_some_and(|u| u.action == LimitAction::Resume)
        })
        .count()
}

fn schedule(app: &Arc<App>, s: &Arc<SessionEntry>, stop: UsageLimitStop) {
    if stop.action == LimitAction::Off {
        return;
    }
    let Some(at) = util::parse_ts(&stop.fire_at) else {
        tracing::warn!(session = %s.id, "usage-limit timer not armed: bad time {}", stop.fire_at);
        return;
    };
    let (app, s) = (app.clone(), s.clone());
    tokio::spawn(async move {
        let wait = (at - Utc::now()).to_std().unwrap_or_default();
        let mut shutdown = app.shutdown_rx();
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown.changed() => return,
        }
        fire(&app, &s, stop).await;
    });
}

/// The timer for `stop` is due: act once, if the record still holds exactly `stop`.
async fn fire(app: &Arc<App>, s: &Arc<SessionEntry>, stop: UsageLimitStop) {
    if app.is_shutting_down() {
        return;
    }
    // A closed (or reopened) project replaced the entry: its own timer acts.
    if !app.session(&s.id).is_ok_and(|cur| Arc::ptr_eq(&cur, s)) {
        return;
    }
    let mut taken = false;
    s.update(app, |r| {
        if r.usage_limit.as_ref() == Some(&stop) {
            r.usage_limit = None;
            taken = true;
        }
    });
    if !taken {
        return;
    }
    let rec = s.snapshot();
    let (outcome, detail) = match skip_reason(&rec) {
        Some(why) => ("skipped", Some(why.to_string())),
        None => match stop.action {
            LimitAction::Resume => {
                match sessions::resume_with(app, s, LIMIT_CONTINUE_PROMPT, MessageOrigin::Core).await {
                    Ok(_) => ("resumed", None),
                    Err(e) => ("failed", Some(e.to_string())),
                }
            }
            _ => {
                crate::inbox::notice(
                    app,
                    &s.project,
                    "Usage limit reset",
                    &format!("The session \"{}\" can continue now.", rec.title),
                );
                ("ready", None)
            }
        },
    };
    tracing::info!(session = %s.id, outcome, detail = ?detail, "usage-limit timer fired");
    app.record(
        &s.project,
        Some(&s.id),
        EventData::LimitReset {
            action: stop.action,
            resets_at: stop.resets_at.clone(),
            outcome: outcome.to_string(),
            detail: detail.clone(),
        },
    );
    app.bus.publish::<SessionLimitReset>(
        Some(&s.project.id),
        Some(&s.id),
        &SessionLimitResetParams {
            project_id: s.project.id.clone(),
            session_id: s.id.clone(),
            action: stop.action,
            resets_at: stop.resets_at,
            outcome: outcome.to_string(),
            detail,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-30T12:00:00Z").unwrap().with_timezone(&Utc)
    }

    #[test]
    fn reset_time_is_read_from_limit_errors() {
        let n = now();
        let in_two_hours = n + Duration::hours(2);
        let epoch = in_two_hours.timestamp();
        assert_eq!(
            reset_from_text(&format!("Claude AI usage limit reached|{epoch}"), n),
            Some(in_two_hours)
        );
        assert_eq!(
            reset_from_text(&format!("API Error: 429 rate limit exceeded, resets at {epoch}."), n),
            Some(in_two_hours)
        );
        assert_eq!(
            reset_from_text("You've hit your limit. Resets at 2026-11-30T14:00:00Z", n),
            Some(in_two_hours)
        );
        // No limit named, no time, or an implausible time: not a usage-limit stop.
        assert_eq!(reset_from_text(&format!("build failed at {epoch}"), n), None);
        assert_eq!(reset_from_text("Claude AI usage limit reached", n), None);
        assert_eq!(reset_from_text("usage limit reached|1000000000", n), None);
        assert_eq!(reset_from_text("usage limit reached|99999999999", n), None);
    }

    #[test]
    fn a_limit_stop_needs_a_turn_that_did_not_complete() {
        let n = now();
        let hit = Some(("2026-11-30T14:00:00Z".to_string(), Some("five_hour".to_string())));
        assert_eq!(detect(hit.clone(), TurnOutcome::Completed, None, n), None);
        assert_eq!(detect(hit.clone(), TurnOutcome::Error, Some("boom"), n), hit);
        assert_eq!(detect(hit.clone(), TurnOutcome::Interrupted, None, n), hit);
        let stale = Some(("2026-11-30T10:00:00Z".to_string(), None));
        assert_eq!(detect(stale, TurnOutcome::Error, Some("boom"), n), None);
        let epoch = (n + Duration::hours(1)).timestamp();
        let text = format!("Claude AI usage limit reached|{epoch}");
        assert_eq!(
            detect(None, TurnOutcome::Error, Some(&text), n),
            Some(("2026-11-30T13:00:00Z".to_string(), None))
        );
        // An interrupted turn without a rejected status is the user's interrupt.
        assert_eq!(detect(None, TurnOutcome::Interrupted, Some(&text), n), None);
        assert_eq!(detect(None, TurnOutcome::Error, Some("some other error"), n), None);
    }

    #[test]
    fn arming_is_idempotent_per_turn_and_reset() {
        let first = next_stop(None, 3, "2026-11-30T14:00:00Z", None, LimitAction::Resume).unwrap();
        assert_eq!(first.fire_at, "2026-11-30T14:01:30Z");
        assert_eq!(first.action, LimitAction::Resume);
        // Same turn and reset: nothing new (and the action the user picked stays).
        assert_eq!(next_stop(Some(&first), 3, "2026-11-30T14:00:00Z", None, LimitAction::Off), None);
        // Another turn or another reset: a new stop.
        assert!(next_stop(Some(&first), 4, "2026-11-30T14:00:00Z", None, LimitAction::Off).is_some());
        assert!(next_stop(Some(&first), 3, "2026-11-30T19:00:00Z", None, LimitAction::Off).is_some());
        assert_eq!(next_stop(None, 3, "not a time", None, LimitAction::Off), None);
    }
}
