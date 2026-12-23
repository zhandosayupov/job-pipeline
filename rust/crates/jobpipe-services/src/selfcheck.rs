//! `selfcheck` (`services/selfcheck.py`): hourly checks that tell the owner when production breaks, once when a check
//! starts failing and once when it recovers. When all pass, an outside dead-man's switch is pinged.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use jiff::Timestamp;
use jobpipe_core::clock::{Clock, hours_since, iso, shift, system_time};
use jobpipe_core::config::{Config, LlmProvider};
use jobpipe_core::control::{SideEffects, get_flag, set_flag};
use jobpipe_core::db::SCHEMA_VERSION;
use jobpipe_core::http::{Request, Transport};
use jobpipe_core::notifier::Notifier;
use jobpipe_core::pyjson::dumps;
use jobpipe_core::{Error, Result, log};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::backup;
use crate::llm::{LlmError, Router};

const LAST_RUN: &str = "last_run.";
/// The laptop's tasks (`api/worker.py: WORKER_TYPES`): a backlog there is normal while the laptop sleeps.
pub const WORKER_TYPES: [&str; 6] = [
    "apply.fill",
    "apply.submit",
    "scan.web",
    "hh.raise",
    "hh.chats",
    "tg.draft",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// `detail` is kept only when the check fails.
fn check(name: impl Into<String>, ok: bool, detail: impl FnOnce() -> String) -> Check {
    Check {
        name: name.into(),
        ok,
        detail: if ok { String::new() } else { detail() },
    }
}

fn database(conn: &Connection, now: Timestamp) -> Check {
    let version = || -> rusqlite::Result<i64> {
        conn.execute(
            "INSERT INTO control(key, value, updated_at) VALUES ('selfcheck.write', '1', ?) \
             ON CONFLICT(key) DO UPDATE SET updated_at = excluded.updated_at",
            [iso(now)],
        )?;
        conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |r| r.get(0),
        )
    };
    match version() {
        Ok(v) => check("database", v == SCHEMA_VERSION, || {
            format!("schema {v}, code expects {SCHEMA_VERSION}")
        }),
        Err(e) => check("database", false, || e.to_string()),
    }
}

/// The whole file is read: 44 s on the VM.
fn intact(path: &Path) -> bool {
    let open = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY);
    let verdict = open.and_then(|c| c.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0)));
    verdict.is_ok_and(|v| v == "ok")
}

fn newest_backup(conn: &Connection, clock: &dyn Clock, dir: &Path) -> Result<Option<Check>> {
    let Some(path) = backup::list(dir).pop() else {
        let ran = get_flag(conn, &format!("{LAST_RUN}backup"))?.is_some_and(|v| !v.is_empty());
        return Ok(ran.then(|| check("backup", false, || "no backup file".into())));
    };
    let meta = std::fs::metadata(&path).map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))?;
    let written = meta.modified().unwrap_or(UNIX_EPOCH);
    let age = system_time(clock.now())
        .duration_since(written)
        .unwrap_or_default()
        .as_secs_f64()
        / 3600.0;
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mtime = written.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    // read once per file, then remembered
    let ident = format!("{name}:{}:{mtime}", meta.len());
    let seen = get_flag(conn, "selfcheck.backup_checked")?.unwrap_or_default();
    let good = if seen.starts_with(&format!("{ident} ")) {
        seen.ends_with(" ok")
    } else {
        let good = intact(&path);
        let verdict = if good { "ok" } else { "bad" };
        set_flag(
            conn,
            clock,
            "selfcheck.backup_checked",
            &format!("{ident} {verdict}"),
            "selfcheck",
        )?;
        good
    };
    Ok(Some(check("backup", age <= 26.0 && good, || {
        let good = if good { "True" } else { "False" };
        format!("{name}: {age:.0} h old, integrity {good}")
    })))
}

pub fn gather(conn: &Connection, clock: &dyn Clock, cfg: &Config) -> Result<Vec<Check>> {
    let sc = &cfg.settings.selfcheck;
    let now = clock.now();
    let age = |then: &str| hours_since(then, now);
    let mut out = vec![database(conn, now)];

    let mut args = vec![iso(shift(now, -60.0 * sc.task_overdue_min as f64))];
    args.extend(WORKER_TYPES.map(str::to_owned));
    let overdue: i64 = conn.query_row(
        "SELECT COUNT(*) FROM tasks WHERE status = 'pending' AND next_run_at < ? \
         AND type NOT IN (?, ?, ?, ?, ?, ?)",
        rusqlite::params_from_iter(args),
        |r| r.get(0),
    )?;
    let limit = sc.task_overdue_min;
    out.push(check("queue", overdue == 0, || {
        format!("{overdue} task(s) overdue > {limit} min")
    }));

    // of the last day only: older ones were told already and would keep the check red for ever
    let dead: i64 = conn.query_row(
        "SELECT COUNT(*) FROM tasks WHERE status = 'dead' AND updated_at >= ? \
         AND COALESCE(last_error, '') != 'superseded by a newer scan'",
        params![iso(shift(now, -86400.0))],
        |r| r.get(0),
    )?;
    out.push(check("dead_tasks", dead == 0, || {
        format!("{dead} dead task(s) today: jobpipe task list --status dead")
    }));

    let fx = SideEffects {
        conn,
        clock,
        run_id: None,
    };
    let unknown = fx.unknown(false)?.len();
    out.push(check("side_effects", unknown == 0, || {
        format!("{unknown} unknown outcome(s): jobpipe effects list")
    }));

    for (command, max) in &sc.max_age_hours.0 {
        let last = get_flag(conn, &format!("{LAST_RUN}{command}"))?.filter(|v| !v.is_empty());
        let Some(last) = last else {
            continue; // never ran here
        };
        let age = age(&last)?;
        out.push(check(format!("timer.{command}"), age <= *max, || {
            format!("last `run {command}` {age:.1} h ago (limit {max} h)")
        }));
    }

    out.extend(newest_backup(conn, clock, &cfg.data_dir().join("backups"))?);

    let mut q = conn.prepare("SELECT id, last_seen FROM workers")?;
    let workers = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    for (id, seen) in workers.collect::<rusqlite::Result<Vec<(String, String)>>>()? {
        let age = age(&seen)?;
        out.push(check(
            format!("worker.{id}"),
            age <= sc.worker_stale_hours,
            || format!("last heartbeat {age:.1} h ago"),
        ));
    }

    let mut q = conn.prepare(
        "SELECT s.source, s.finished_at, s.status FROM source_runs s JOIN (SELECT source, MAX(id) id FROM \
         source_runs GROUP BY source) m ON m.id = s.id",
    )?;
    let runs = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    for (source, finished, status) in
        runs.collect::<rusqlite::Result<Vec<(String, Option<String>, String)>>>()?
    {
        // whichever version collects it (ADR 0050)
        if !cfg.sources.sources.get(&source).is_some_and(|s| s.enabled) {
            continue;
        }
        let age = finished.filter(|f| !f.is_empty()).map(|f| age(&f)).transpose()?;
        let ok = age.is_some_and(|a| a <= sc.source_stale_hours);
        out.push(check(format!("source.{source}"), ok, || match age {
            None => format!("last run never finished ({status})"),
            Some(a) => format!("last fetched {a:.0} h ago ({status})"),
        }));
    }
    Ok(out)
}

#[derive(Default, PartialEq, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Pings {
    day: String,
    /// Answered today.
    ok: Vec<String>,
    /// Pings in a row without an answer.
    fails: BTreeMap<String, u32>,
}

/// One `ping` a day to every provider that is on and has a key, so a dead key or quota shows before labeling fails:
/// the chain hides a dead provider behind the next one. One that did not answer is asked again every hour, and is told
/// about after the second time in a row (a 503 passes). When nobody answers, that is the one alert.
fn llm(conn: &Connection, clock: &dyn Clock, cfg: &Config, router: &Router) -> Result<Vec<Check>> {
    const FLAG: &str = "selfcheck.llm_pings";
    let day = clock.now().strftime("%Y-%m-%d").to_string();
    let old: Pings = get_flag(conn, FLAG)?
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let on = |(name, p): &(String, LlmProvider)| {
        (p.enabled && cfg.secrets.get(&p.key_env).is_some()).then(|| name.clone())
    };
    let names: Vec<String> = cfg.llm.providers.0.iter().filter_map(on).collect();
    let mut now = old.clone();
    if now.day != day {
        now.ok.clear();
        now.day = day;
    }
    now.fails.retain(|name, _| names.contains(name));
    for name in &names {
        if now.ok.contains(name) {
            continue;
        }
        match router.ping(name) {
            Ok(_) => {
                now.ok.push(name.clone());
                now.fails.remove(name);
            }
            // skipped: our own quota, cooldown or breaker, which says nothing about the key or the service
            Err(LlmError::Unavailable { attempts, .. }) => {
                if !attempts.iter().all(|a| a.contains(": skipped (")) {
                    *now.fails.entry(name.clone()).or_default() += 1;
                }
            }
            // the prompt or the config: told as a failed ping, the other checks still count
            Err(LlmError::Other(e @ (Error::Config(_) | Error::Invalid(_)))) => {
                let data = json!({"error": e.to_string()});
                log::error("services.selfcheck", "the ping could not be asked", data);
                *now.fails.entry(name.clone()).or_default() += 1;
            }
            Err(LlmError::Other(e)) => return Err(e),
        }
    }
    if now != old {
        set_flag(conn, clock, FLAG, &dumps(&now), "selfcheck")?;
    }
    let fails = |name: &str| now.fails.get(name).copied().unwrap_or(0);
    if names.iter().all(|n| fails(n) > 0) {
        return Ok(vec![check("llm", false, || {
            "no LLM provider answered the daily ping (see /status)".into()
        })]);
    }
    let mut out = vec![check("llm", true, String::new)];
    out.extend(names.iter().map(|n| {
        check(format!("llm.{n}"), fails(n) < 2, || {
            format!("{n} did not answer {} pings in a row (see /status)", fails(n))
        })
    }));
    Ok(out)
}

pub fn run(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    notifier: &dyn Notifier,
    router: &Router,
    web: &dyn Transport,
) -> Result<Vec<Check>> {
    let mut checks = gather(conn, clock, cfg)?;
    if cfg.llm.tasks.get("ping").is_some() {
        checks.extend(llm(conn, clock, cfg, router)?);
    }
    let mut q = conn.prepare("SELECT key FROM control WHERE key LIKE 'selfcheck.%' AND value = 'fail'")?;
    let failing = q
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let name = |key: &str| key.strip_prefix("selfcheck.").unwrap_or(key).to_owned();
    for key in failing
        .iter()
        .filter(|k| !checks.iter().any(|c| c.name == name(k)))
    {
        set_flag(conn, clock, key, "gone", "selfcheck")?; // the source is off, the worker is removed
    }
    for c in &checks {
        let flag = format!("selfcheck.{}", c.name);
        let was_failing = failing.contains(&flag);
        if !c.ok && !was_failing {
            if notifier.send(&format!("🚨 selfcheck: {} — {}", c.name, c.detail), false) {
                set_flag(conn, clock, &flag, "fail", "selfcheck")?;
            }
        } else if c.ok && was_failing {
            notifier.send(&format!("✅ selfcheck: {} снова в порядке.", c.name), true);
            set_flag(conn, clock, &flag, "ok", "selfcheck")?;
        }
    }
    if let Some(url) = cfg
        .settings
        .selfcheck
        .ping_url
        .as_deref()
        .filter(|u| !u.is_empty())
        && checks.iter().all(|c| c.ok)
    {
        // a failed ping needs no handling: the outside service alerts when pings stop
        let _ = web.send(&Request {
            url,
            body: None,
            headers: &[],
            timeout: Duration::from_secs(10),
            follow_redirects: false,
        });
    }
    Ok(checks)
}
