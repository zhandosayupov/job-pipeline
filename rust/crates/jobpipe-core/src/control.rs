//! Kill switch, run registry and side-effect journal (`services/control.py`, ADR 0014).

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::clock::{Clock, iso};
use crate::db::tx;
use crate::events::{Event, record};
use crate::pyjson::dumps;
use crate::{Error, Result};

const PAUSED: &str = "paused";

pub fn get_flag(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM control WHERE key = ?", [key], |r| r.get(0))
        .optional()?)
}

pub fn set_flag(conn: &Connection, clock: &dyn Clock, key: &str, value: &str, actor: &str) -> Result<()> {
    tx(conn, |c| {
        let old = get_flag(c, key)?;
        upsert(c, clock, key, value)?;
        if old.as_deref() != Some(value) {
            let e = Event {
                entity: "control",
                entity_id: key,
                kind: "set",
                actor,
                from: old.as_deref(),
                to: Some(value),
                data: None,
            };
            record(c, clock, &e)?;
        }
        Ok(())
    })
}

fn upsert(conn: &Connection, clock: &dyn Clock, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO control(key, value, updated_at) VALUES (?, ?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![key, value, iso(clock.now())],
    )?;
    Ok(())
}

/// The self-check's mark that `run <command>` finished (`selfcheck.touch`): no event row.
pub fn touch(conn: &Connection, clock: &dyn Clock, command: &str) -> Result<()> {
    upsert(conn, clock, &format!("last_run.{command}"), &iso(clock.now()))
}

pub fn is_paused(conn: &Connection) -> Result<bool> {
    Ok(get_flag(conn, PAUSED)?.as_deref() == Some("1"))
}

/// Call before any external action and between the steps of a long loop.
pub fn guard(conn: &Connection) -> Result<()> {
    if is_paused(conn)? {
        Err(Error::Paused)
    } else {
        Ok(())
    }
}

// --- run registry: `/pause` finds the process here, whatever language it is written in -------------------------

pub fn start_run(conn: &Connection, clock: &dyn Clock, command: &str) -> Result<i64> {
    let pid = std::process::id();
    tx(conn, |c| {
        c.execute(
            "INSERT INTO runs(command, pid, proc_start, host, status, started_at) VALUES (?, ?, ?, ?, 'running', ?)",
            params![command, pid, process_identity(pid), hostname(), iso(clock.now())],
        )?;
        Ok(c.last_insert_rowid())
    })
}

pub fn finish_run(
    conn: &Connection,
    clock: &dyn Clock,
    run_id: i64,
    status: &str,
    info: &Value,
) -> Result<()> {
    tx(conn, |c| {
        c.execute(
            "UPDATE runs SET status = ?, finished_at = ?, info_json = ? WHERE id = ? AND status = 'running'",
            params![status, iso(clock.now()), dumps(info), run_id],
        )?;
        Ok(())
    })
}

/// Boot id and start time: the same token Python writes, so its kill switch recognises this process and never signals
/// a reused pid. None outside Linux (then only liveness is checked).
pub fn process_identity(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // field 2 (the name) may hold spaces and brackets; field 3 starts after the last bracket
    let start = stat[stat.rfind(')')? + 2..]
        .split_whitespace()
        .nth(22 - 3)?
        .to_owned();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(format!("{}:{start}", boot.trim()))
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_owned())
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_default()
}

// --- side-effect journal ---------------------------------------------------------------------------------------

/// Writes the key before acting. A `planned` key found later means the outcome is unknown: the owner decides, nothing
/// is retried.
pub struct SideEffects<'a> {
    pub conn: &'a Connection,
    pub clock: &'a dyn Clock,
    pub run_id: Option<i64>,
}

impl SideEffects<'_> {
    /// Reserves the key. False when it exists in any status: do not act again.
    pub fn plan(&self, key: &str, kind: &str, data: &Value) -> Result<bool> {
        guard(self.conn)?;
        let now = iso(self.clock.now());
        tx(self.conn, |c| {
            let n = c.execute(
                "INSERT OR IGNORE INTO side_effects(key, kind, status, run_id, data_json, created_at, updated_at) \
                 VALUES (?, ?, 'planned', ?, ?, ?, ?)",
                params![key, kind, self.run_id, dumps(data), now, now],
            )?;
            Ok(n == 1)
        })
    }

    pub fn mark(&self, key: &str, status: &str) -> Result<()> {
        if !matches!(status, "done" | "failed" | "unknown") {
            return Err(Error::Invalid(status.to_owned()));
        }
        tx(self.conn, |c| {
            c.execute(
                "UPDATE side_effects SET status = ?, updated_at = ? WHERE key = ?",
                params![status, iso(self.clock.now()), key],
            )?;
            Ok(())
        })
    }

    pub fn status(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT status FROM side_effects WHERE key = ?", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::clock::FakeClock;
    use crate::db::testing::memory_db;

    #[test]
    fn a_side_effect_is_reserved_once() {
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        let fx = SideEffects {
            conn: &conn,
            clock: &clock,
            run_id: None,
        };
        assert!(fx.plan("k", "submit", &json!({})).unwrap());
        assert!(!fx.plan("k", "submit", &json!({})).unwrap());
        fx.mark("k", "failed").unwrap();
        assert!(
            !fx.plan("k", "submit", &json!({})).unwrap(),
            "a failed key stays blocked"
        );
        assert_eq!(fx.status("k").unwrap().as_deref(), Some("failed"));
        assert!(fx.mark("k", "planned").is_err());
    }

    #[test]
    fn nothing_is_planned_while_paused() {
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        set_flag(&conn, &clock, "paused", "1", "owner").unwrap();
        let fx = SideEffects {
            conn: &conn,
            clock: &clock,
            run_id: None,
        };
        assert!(matches!(fx.plan("k", "submit", &json!({})), Err(Error::Paused)));
        assert_eq!(fx.status("k").unwrap(), None);
    }

    #[test]
    fn a_flag_logs_an_event_only_when_it_changes() {
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        set_flag(&conn, &clock, "a", "1", "owner").unwrap();
        set_flag(&conn, &clock, "a", "1", "owner").unwrap();
        touch(&conn, &clock, "collect").unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            get_flag(&conn, "last_run.collect").unwrap().unwrap(),
            "2026-11-26T06:00:00.000000Z"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_run_carries_the_identity_the_kill_switch_checks() {
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        let id = start_run(&conn, &clock, "run collect").unwrap();
        let (pid, start): (u32, String) = conn
            .query_row("SELECT pid, proc_start FROM runs WHERE id = ?", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(pid, std::process::id());
        assert_eq!(Some(start), process_identity(pid));
    }
}
