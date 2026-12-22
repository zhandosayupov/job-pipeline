//! Adding tasks to the queue (`services/queue.py: Queue.enqueue`, ADR 0003). Leasing stays in Python for now.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::Result;
use crate::clock::{Clock, iso};
use crate::db::tx;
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
        Ok((c.last_insert_rowid(), true))
    })
}
