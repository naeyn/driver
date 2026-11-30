//! The audit's view of a project's event log, plus inputs the log does not record
//! (yet). Every field of [`Extras`] is optional; when the core starts recording the
//! corresponding event, the data comes from the log instead (see the crate docs for
//! the events the core should add).

use std::collections::{BTreeMap, BTreeSet};

use driver_proto::audit::CheckStatus;
use driver_proto::{ChangesetId, Event, EventData, MessageOrigin, SessionId, Timestamp};
use serde::{Deserialize, Serialize};

/// Lines the user rewrote in review (until the core records a `review_edited` event).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserEdit {
    #[serde(default)]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub changeset_id: Option<ChangesetId>,
    /// Repository-relative path.
    pub path: String,
    #[serde(default)]
    pub start_line: Option<u32>,
    #[serde(default)]
    pub end_line: Option<u32>,
    /// Log position of the edit (the `changeset_updated` event it produced), if known.
    #[serde(default)]
    pub seq: Option<i64>,
    #[serde(default)]
    pub at: Option<Timestamp>,
}

/// One check run (until the core records a `check_run` event).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckRun {
    /// Check file name.
    pub check: String,
    #[serde(default)]
    pub rule: Option<String>,
    pub status: CheckStatus,
    #[serde(default)]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub changeset_id: Option<ChangesetId>,
    #[serde(default)]
    pub seq: Option<i64>,
    #[serde(default)]
    pub at: Option<Timestamp>,
    #[serde(default)]
    pub message: String,
}

/// Inputs the event log does not carry yet.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Extras {
    /// Skills the backend listed per session (until `backend_init` carries `skills`).
    #[serde(default)]
    pub skills_available: BTreeMap<SessionId, Vec<String>>,
    /// Skills assumed available in sessions without an entry above (e.g. the
    /// project's current skills). `None`: availability unknown for those sessions.
    #[serde(default)]
    pub default_skills: Option<Vec<String>>,
    #[serde(default)]
    pub user_edits: Vec<UserEdit>,
    #[serde(default)]
    pub check_runs: Vec<CheckRun>,
    /// Sessions that are audits or init runs: not counted, not mined for signals.
    #[serde(default)]
    pub excluded_sessions: BTreeSet<SessionId>,
}

/// One app session as seen in the log.
#[derive(Clone, Debug)]
pub struct SessionView {
    pub id: SessionId,
    /// Seq of `session_started`, else of the first event.
    pub first_seq: i64,
    pub last_seq: i64,
    pub started_at: Timestamp,
    pub last_at: Timestamp,
    /// The log contains its `session_started` event.
    pub has_start: bool,
    /// Absolute workspace path (from `session_started`).
    pub workspace: Option<String>,
    /// Indices into [`LogView::events`].
    pub events: Vec<usize>,
}

/// Events sorted by seq and grouped by session.
pub struct LogView<'a> {
    pub events: Vec<&'a Event>,
    /// Ordered by `first_seq`; excluded sessions are not included.
    pub sessions: Vec<SessionView>,
    index: BTreeMap<SessionId, usize>,
    changeset_session: BTreeMap<ChangesetId, SessionId>,
}

impl<'a> LogView<'a> {
    pub fn new(events: &'a [Event], excluded: &BTreeSet<SessionId>) -> LogView<'a> {
        let mut evs: Vec<&Event> = events.iter().collect();
        evs.sort_by_key(|e| e.seq);
        evs.dedup_by_key(|e| e.seq);
        let mut sessions: Vec<SessionView> = Vec::new();
        let mut index: BTreeMap<SessionId, usize> = BTreeMap::new();
        let mut changeset_session = BTreeMap::new();
        for (i, e) in evs.iter().enumerate() {
            let Some(sid) = &e.session_id else { continue };
            if let EventData::ChangesetUpdated { changeset_id, .. }
            | EventData::ReviewRecorded { changeset_id, .. } = &e.data
            {
                changeset_session
                    .entry(changeset_id.clone())
                    .or_insert_with(|| sid.clone());
            }
            if excluded.contains(sid) {
                continue;
            }
            let k = *index.entry(sid.clone()).or_insert_with(|| {
                sessions.push(SessionView {
                    id: sid.clone(),
                    first_seq: e.seq,
                    last_seq: e.seq,
                    started_at: e.at.clone(),
                    last_at: e.at.clone(),
                    has_start: false,
                    workspace: None,
                    events: Vec::new(),
                });
                sessions.len() - 1
            });
            let s = &mut sessions[k];
            s.events.push(i);
            s.last_seq = e.seq;
            s.last_at = e.at.clone();
            if let EventData::SessionStarted { workspace, .. } = &e.data {
                if !s.has_start {
                    s.has_start = true;
                    s.first_seq = e.seq;
                    s.started_at = e.at.clone();
                    s.workspace = Some(workspace.path.clone());
                }
            }
        }
        sessions.sort_by_key(|s| s.first_seq);
        let index = sessions
            .iter()
            .enumerate()
            .map(|(i, s)| (s.id.clone(), i))
            .collect();
        LogView {
            events: evs,
            sessions,
            index,
            changeset_session,
        }
    }

    pub fn session(&self, id: &SessionId) -> Option<&SessionView> {
        self.index.get(id).map(|i| &self.sessions[*i])
    }

    /// Position of a session in start order.
    pub fn position(&self, id: &SessionId) -> Option<usize> {
        self.index.get(id).copied()
    }

    /// Events of a session, in seq order.
    pub fn session_events<'s>(&'s self, s: &'s SessionView) -> impl Iterator<Item = &'a Event> + 's {
        s.events.iter().map(move |i| self.events[*i])
    }

    /// The session a changeset belongs to (from its events).
    pub fn changeset_session(&self, id: &ChangesetId) -> Option<&SessionId> {
        self.changeset_session.get(id)
    }

    /// The session of an event: its own, else through its changeset.
    pub fn session_of(&self, e: &Event) -> Option<SessionId> {
        if let Some(s) = &e.session_id {
            return Some(s.clone());
        }
        match &e.data {
            EventData::ChangesetUpdated { changeset_id, .. }
            | EventData::ReviewRecorded { changeset_id, .. } => {
                self.changeset_session(changeset_id).cloned()
            }
            _ => None,
        }
    }

    /// The highest seq in the log (0 when empty).
    pub fn last_seq(&self) -> i64 {
        self.events.last().map(|e| e.seq).unwrap_or(0)
    }

    /// Sessions that started after `seq`.
    pub fn sessions_after(&self, seq: i64) -> usize {
        self.sessions.iter().filter(|s| s.first_seq > seq).count()
    }

    /// User prompts typed by the user (origin `user`), with their events.
    pub fn user_prompts<'s>(&'s self, s: &'s SessionView) -> impl Iterator<Item = (&'a Event, &'a str)> + 's {
        self.session_events(s).filter_map(|e| match &e.data {
            EventData::UserMessage {
                text,
                origin: MessageOrigin::User,
                ..
            } => Some((e, text.as_str())),
            _ => None,
        })
    }
}

/// Make a path from a tool input or permission summary repository-relative.
/// Relative paths are returned normalised; absolute paths only when they lie inside
/// `workspace` (compared case-insensitively when either looks like a Windows path).
pub fn rel_to_workspace(path: &str, workspace: Option<&str>) -> Option<String> {
    let p = path.trim().replace('\\', "/");
    if p.is_empty() {
        return None;
    }
    let is_abs = p.starts_with('/') || (p.len() > 2 && p.as_bytes()[1] == b':');
    if !is_abs {
        return crate::fsutil::normalize_rel(&p).filter(|s| !s.is_empty());
    }
    let ws = workspace?.replace('\\', "/");
    // `/c/Users/...` (Git Bash) and `C:/Users/...` are the same path; the rewrite
    // keeps byte lengths, so offsets stay valid.
    let pn = msys_to_drive(&p);
    let wn = msys_to_drive(ws.trim_end_matches('/'));
    let windows = wn.as_bytes().get(1) == Some(&b':') || pn.as_bytes().get(1) == Some(&b':');
    let (pc, wc) = if windows {
        (pn.to_ascii_lowercase(), wn.to_ascii_lowercase())
    } else {
        (pn.clone(), wn.clone())
    };
    if pc.len() > wc.len() && pc.starts_with(&wc) && pc.as_bytes()[wc.len()] == b'/' {
        let rest = pn.get(wc.len() + 1..)?;
        return crate::fsutil::normalize_rel(rest).filter(|s| !s.is_empty());
    }
    None
}

fn msys_to_drive(p: &str) -> String {
    let b = p.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/' {
        format!("{}:{}", (b[1] as char).to_ascii_lowercase(), &p[2..])
    } else {
        p.to_string()
    }
}

/// The file path a tool call works on (`file_path`, `path`, `notebook_path`).
pub fn tool_path(input: &serde_json::Value) -> Option<&str> {
    ["file_path", "path", "notebook_path", "filePath"]
        .iter()
        .find_map(|k| input.get(*k).and_then(|v| v.as_str()))
}

/// Tools that write files.
pub const EDIT_TOOLS: &[&str] = &[
    "Edit",
    "Write",
    "MultiEdit",
    "NotebookEdit",
    "apply_patch",
    "write_file",
    "replace",
    "edit_file",
];

#[cfg(test)]
pub(crate) mod testutil {
    //! Building real proto events from JSON (robust to fields added later).
    use driver_proto::Event;
    use serde_json::{json, Value};

    pub struct Log {
        pub events: Vec<Event>,
        seq: i64,
    }

    impl Log {
        pub fn new() -> Log {
            Log {
                events: Vec::new(),
                seq: 0,
            }
        }

        /// Append an event; `data` is the `EventData` JSON (with `type`).
        pub fn push(&mut self, session: Option<&str>, data: Value) -> i64 {
            self.seq += 1;
            let at = format!(
                "2026-11-{:02}T{:02}:{:02}:00.000Z",
                1 + (self.seq / 1440) % 28,
                (self.seq / 60) % 24,
                self.seq % 60
            );
            let v = json!({
                "seq": self.seq,
                "project_id": "p-test",
                "session_id": session,
                "at": at,
                "data": data,
            });
            self.events
                .push(serde_json::from_value(v).expect("valid event json"));
            self.seq
        }

        pub fn start(&mut self, session: &str, workspace: &str) -> i64 {
            self.push(
                Some(session),
                json!({"type": "session_started", "backend": "claude-code", "preset": "implementer",
                       "workspace": {"kind": "worktree", "path": workspace}}),
            )
        }

        pub fn user(&mut self, session: &str, text: &str) -> i64 {
            self.push(Some(session), json!({"type": "user_message", "text": text, "origin": "user"}))
        }

        pub fn tool(&mut self, session: &str, id: &str, name: &str, input: Value) -> i64 {
            self.push(
                Some(session),
                json!({"type": "tool_call", "tool_use_id": id, "name": name, "input": input}),
            )
        }

        pub fn bash(&mut self, session: &str, cmd: &str) -> i64 {
            let id = format!("t{}", self.seq + 1);
            self.tool(session, &id, "Bash", json!({"command": cmd}))
        }

        pub fn turn(&mut self, session: &str, outcome: &str, input_tokens: u64) -> i64 {
            self.push(
                Some(session),
                json!({"type": "turn_ended", "outcome": outcome,
                       "usage": {"input_tokens": input_tokens, "output_tokens": 100,
                                 "cache_read_tokens": 1000, "cache_creation_tokens": 50,
                                 "cost_usd": 0.01, "turns": 1}}),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::Log;
    use super::*;
    use serde_json::json;

    #[test]
    fn groups_sessions_and_maps_changesets() {
        let mut log = Log::new();
        log.start("s1", "C:/w/s1");
        log.user("s1", "hello");
        log.start("s2", "C:/w/s2");
        log.push(
            Some("s1"),
            json!({"type": "changeset_updated", "changeset_id": "cs-1", "state": "queued", "revision": 1,
                   "head_commit": "abc", "stats": {"files": 1, "additions": 1, "deletions": 0},
                   "needs_update": false}),
        );
        let review = log.push(
            None,
            json!({"type": "review_recorded", "changeset_id": "cs-1",
                   "review": {"outcome": "changes_requested", "revision": 1, "at": "2026-11-01T00:00:00Z"}}),
        );
        let mut excluded = BTreeSet::new();
        excluded.insert(SessionId::from("s2"));
        let v = LogView::new(&log.events, &excluded);
        assert_eq!(v.sessions.len(), 1);
        assert_eq!(v.sessions[0].workspace.as_deref(), Some("C:/w/s1"));
        let ev = v.events.iter().find(|e| e.seq == review).unwrap();
        assert_eq!(v.session_of(ev), Some(SessionId::from("s1")));
    }

    #[test]
    fn workspace_relative_paths() {
        let ws = Some("C:\\Users\\me\\repo");
        assert_eq!(
            rel_to_workspace("C:\\Users\\me\\repo\\src\\a.rs", ws).as_deref(),
            Some("src/a.rs")
        );
        assert_eq!(rel_to_workspace("c:/users/ME/repo/src/A.rs", ws).as_deref(), Some("src/A.rs"));
        assert_eq!(rel_to_workspace("/c/Users/me/repo/src/a.rs", ws).as_deref(), Some("src/a.rs"));
        assert_eq!(rel_to_workspace("D:\\other\\x.rs", ws), None);
        assert_eq!(rel_to_workspace("./src/b.rs", ws).as_deref(), Some("src/b.rs"));
        assert_eq!(
            rel_to_workspace("/home/me/repo/lib/x.py", Some("/home/me/repo")).as_deref(),
            Some("lib/x.py")
        );
        assert_eq!(rel_to_workspace("/home/me/repo2/x.py", Some("/home/me/repo")), None);
    }
}
