//! Kill switch, run registry and side-effect journal (`services/control.py`, ADR 0014).

use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::clock::{Clock, iso};
use crate::db::tx;
use crate::events::{Event, record};
use crate::pyjson::dumps;
use crate::{Error, Result, log};

pub const PAUSED: &str = "paused";

pub fn get_flag(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM control WHERE key = ?", [key], |r| r.get(0))
        .optional()?)
}

pub fn set_flag(conn: &Connection, clock: &dyn Clock, key: &str, value: &str, actor: &str) -> Result<()> {
    tx(conn, |c| {
        let old = get_flag(c, key)?;
        put(c, clock, key, value)?;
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

/// Bookkeeping, not a decision: no event row.
pub fn put(conn: &Connection, clock: &dyn Clock, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO control(key, value, updated_at) VALUES (?, ?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![key, value, iso(clock.now())],
    )?;
    Ok(())
}

/// The self-check's mark that `run <command>` finished (`selfcheck.touch`): no event row.
pub fn touch(conn: &Connection, clock: &dyn Clock, command: &str) -> Result<()> {
    put(conn, clock, &format!("last_run.{command}"), &iso(clock.now()))
}

pub fn is_paused(conn: &Connection) -> Result<bool> {
    Ok(get_flag(conn, PAUSED)?.as_deref() == Some("1"))
}

/// Nothing is sent on a platform until the owner turned its dry run off.
pub fn is_dry_run(conn: &Connection, platform: &str) -> Result<bool> {
    Ok(get_flag(conn, &format!("dry_run.{platform}"))?.as_deref() != Some("0"))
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

/// A recorded process that still runs and is the same one, not a reused pid. Outside Linux nothing can be told, so the
/// answer is yes: a live run is never marked as failed by mistake.
pub fn is_same_process(pid: u32, recorded: Option<&str>) -> bool {
    if !cfg!(target_os = "linux") {
        return true;
    }
    if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
        return false;
    }
    recorded.is_none_or(|r| process_identity(pid).as_deref() == Some(r))
}

/// A row of `runs` that says it still runs on this host.
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub id: i64,
    pub command: String,
    pub pid: u32,
    pub proc_start: Option<String>,
    pub started_at: String,
}

impl Run {
    fn alive(&self) -> bool {
        is_same_process(self.pid, self.proc_start.as_deref())
    }
}

pub fn running_runs(conn: &Connection) -> Result<Vec<Run>> {
    let mut q = conn.prepare(
        "SELECT id, command, pid, proc_start, started_at FROM runs WHERE status = 'running' AND host = ? ORDER BY id",
    )?;
    let rows = q.query_map([hostname()], |r| {
        Ok(Run {
            id: r.get(0)?,
            command: r.get(1)?,
            pid: r.get(2)?,
            proc_start: r.get(3)?,
            started_at: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn vanished(conn: &Connection, clock: &dyn Clock, run: &Run) -> Result<()> {
    finish_run(
        conn,
        clock,
        run.id,
        "failed",
        &json!({"reason": "process vanished"}),
    )
}

/// Marks `running` rows of this host whose process is gone (a crash, a reboot) as failed.
pub fn reap_stale_runs(conn: &Connection, clock: &dyn Clock) -> Result<usize> {
    let mut n = 0;
    for run in running_runs(conn)?.iter().filter(|r| !r.alive()) {
        vanished(conn, clock, run)?;
        n += 1;
    }
    Ok(n)
}

/// What the kill switch did, by pid.
#[derive(Debug, Default, PartialEq)]
pub struct KillReport {
    pub terminated: Vec<u32>,
    /// Those of them that had to be killed after the grace.
    pub killed: Vec<u32>,
    pub already_gone: Vec<u32>,
    /// Rounded to hundredths, as the owner reads it.
    pub elapsed_s: f64,
}

/// SIGTERM to every recorded process of this host that still runs, except `exclude_pid` (this process when None), then
/// SIGKILL to those alive after `grace`. A pid that now belongs to another process is never signalled.
pub fn stop_running(
    conn: &Connection,
    clock: &dyn Clock,
    grace: Duration,
    exclude_pid: Option<u32>,
    sleep: &mut dyn FnMut(Duration),
) -> Result<KillReport> {
    let start = Instant::now();
    let own = exclude_pid.unwrap_or_else(std::process::id);
    let (mut report, mut targets) = (KillReport::default(), Vec::new());
    for run in running_runs(conn)?.into_iter().filter(|r| r.pid != own) {
        if run.alive() && signal(run.pid, Stop::Ask)? {
            report.terminated.push(run.pid);
            targets.push(run);
        } else {
            report.already_gone.push(run.pid);
            vanished(conn, clock, &run)?;
        }
    }
    let asked = Instant::now();
    while asked.elapsed() < grace && targets.iter().any(Run::alive) {
        sleep(Duration::from_millis(200));
    }
    for run in &targets {
        // checked again: it may have ended and its pid been given away during the grace
        if run.alive() && signal(run.pid, Stop::Force)? {
            report.killed.push(run.pid);
        }
        finish_run(conn, clock, run.id, "killed", &json!({"reason": "kill switch"}))?;
    }
    report.elapsed_s = (start.elapsed().as_secs_f64() * 100.0).round() / 100.0;
    Ok(report)
}

#[derive(Clone, Copy)]
enum Stop {
    Ask,
    Force,
}

/// False when there is no such process, or when it is not ours: the rest must still be stopped.
#[cfg(unix)]
fn signal(pid: u32, how: Stop) -> Result<bool> {
    use rustix::process::{Pid, Signal, kill_process};
    let Some(target) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return Ok(false); // 0 would be the whole process group
    };
    let signal = match how {
        Stop::Ask => Signal::TERM,
        Stop::Force => Signal::KILL,
    };
    match kill_process(target, signal) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH) => Ok(false),
        Err(rustix::io::Errno::PERM) => {
            log::error(
                "control",
                "cannot stop a process that is not ours",
                json!({"pid": pid}),
            );
            Ok(false)
        }
        Err(e) => Err(Error::Invalid(format!("cannot stop pid {pid}: {e}"))),
    }
}

#[cfg(not(unix))]
fn signal(pid: u32, _: Stop) -> Result<bool> {
    Err(Error::Invalid(format!("cannot stop pid {pid} on this system")))
}

pub fn hostname() -> String {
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

    /// A `planned` key whose run is no longer running was interrupted mid-action: it becomes `unknown` for the owner,
    /// never retried. Not a submit still waiting in the queue: the worker API reserves its key and has no run.
    pub fn orphaned_to_unknown(&self) -> Result<Vec<String>> {
        tx(self.conn, |c| {
            let mut q = c.prepare(
                "SELECT s.key FROM side_effects s LEFT JOIN runs r ON r.id = s.run_id \
                 WHERE s.status = 'planned' AND (r.id IS NULL OR r.status != 'running') \
                 AND NOT (s.kind = 'submit' AND EXISTS (SELECT 1 FROM tasks t \
                 WHERE t.type IN ('apply.submit', 'apply.email') AND t.status IN ('pending', 'running') \
                 AND json_extract(t.payload_json, '$.app_id') = json_extract(s.data_json, '$.app_id')))",
            )?;
            let keys: Vec<String> = q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            for key in &keys {
                c.execute(
                    "UPDATE side_effects SET status = 'unknown', updated_at = ? WHERE key = ?",
                    params![iso(self.clock.now()), key],
                )?;
                let e = Event {
                    entity: "side_effect",
                    entity_id: key,
                    kind: "transition",
                    actor: "system",
                    from: Some("planned"),
                    to: Some("unknown"),
                    data: None,
                };
                record(c, self.clock, &e)?;
            }
            Ok(keys)
        })
    }

    /// Keys with an unknown outcome. An hh resume raise is left out: it costs nothing to repeat (ADR 0040).
    pub fn unknown(&self, only_unnotified: bool) -> Result<Vec<String>> {
        self.keys(
            "SELECT key FROM side_effects WHERE status = 'unknown' AND (? = 0 OR notified_at IS NULL) \
             AND kind != 'hh_raise' ORDER BY updated_at",
            [only_unnotified],
        )
    }

    /// The same with the raises, for `/status`.
    pub fn all_unknown(&self) -> Result<Vec<String>> {
        self.keys(
            "SELECT key FROM side_effects WHERE status = 'unknown' ORDER BY updated_at",
            [],
        )
    }

    fn keys(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<String>> {
        let mut q = self.conn.prepare(sql)?;
        Ok(q.query_map(params, |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn mark_notified(&self, keys: &[String]) -> Result<()> {
        tx(self.conn, |c| {
            for key in keys {
                c.execute(
                    "UPDATE side_effects SET notified_at = ? WHERE key = ?",
                    params![iso(self.clock.now()), key],
                )?;
            }
            Ok(())
        })
    }

    /// The owner's decision on a key: `done` (it happened), `failed` (it did not, keep it blocked) or `reset` (forget
    /// the key, so the action may run again).
    pub fn resolve(&self, key: &str, outcome: &str, actor: &str) -> Result<()> {
        if !matches!(outcome, "done" | "failed" | "reset") {
            return Err(Error::Invalid(outcome.to_owned()));
        }
        tx(self.conn, |c| {
            let old: String = c
                .query_row("SELECT status FROM side_effects WHERE key = ?", [key], |r| {
                    r.get(0)
                })
                .optional()?
                .ok_or_else(|| Error::NotFound(format!("side effect {key:?}")))?;
            if outcome == "reset" {
                c.execute("DELETE FROM side_effects WHERE key = ?", [key])?;
            } else {
                c.execute(
                    "UPDATE side_effects SET status = ?, updated_at = ? WHERE key = ?",
                    params![outcome, iso(self.clock.now()), key],
                )?;
            }
            let e = Event {
                entity: "side_effect",
                entity_id: key,
                kind: "resolved",
                actor,
                from: Some(&old),
                to: Some(outcome),
                data: None,
            };
            record(c, self.clock, &e)?;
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
    fn an_interrupted_action_is_unknown_unless_its_submit_still_waits() {
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        let fx = SideEffects {
            conn: &conn,
            clock: &clock,
            run_id: None,
        };
        fx.plan("gone", "submit", &json!({"app_id": "app:1"})).unwrap();
        fx.plan("waits", "submit", &json!({"app_id": "app:2"})).unwrap();
        conn.execute(
            "INSERT INTO tasks(type, payload_json, status, max_attempts, next_run_at, created_at, updated_at) \
             VALUES ('apply.submit', '{\"app_id\": \"app:2\"}', 'pending', 1, '', '', '')",
            [],
        )
        .unwrap();
        assert_eq!(fx.orphaned_to_unknown().unwrap(), ["gone"]);
        assert_eq!(fx.unknown(true).unwrap(), ["gone"]);
        fx.mark_notified(&["gone".to_owned()]).unwrap();
        assert!(fx.unknown(true).unwrap().is_empty() && fx.unknown(false).unwrap().len() == 1);
        fx.resolve("gone", "reset", "owner").unwrap();
        assert!(
            fx.plan("gone", "submit", &json!({})).unwrap(),
            "reset allows it again"
        );
        assert!(fx.resolve("nothing", "done", "owner").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_run_whose_process_is_gone_is_reaped() {
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        start_run(&conn, &clock, "run queue").unwrap();
        let other = start_run(&conn, &clock, "run queue").unwrap();
        conn.execute(
            "UPDATE runs SET proc_start = 'another boot:1' WHERE id = ?",
            [other],
        )
        .unwrap();
        assert_eq!(reap_stale_runs(&conn, &clock).unwrap(), 1);
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM runs WHERE status = 'running'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(left, 1, "this process is alive");
    }

    #[cfg(target_os = "linux")]
    fn child_run(conn: &Connection, clock: &FakeClock, script: &str) -> (std::process::Child, i64) {
        let child = std::process::Command::new("sh")
            .args(["-c", script])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let id = start_run(conn, clock, "run queue").unwrap();
        conn.execute(
            "UPDATE runs SET pid = ?, proc_start = ? WHERE id = ?",
            params![child.id(), process_identity(child.id()), id],
        )
        .unwrap();
        (child, id)
    }

    #[cfg(target_os = "linux")]
    fn run_status(conn: &Connection, id: i64) -> (String, String) {
        conn.query_row("SELECT status, info_json FROM runs WHERE id = ?", [id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_kill_switch_ends_a_real_process_within_the_grace() {
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        let own = start_run(&conn, &clock, "bot").unwrap();
        let (mut child, id) = child_run(&conn, &clock, "exec sleep 60");
        let mut nap = |d| {
            std::thread::sleep(d);
            child.try_wait().unwrap(); // the parent reaps it; a zombie still counts as alive
        };
        let report = stop_running(&conn, &clock, Duration::from_secs(8), None, &mut nap).unwrap();
        assert_eq!(report.terminated, [child.id()]);
        assert!(report.killed.is_empty() && report.already_gone.is_empty() && report.elapsed_s < 8.0);
        assert!(!child.wait().unwrap().success());
        let want = ("killed".into(), "{\"reason\": \"kill switch\"}".into());
        assert_eq!(run_status(&conn, id), want);
        assert_eq!(run_status(&conn, own).0, "running", "never itself");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_ignores_the_request_is_killed() {
        use std::io::BufRead;
        use std::os::unix::process::ExitStatusExt;
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        let (mut child, id) = child_run(
            &conn,
            &clock,
            "trap '' TERM; echo ready; while :; do sleep 0.05; done",
        );
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let grace = Duration::from_millis(300);
        let report = stop_running(&conn, &clock, grace, None, &mut std::thread::sleep).unwrap();
        assert_eq!(
            (&report.terminated, &report.killed),
            (&vec![child.id()], &vec![child.id()])
        );
        assert_eq!(child.wait().unwrap().signal(), Some(9));
        assert_eq!(run_status(&conn, id).0, "killed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_kill_switch_never_signals_a_reused_pid() {
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        let (mut child, id) = child_run(&conn, &clock, "exec sleep 60");
        conn.execute("UPDATE runs SET proc_start = 'someone-else' WHERE id = ?", [id])
            .unwrap();
        let report = stop_running(&conn, &clock, Duration::from_secs(1), None, &mut |_| {}).unwrap();
        assert!(report.terminated.is_empty());
        assert_eq!(report.already_gone, [child.id()]);
        assert!(
            child.try_wait().unwrap().is_none(),
            "the innocent process is still alive"
        );
        let want = ("failed".into(), "{\"reason\": \"process vanished\"}".into());
        assert_eq!(run_status(&conn, id), want);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_dry_run_is_on_until_it_is_turned_off() {
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        assert!(is_dry_run(&conn, "hh").unwrap());
        set_flag(&conn, &clock, "dry_run.hh", "0", "owner").unwrap();
        assert!(!is_dry_run(&conn, "hh").unwrap() && is_dry_run(&conn, "lever").unwrap());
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
