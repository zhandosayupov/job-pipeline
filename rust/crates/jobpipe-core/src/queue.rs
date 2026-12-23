//! Adding tasks to the queue (`services/queue.py: Queue.enqueue`, ADR 0003). Leasing stays in Python for now.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::Result;
use crate::clock::{Clock, iso};
use crate::db::tx;
use crate::events::{Event, record};
use crate::pyjson::dumps;

/// Adds a task that is due now. Returns its id, and false when the key already has a task: then nothing is added.
pub fn enqueue(
    conn: &Connection,
    clock: &dyn Clock,
    task_type: &str,
    payload: &Value,
    key: &str,
    max_attempts: u32,
) -> Result<(i64, bool)> {
    let now = iso(clock.now());
    tx(conn, |c| {
        let old = c
            .query_row("SELECT id FROM tasks WHERE idempotency_key = ?", [key], |r| {
                r.get(0)
            })
            .optional()?;
        if let Some(id) = old {
            return Ok((id, false));
        }
        c.execute(
            "INSERT INTO tasks(type, payload_json, status, attempts, max_attempts, next_run_at, idempotency_key, \
             created_at, updated_at) VALUES (?, ?, 'pending', 0, ?, ?, ?, ?, ?)",
            params![task_type, dumps(payload), max_attempts, now, key, now, now],
        )?;
        let id = c.last_insert_rowid();
        let created = Event {
            entity: "task",
            entity_id: &id.to_string(),
            kind: "created",
            actor: "system",
            to: Some("pending"),
            data: Some(&json!({"type": task_type})),
            ..Event::default()
        };
        record(c, clock, &created)?;
        Ok((id, true))
    })
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::*;
    use crate::clock::FakeClock;
    use crate::db::testing::memory_db;

    #[test]
    fn a_key_makes_one_task_and_one_event() {
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        let add = || enqueue(&conn, &clock, "hh.chats", &json!({"b": 1, "a": "é"}), "k", 1).unwrap();
        assert_eq!((add(), add()), ((1, true), (1, false)));
        let row: (String, String, i64) = conn
            .query_row(
                "SELECT payload_json, status, (SELECT COUNT(*) FROM events WHERE entity = 'task') FROM tasks",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, ("{\"a\": \"é\", \"b\": 1}".into(), "pending".into(), 1));
    }
}
