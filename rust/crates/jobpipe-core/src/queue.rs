//! Task queue in SQLite (`services/queue.py`, ADR 0003): leases, exponential backoff with jitter, dead-letter,
//! idempotency keys.

use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hasher, RandomState};

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter, types::Value as Sql};
use serde_json::{Value, json};

use crate::clock::{Clock, iso, shift};
use crate::config::QueueCfg;
use crate::db::tx;
use crate::events::{Event, record};
use crate::pyjson::dumps;
use crate::pystr::head;
use crate::{Error, Result};

/// `last_error` of a task that was ended on purpose because a newer one replaced it: a normal end, not a failure.
pub const SUPERSEDED: &str = "superseded by a newer %";

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: i64,
    pub kind: String,
    pub payload: Value,
    pub attempts: i64,
    pub max_attempts: i64,
    pub last_error: Option<String>,
}

impl Task {
    fn from_row(r: &Row) -> rusqlite::Result<Self> {
        let payload: String = r.get("payload_json")?;
        Ok(Self {
            id: r.get("id")?,
            kind: r.get("type")?,
            payload: serde_json::from_str(&payload).unwrap_or_default(),
            attempts: r.get("attempts")?,
            max_attempts: r.get("max_attempts")?,
            last_error: r.get("last_error")?,
        })
    }
}

pub struct FailOutcome {
    pub dead: bool,
    pub retry_in_s: Option<f64>,
    pub attempts: i64,
}

/// What `lease` may take. Empty lists mean no limit.
#[derive(Default)]
pub struct Want<'a> {
    pub types: &'a [&'a str],
    /// Only tasks whose payload names one of these platforms.
    pub platforms: &'a [String],
    /// Types of which at most one runs at a time: an e-mailed code is matched to the one submit waiting for it.
    pub single: &'a [&'a str],
    /// Platforms exempt from that rule: they neither wait nor block.
    pub single_except: &'a [&'a str],
}

/// A random number in [0, 1), good enough to spread retries.
pub fn random() -> f64 {
    (RandomState::new().build_hasher().finish() >> 11) as f64 / (1u64 << 53) as f64
}

/// Equal-jitter exponential backoff for the given 1-based attempt; `rnd` is in [0, 1).
pub fn backoff_delay(attempt: i64, base: f64, cap: f64, rnd: f64) -> f64 {
    let exponent = i32::try_from(attempt.max(1) - 1).unwrap_or(i32::MAX);
    let d = cap.min(base * 2f64.powi(exponent));
    d / 2.0 + rnd * d / 2.0
}

pub struct Queue<'a> {
    pub conn: &'a Connection,
    pub clock: &'a dyn Clock,
    pub cfg: &'a QueueCfg,
}

pub struct NewTask<'a> {
    pub kind: &'a str,
    pub payload: &'a Value,
    pub key: Option<&'a str>,
    pub delay_s: f64,
    pub max_attempts: i64,
}

/// Adds a task. Returns its id, and false when the key already has a task: then nothing is added.
pub fn enqueue(conn: &Connection, clock: &dyn Clock, task: &NewTask) -> Result<(i64, bool)> {
    let now = clock.now();
    tx(conn, |c| {
        if let Some(key) = task.key {
            let old = c
                .query_row("SELECT id FROM tasks WHERE idempotency_key = ?", [key], |r| {
                    r.get(0)
                })
                .optional()?;
            if let Some(id) = old {
                return Ok((id, false));
            }
        }
        c.execute(
            "INSERT INTO tasks(type, payload_json, status, attempts, max_attempts, next_run_at, idempotency_key, \
             created_at, updated_at) VALUES (?, ?, 'pending', 0, ?, ?, ?, ?, ?)",
            params![
                task.kind,
                dumps(task.payload),
                task.max_attempts,
                iso(shift(now, task.delay_s)),
                task.key,
                iso(now),
                iso(now)
            ],
        )?;
        let id = c.last_insert_rowid();
        log(
            c,
            clock,
            id,
            "created",
            None,
            Some("pending"),
            Some(&json!({"type": task.kind})),
        )?;
        Ok((id, true))
    })
}

fn log(
    conn: &Connection,
    clock: &dyn Clock,
    id: i64,
    kind: &str,
    from: Option<&str>,
    to: Option<&str>,
    data: Option<&Value>,
) -> Result<()> {
    let event = Event {
        entity: "task",
        entity_id: &id.to_string(),
        kind,
        actor: "system",
        from,
        to,
        data,
    };
    record(conn, clock, &event)?;
    Ok(())
}

impl Queue<'_> {
    pub fn enqueue(
        &self,
        kind: &str,
        payload: &Value,
        key: Option<&str>,
        delay_s: f64,
    ) -> Result<(i64, bool)> {
        let task = NewTask {
            kind,
            payload,
            key,
            delay_s,
            max_attempts: self.cfg.for_type(kind).max_attempts,
        };
        enqueue(self.conn, self.clock, &task)
    }

    /// Returns tasks whose lease expired (their runner died) to pending. Not counted as an attempt, but `reclaims`
    /// is: a task that kills its runner `max_reclaims` times is dead-lettered instead of looping for ever.
    /// Returns how many went back, and the dead ones.
    pub fn reclaim_expired(&self) -> Result<(usize, Vec<Task>)> {
        let now = iso(self.clock.now());
        tx(self.conn, |c| {
            let mut q = c.prepare(
                "SELECT id, type, reclaims FROM tasks WHERE status = 'running' AND lease_until < ?",
            )?;
            let expired: Vec<(i64, String, i64)> = q
                .query_map([&now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let (mut returned, mut dead) = (0, Vec::new());
            for (id, kind, reclaims) in expired {
                let reclaims = reclaims + 1;
                if reclaims < self.cfg.max_reclaims {
                    c.execute(
                        "UPDATE tasks SET status = 'pending', reclaims = ?, lease_owner = NULL, lease_until = NULL, \
                         updated_at = ? WHERE id = ?",
                        params![reclaims, now, id],
                    )?;
                    returned += 1;
                    continue;
                }
                let error =
                    format!("lease expired {reclaims} times: the runner died mid-task (OOM or timeout?)");
                c.execute(
                    "UPDATE tasks SET status = 'dead', reclaims = ?, last_error = ?, lease_owner = NULL, \
                     lease_until = NULL, updated_at = ? WHERE id = ?",
                    params![reclaims, error, now, id],
                )?;
                let data = json!({"type": kind, "error": error});
                log(
                    c,
                    self.clock,
                    id,
                    "transition",
                    Some("running"),
                    Some("dead"),
                    Some(&data),
                )?;
                dead.push(c.query_row("SELECT * FROM tasks WHERE id = ?", [id], Task::from_row)?);
            }
            Ok((returned, dead))
        })
    }

    fn lease_until(&self) -> String {
        iso(shift(self.clock.now(), self.cfg.lease_seconds as f64))
    }

    /// Leases one pending task by its key (a submit handed to the worker that holds the filled form, ADR 0035).
    pub fn lease_key(&self, key: &str, owner: &str) -> Result<Option<Task>> {
        tx(self.conn, |c| {
            let row = c.query_row(
                "UPDATE tasks SET status = 'running', lease_owner = ?, lease_until = ?, updated_at = ? \
                 WHERE idempotency_key = ? AND status = 'pending' RETURNING *",
                params![owner, self.lease_until(), iso(self.clock.now()), key],
                Task::from_row,
            );
            Ok(row.optional()?)
        })
    }

    /// Atomically takes the next due task.
    pub fn lease(&self, owner: &str, want: &Want) -> Result<Option<Task>> {
        let marks = |n: usize| vec!["?"; n].join(", ");
        let now = iso(self.clock.now());
        let mut args: Vec<Sql> = [owner, &self.lease_until(), &now, &now]
            .map(|s| s.to_owned().into())
            .to_vec();
        let mut also = String::new();
        if !want.types.is_empty() {
            also += &format!(" AND type IN ({})", marks(want.types.len()));
            args.extend(want.types.iter().map(|t| Sql::from((*t).to_owned())));
        }
        if !want.platforms.is_empty() {
            also += &format!(
                " AND json_extract(payload_json, '$.platform') IN ({})",
                marks(want.platforms.len())
            );
            args.extend(want.platforms.iter().map(|p| Sql::from(p.clone())));
        }
        // NOT IN () is not SQL: a value no task has
        let free = if want.single_except.is_empty() {
            &["-"]
        } else {
            want.single_except
        };
        for t in want.single {
            let m = marks(free.len());
            also += &format!(
                " AND NOT (type = ? AND COALESCE(json_extract(payload_json, '$.platform'), '') NOT IN ({m}) \
                 AND EXISTS (SELECT 1 FROM tasks r WHERE r.status = 'running' AND r.type = ? \
                 AND COALESCE(json_extract(r.payload_json, '$.platform'), '') NOT IN ({m})))"
            );
            for _ in 0..2 {
                args.push((*t).to_owned().into());
                args.extend(free.iter().map(|f| Sql::from((*f).to_owned())));
            }
        }
        // Finishing beats starting: a filled form waiting to be sent goes before a new fill; then the short timed
        // tasks (a scan, the hh raise), which starved for hours behind hundreds of fills.
        let sql = format!(
            "UPDATE tasks SET status = 'running', lease_owner = ?, lease_until = ?, updated_at = ? \
             WHERE id = (SELECT id FROM tasks WHERE status = 'pending' AND next_run_at <= ?{also} \
             ORDER BY (type LIKE '%.submit') DESC, (type LIKE 'scan.%' OR type LIKE 'hh.%') DESC, next_run_at, id \
             LIMIT 1) RETURNING *"
        );
        tx(self.conn, |c| {
            Ok(c.query_row(&sql, params_from_iter(args), Task::from_row)
                .optional()?)
        })
    }

    pub fn complete(&self, id: i64) -> Result<()> {
        tx(self.conn, |c| {
            c.execute(
                "UPDATE tasks SET status = 'done', lease_owner = NULL, lease_until = NULL, last_error = NULL, \
                 attempts = attempts + 1, updated_at = ? WHERE id = ? AND status = 'running'",
                params![iso(self.clock.now()), id],
            )?;
            log(
                c,
                self.clock,
                id,
                "transition",
                Some("running"),
                Some("done"),
                None,
            )
        })
    }

    /// Gives a leased task back untouched (the runner is stopping before it started).
    pub fn release(&self, id: i64) -> Result<()> {
        tx(self.conn, |c| {
            c.execute(
                "UPDATE tasks SET status = 'pending', lease_owner = NULL, lease_until = NULL, updated_at = ? \
                 WHERE id = ? AND status = 'running'",
                params![iso(self.clock.now()), id],
            )?;
            Ok(())
        })
    }

    /// Records a failed attempt: a retry with backoff, or dead-letter.
    pub fn fail(&self, id: i64, error: &str, permanent: bool) -> Result<FailOutcome> {
        let now = self.clock.now();
        let error = head(error, 2000);
        tx(self.conn, |c| {
            let (kind, attempts, max): (String, i64, i64) = c
                .query_row(
                    "SELECT type, attempts, max_attempts FROM tasks WHERE id = ?",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .ok_or_else(|| Error::NotFound(format!("task {id}")))?;
            let attempts = attempts + 1;
            if permanent || attempts >= max {
                c.execute(
                    "UPDATE tasks SET status = 'dead', attempts = ?, last_error = ?, lease_owner = NULL, \
                     lease_until = NULL, updated_at = ? WHERE id = ?",
                    params![attempts, error, iso(now), id],
                )?;
                let data = json!({"type": kind, "attempts": attempts, "error": head(error, 300)});
                log(
                    c,
                    self.clock,
                    id,
                    "transition",
                    Some("running"),
                    Some("dead"),
                    Some(&data),
                )?;
                return Ok(FailOutcome {
                    dead: true,
                    retry_in_s: None,
                    attempts,
                });
            }
            let t = self.cfg.for_type(&kind);
            let delay = backoff_delay(attempts, t.backoff_base_s, t.backoff_cap_s, random());
            c.execute(
                "UPDATE tasks SET status = 'pending', attempts = ?, last_error = ?, next_run_at = ?, \
                 lease_owner = NULL, lease_until = NULL, updated_at = ? WHERE id = ?",
                params![attempts, error, iso(shift(now, delay)), iso(now), id],
            )?;
            let rounded = (delay * 10.0).round() / 10.0;
            let data = json!({"attempt": attempts, "retry_in_s": rounded, "error": head(error, 300)});
            log(c, self.clock, id, "retry", None, None, Some(&data))?;
            Ok(FailOutcome {
                dead: false,
                retry_in_s: Some(delay),
                attempts,
            })
        })
    }

    /// Tasks per status.
    pub fn counts(&self) -> Result<BTreeMap<String, i64>> {
        let mut q = self
            .conn
            .prepare("SELECT status, COUNT(*) FROM tasks GROUP BY status")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn due_count(&self) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM tasks WHERE status = 'pending' AND next_run_at <= ?",
            [iso(self.clock.now())],
            |r| r.get(0),
        )?)
    }

    /// The newest dead-letter tasks, without those a newer one replaced on purpose.
    pub fn dead(&self, limit: i64) -> Result<Vec<Task>> {
        let mut q = self.conn.prepare(
            "SELECT * FROM tasks WHERE status = 'dead' AND COALESCE(last_error, '') NOT LIKE ? \
             ORDER BY updated_at DESC LIMIT ?",
        )?;
        let rows = q.query_map(params![SUPERSEDED, limit], Task::from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get(&self, id: i64) -> Result<Option<Task>> {
        Ok(self
            .conn
            .query_row("SELECT * FROM tasks WHERE id = ?", [id], Task::from_row)
            .optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FakeClock;
    use crate::db::testing::memory_db;

    const START: &str = "2026-11-26T06:00:00Z";

    fn status(conn: &Connection, id: i64) -> (String, i64) {
        conn.query_row("SELECT status, attempts FROM tasks WHERE id = ?", [id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap()
    }

    #[test]
    fn a_key_makes_one_task_and_one_event() {
        let (conn, clock, cfg) = (memory_db(), FakeClock::new(START), QueueCfg::default());
        let q = Queue {
            conn: &conn,
            clock: &clock,
            cfg: &cfg,
        };
        let add = || {
            q.enqueue("hh.chats", &json!({"b": 1, "a": "é"}), Some("k"), 0.0)
                .unwrap()
        };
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

    #[test]
    fn a_task_is_leased_once_retried_and_then_dead() {
        let (conn, clock) = (memory_db(), FakeClock::new(START));
        let mut cfg = QueueCfg::default();
        cfg.default.max_attempts = 2;
        let q = Queue {
            conn: &conn,
            clock: &clock,
            cfg: &cfg,
        };
        let (id, _) = q.enqueue("a", &json!({}), None, 0.0).unwrap();
        assert_eq!(q.lease("me", &Want::default()).unwrap().unwrap().id, id);
        assert!(
            q.lease("me", &Want::default()).unwrap().is_none(),
            "it is running"
        );
        let out = q.fail(id, "x", false).unwrap();
        let delay = out.retry_in_s.unwrap();
        assert!(!out.dead && (15.0..=30.0).contains(&delay), "{delay}");
        assert!(q.lease("me", &Want::default()).unwrap().is_none(), "not due yet");
        clock.advance(31);
        q.lease("me", &Want::default()).unwrap().unwrap();
        assert!(q.fail(id, "x", false).unwrap().dead);
        assert_eq!(status(&conn, id), ("dead".into(), 2));
    }

    #[test]
    fn an_expired_lease_goes_back_until_the_task_is_given_up() {
        let (conn, clock, cfg) = (memory_db(), FakeClock::new(START), QueueCfg::default());
        let q = Queue {
            conn: &conn,
            clock: &clock,
            cfg: &cfg,
        };
        q.enqueue("a", &json!({}), None, 0.0).unwrap();
        for want in [(1, 0), (1, 0), (0, 1)] {
            q.lease("me", &Want::default()).unwrap().unwrap();
            assert_eq!(q.reclaim_expired().unwrap().0, 0, "the lease still holds");
            clock.advance(601);
            let (returned, dead) = q.reclaim_expired().unwrap();
            assert_eq!((returned, dead.len()), want);
        }
        assert_eq!(status(&conn, 1), ("dead".into(), 0));
    }

    #[test]
    fn submits_go_first_and_one_at_a_time() {
        let (conn, clock, cfg) = (memory_db(), FakeClock::new(START), QueueCfg::default());
        let q = Queue {
            conn: &conn,
            clock: &clock,
            cfg: &cfg,
        };
        for (kind, platform) in [
            ("apply.fill", "lever"),
            ("scan.web", "hh"),
            ("apply.submit", "greenhouse"),
            ("apply.submit", "hh"),
            ("apply.submit", "ashby"),
        ] {
            q.enqueue(kind, &json!({"platform": platform}), None, 0.0)
                .unwrap();
        }
        let want = Want {
            single: &["apply.submit"],
            single_except: &["ashby", "lever"],
            ..Want::default()
        };
        let mut order = Vec::new();
        while let Some(t) = q.lease("me", &want).unwrap() {
            order.push(t.payload["platform"].as_str().unwrap().to_owned());
        }
        assert_eq!(
            order,
            ["greenhouse", "ashby", "hh", "lever"],
            "the second code-mailing submit waits"
        );
        let hh = Want {
            platforms: &["hh".to_owned()],
            ..Want::default()
        };
        assert_eq!(q.lease("me", &hh).unwrap().unwrap().kind, "apply.submit");
    }

    #[test]
    fn backoff_grows_to_its_cap() {
        assert_eq!(backoff_delay(1, 30.0, 3600.0, 0.0), 15.0);
        assert_eq!(backoff_delay(3, 30.0, 3600.0, 0.5), 90.0);
        assert_eq!(backoff_delay(5000, 30.0, 3600.0, 0.0), 1800.0);
        assert!((0.0..1.0).contains(&random()));
    }
}
