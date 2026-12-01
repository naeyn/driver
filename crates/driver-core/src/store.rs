//! Per-project SQLite store at `<appdata>/projects/<id>/events.db`.
//!
//! * `events`: the append-only event log. `seq` is the primary key (indexed replay
//!   by `seq`, by `(session_id, seq)` and by `kind`). Triggers refuse `UPDATE` and
//!   `DELETE`, so the log cannot be rewritten through this connection.
//! * `objects`: current state of sessions, changesets, permission requests and inbox
//!   items as JSON, keyed by `(kind, id)`. The event log is the history; `objects`
//!   is the snapshot the core reloads after a restart.
//! * `kv`: small bookkeeping values (agreement hash, kept leftovers, counters).

use std::path::Path;
use std::sync::Mutex;

use driver_proto::methods::EventPage;
use driver_proto::{Event, EventData, ProjectId, SessionId};
use rusqlite::{params, Connection, OptionalExtension};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::error::CoreResult;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS events (
    seq        INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT,
    kind       TEXT NOT NULL,
    at         TEXT NOT NULL,
    data       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS events_session ON events(session_id, seq);
CREATE INDEX IF NOT EXISTS events_kind ON events(kind, seq);
CREATE TRIGGER IF NOT EXISTS events_no_update BEFORE UPDATE ON events
BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TRIGGER IF NOT EXISTS events_no_delete BEFORE DELETE ON events
BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;

CREATE TABLE IF NOT EXISTS objects (
    kind    TEXT NOT NULL,
    id      TEXT NOT NULL,
    data    TEXT NOT NULL,
    updated TEXT NOT NULL,
    PRIMARY KEY (kind, id)
);

CREATE TABLE IF NOT EXISTS kv (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#;

/// Object kinds in the `objects` table.
pub mod kind {
    pub const SESSION: &str = "session";
    pub const CHANGESET: &str = "changeset";
    pub const PERMISSION: &str = "permission";
    pub const QUESTION: &str = "question";
    pub const INBOX: &str = "inbox";
}

/// Default and maximum page size of event queries.
pub const DEFAULT_LIMIT: u32 = 1000;
pub const MAX_LIMIT: u32 = 10_000;

/// One project's database.
pub struct Store {
    project: ProjectId,
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path, project: ProjectId) -> CoreResult<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        Ok(Store {
            project,
            conn: Mutex::new(conn),
        })
    }

    /// In-memory store (unit tests).
    pub fn memory(project: ProjectId) -> CoreResult<Store> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Store {
            project,
            conn: Mutex::new(conn),
        })
    }

    pub fn project(&self) -> &ProjectId {
        &self.project
    }

    // ---------------------------------------------------------------- events

    /// Append an event; returns it with its `seq`.
    pub fn append(&self, session: Option<&SessionId>, data: EventData) -> CoreResult<Event> {
        let at = crate::util::now();
        let json = serde_json::to_string(&data)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO events (session_id, kind, at, data) VALUES (?1, ?2, ?3, ?4)",
            params![session.map(|s| s.as_str()), data.kind(), at, json],
        )?;
        let seq = conn.last_insert_rowid();
        Ok(Event {
            seq,
            project_id: self.project.clone(),
            session_id: session.cloned(),
            at,
            data,
        })
    }

    /// Highest seq, 0 for an empty log.
    pub fn last_seq(&self) -> CoreResult<i64> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))?)
    }

    /// How many events of `kind` the session has with `seq <= up_to`.
    pub fn count_kind(&self, session: &SessionId, kind: &str, up_to: i64) -> CoreResult<u32> {
        let conn = self.conn.lock().unwrap();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM events WHERE session_id = ? AND kind = ? AND seq <= ?",
            rusqlite::params![session.as_str(), kind, up_to],
            |r| r.get(0),
        )?;
        Ok(n as u32)
    }

    /// The session's latest event of `kind` (e.g. `assistant_text`), if any.
    pub fn last_of_kind(&self, session: &SessionId, kind: &str) -> CoreResult<Option<EventData>> {
        let conn = self.conn.lock().unwrap();
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM events WHERE session_id = ? AND kind = ? ORDER BY seq DESC LIMIT 1",
                rusqlite::params![session.as_str(), kind],
                |r| r.get(0),
            )
            .optional()?;
        Ok(data.and_then(|d| serde_json::from_str(&d).ok()))
    }

    /// Events with `seq > after_seq`, oldest first.
    pub fn query(
        &self,
        session: Option<&SessionId>,
        after_seq: Option<i64>,
        limit: Option<u32>,
        kinds: Option<&[String]>,
    ) -> CoreResult<EventPage> {
        let limit = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as i64;
        let mut sql = String::from("SELECT seq, session_id, at, data FROM events WHERE seq > ?");
        let mut args: Vec<rusqlite::types::Value> = vec![after_seq.unwrap_or(0).into()];
        if let Some(s) = session {
            sql.push_str(" AND session_id = ?");
            args.push(s.as_str().to_string().into());
        }
        if let Some(k) = kinds {
            if !k.is_empty() {
                sql.push_str(" AND kind IN (");
                for (i, kind) in k.iter().enumerate() {
                    if i > 0 {
                        sql.push(',');
                    }
                    sql.push('?');
                    args.push(kind.clone().into());
                }
                sql.push(')');
            }
        }
        sql.push_str(" ORDER BY seq LIMIT ?");
        args.push((limit + 1).into());

        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        let mut events = Vec::new();
        for row in rows {
            let (seq, session_id, at, data) = row?;
            match serde_json::from_str::<EventData>(&data) {
                Ok(data) => events.push(Event {
                    seq,
                    project_id: self.project.clone(),
                    session_id: session_id.map(SessionId::new),
                    at,
                    data,
                }),
                // An event written by a newer core: keep the seq visible as an error event.
                Err(e) => events.push(Event {
                    seq,
                    project_id: self.project.clone(),
                    session_id: session_id.map(SessionId::new),
                    at,
                    data: EventData::Error {
                        message: format!("unreadable event: {e}"),
                    },
                }),
            }
        }
        let more = events.len() as i64 > limit;
        events.truncate(limit as usize);
        let last_seq: i64 =
            conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))?;
        Ok(EventPage {
            events,
            last_seq,
            more,
        })
    }

    // ---------------------------------------------------------------- objects

    pub fn put<T: Serialize>(&self, kind: &str, id: &str, value: &T) -> CoreResult<()> {
        let json = serde_json::to_string(value)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO objects (kind, id, data, updated) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(kind, id) DO UPDATE SET data = excluded.data, updated = excluded.updated",
            params![kind, id, json, crate::util::now()],
        )?;
        Ok(())
    }

    pub fn get<T: DeserializeOwned>(&self, kind: &str, id: &str) -> CoreResult<Option<T>> {
        let conn = self.conn.lock().unwrap();
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM objects WHERE kind = ?1 AND id = ?2",
                params![kind, id],
                |r| r.get(0),
            )
            .optional()?;
        match data {
            Some(d) => Ok(Some(serde_json::from_str(&d)?)),
            None => Ok(None),
        }
    }

    /// All objects of a kind, in insertion-key order. Rows that do not parse are
    /// skipped with a warning.
    pub fn all<T: DeserializeOwned>(&self, kind: &str) -> CoreResult<Vec<T>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT id, data FROM objects WHERE kind = ?1 ORDER BY rowid")?;
        let rows = stmt.query_map(params![kind], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, data) = row?;
            match serde_json::from_str(&data) {
                Ok(v) => out.push(v),
                Err(e) => tracing::warn!("store: cannot parse {kind} {id}: {e}"),
            }
        }
        Ok(out)
    }

    /// Gateway calls per tool source whose label starts with `prefix` (e.g. `mcp:`):
    /// `(source, calls, estimated result tokens)`.
    pub fn call_usage(&self, prefix: &str) -> CoreResult<Vec<(String, u64, u64)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT json_extract(data, '$.source') AS src, COUNT(*),
                    COALESCE(SUM(json_extract(data, '$.est_output_tokens')), 0)
             FROM events
             WHERE kind = 'tool_usage' AND json_extract(data, '$.op') = 'call'
               AND substr(src, 1, ?2) = ?1
             GROUP BY src ORDER BY src",
        )?;
        let rows = stmt.query_map(params![prefix, prefix.len() as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, i64>(2)? as u64,
            ))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    // ---------------------------------------------------------------- kv

    pub fn kv_get(&self, key: &str) -> CoreResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn kv_set(&self, key: &str, value: &str) -> CoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn kv_delete(&self, key: &str) -> CoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM kv WHERE key = ?1", params![key])?;
        Ok(())
    }

    /// Keys starting with `prefix`.
    pub fn kv_prefix(&self, prefix: &str) -> CoreResult<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT key, value FROM kv WHERE substr(key, 1, ?2) = ?1 ORDER BY key")?;
        let rows = stmt.query_map(params![prefix, prefix.len() as i64], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver_proto::{MessageOrigin, TurnOutcome, Usage};

    #[test]
    fn append_and_replay() {
        let store = Store::memory(ProjectId::new("p")).unwrap();
        let s1 = SessionId::new("s1");
        let s2 = SessionId::new("s2");
        for i in 0..5 {
            store
                .append(
                    Some(&s1),
                    EventData::UserMessage {
                        text: format!("m{i}"),
                        origin: MessageOrigin::User,
                        images: Vec::new(),
                    },
                )
                .unwrap();
            store
                .append(
                    Some(&s2),
                    EventData::AssistantText {
                        text: format!("a{i}"),
                        parent_tool_use_id: None,
                    },
                )
                .unwrap();
        }
        store
            .append(
                Some(&s1),
                EventData::TurnEnded {
                    outcome: TurnOutcome::Completed,
                    result: Some("done".into()),
                    usage: Usage::default(),
                    duration_ms: None,
                    stop_reason: None,
                    terminal_reason: None,
                    denials: 0,
                    background_pending: 0,
                    error: None,
                    partial: false,
                    wakeup: false,
                },
            )
            .unwrap();
        assert_eq!(store.last_seq().unwrap(), 11);

        // Full replay is gap-free and ordered.
        let all = store.query(None, None, None, None).unwrap();
        assert_eq!(all.events.len(), 11);
        assert!(all.events.windows(2).all(|w| w[1].seq == w[0].seq + 1));
        assert!(!all.more);

        // Per session.
        let s1_page = store.query(Some(&s1), None, None, None).unwrap();
        assert_eq!(s1_page.events.len(), 6);
        assert!(s1_page
            .events
            .iter()
            .all(|e| e.session_id.as_ref() == Some(&s1)));

        // Paging.
        let p1 = store.query(None, None, Some(4), None).unwrap();
        assert_eq!(p1.events.len(), 4);
        assert!(p1.more);
        let p2 = store
            .query(None, Some(p1.events.last().unwrap().seq), Some(100), None)
            .unwrap();
        assert_eq!(p2.events.len(), 7);
        assert_eq!(p2.events[0].seq, 5);

        // By kind.
        let turns = store
            .query(None, None, None, Some(&["turn_ended".to_string()]))
            .unwrap();
        assert_eq!(turns.events.len(), 1);
        assert_eq!(turns.last_seq, 11);
    }

    #[test]
    fn log_is_append_only() {
        let store = Store::memory(ProjectId::new("p")).unwrap();
        store
            .append(
                None,
                EventData::Error {
                    message: "x".into(),
                },
            )
            .unwrap();
        let conn = store.conn.lock().unwrap();
        assert!(conn.execute("UPDATE events SET kind = 'y'", []).is_err());
        assert!(conn.execute("DELETE FROM events", []).is_err());
    }

    #[test]
    fn objects_and_kv() {
        let store = Store::memory(ProjectId::new("p")).unwrap();
        store
            .put("thing", "a", &serde_json::json!({"n": 1}))
            .unwrap();
        store
            .put("thing", "b", &serde_json::json!({"n": 2}))
            .unwrap();
        store
            .put("thing", "a", &serde_json::json!({"n": 3}))
            .unwrap();
        let all: Vec<serde_json::Value> = store.all("thing").unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0]["n"], 3);
        let one: Option<serde_json::Value> = store.get("thing", "b").unwrap();
        assert_eq!(one.unwrap()["n"], 2);
        store.kv_set("kept:x", "1").unwrap();
        store.kv_set("kept:y", "2").unwrap();
        store.kv_set("other", "3").unwrap();
        assert_eq!(store.kv_prefix("kept:").unwrap().len(), 2);
        store.kv_delete("kept:x").unwrap();
        assert_eq!(store.kv_get("kept:x").unwrap(), None);
    }
}
