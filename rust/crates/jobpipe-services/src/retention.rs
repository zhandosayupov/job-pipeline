//! `run retention` (`services/retention.py`, ADR 0018, 0048): old detail is deleted or compacted to its resolution.
//!
//! The rows are looked up first with no lock held and written in batches; each write repeats the condition, so a row
//! that changed in between is left alone. A run cut short is finished by the next one.

use std::path::Path;
use std::time::Duration;

use jobpipe_core::Result;
use jobpipe_core::clock::{Clock, iso, shift, system_time};
use jobpipe_core::config::RetentionCfg;
use jobpipe_core::db::tx;
use jobpipe_core::pyjson::dumps;
use jobpipe_core::states::{Entity, JOB_NOT_OK};
use rusqlite::{Connection, params, params_from_iter, types::Value as Sql};
use serde_json::{Map, Value};

/// Rows per write transaction.
const BATCH: usize = 200;
/// Pages per step of the incremental vacuum (2 MB).
const VACUUM_PAGES: i64 = 500;
/// Between transactions, so that a waiting writer gets its turn.
const PAUSE: Duration = Duration::from_millis(50);

fn marks(n: usize) -> String {
    vec!["?"; n].join(", ")
}

fn text(s: &str) -> Sql {
    s.to_owned().into()
}

struct Job<'a> {
    conn: &'a Connection,
    dry_run: bool,
}

impl Job<'_> {
    fn ids(&self, table: &str, key: &str, filter: &str, args: &[Sql]) -> Result<Vec<Sql>> {
        let mut q = self
            .conn
            .prepare(&format!("SELECT {key} FROM {table} WHERE {filter}"))?;
        Ok(q.query_map(params_from_iter(args), |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// `verb` on every row that passes the filter. Returns how many.
    fn each(&self, verb: &str, table: &str, key: &str, filter: &str, args: &[Sql]) -> Result<usize> {
        let ids = self.ids(table, key, filter, args)?;
        if self.dry_run {
            return Ok(ids.len());
        }
        let mut n = 0;
        for ids in ids.chunks(BATCH) {
            let sql = format!("{verb} WHERE {key} IN ({}) AND ({filter})", marks(ids.len()));
            n += tx(self.conn, |c| {
                Ok(c.execute(&sql, params_from_iter(ids.iter().chain(args)))?)
            })?;
            std::thread::sleep(PAUSE);
        }
        Ok(n)
    }

    fn delete(&self, table: &str, key: &str, filter: &str, args: &[Sql]) -> Result<usize> {
        self.each(&format!("DELETE FROM {table}"), table, key, filter, args)
    }

    /// Summed into llm_daily and deleted in one transaction: apart, a crash would count a day twice.
    fn roll_up_llm_calls(&self, before: &str) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM llm_calls WHERE ts < ?", [before], |r| {
                r.get(0)
            })?;
        if self.dry_run || n == 0 {
            return Ok(n as usize);
        }
        tx(self.conn, |c| {
            c.execute(
                "INSERT INTO llm_daily(day, provider, task, calls, ok, tokens_in, tokens_out, cost_usd) \
                 SELECT substr(ts, 1, 10), provider, task, COUNT(*), SUM(status = 'ok'), SUM(tokens_in), \
                 SUM(tokens_out), SUM(cost_usd) FROM llm_calls WHERE ts < ? GROUP BY 1, 2, 3 \
                 ON CONFLICT(day, provider, task) DO UPDATE SET calls = calls + excluded.calls, \
                 ok = ok + excluded.ok, tokens_in = tokens_in + excluded.tokens_in, \
                 tokens_out = tokens_out + excluded.tokens_out, cost_usd = cost_usd + excluded.cost_usd",
                [before],
            )?;
            Ok(c.execute("DELETE FROM llm_calls WHERE ts < ?", [before])?)
        })
    }

    /// Finished rows keep only the listed fields and how they ended.
    fn compact(&self, entity: Entity, states: &[&str], before: &str, keep: &[String]) -> Result<usize> {
        let table = entity.table();
        let filter = format!(
            "state IN ({}) AND updated_at < ? AND json_extract(data_json, '$.compacted') IS NOT 1",
            marks(states.len())
        );
        let mut args: Vec<Sql> = states.iter().map(|s| text(s)).collect();
        args.push(text(before));
        let ids = self.ids(table, "id", &filter, &args)?;
        if self.dry_run {
            return Ok(ids.len());
        }
        let mut n = 0;
        for ids in ids.chunks(BATCH) {
            let sql = format!(
                "SELECT id, state, data_json FROM {table} WHERE id IN ({}) AND ({filter})",
                marks(ids.len())
            );
            n += tx(self.conn, |c| {
                let rows = c
                    .prepare(&sql)?
                    .query_map(params_from_iter(ids.iter().chain(&args)), |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })?
                    .collect::<rusqlite::Result<Vec<(String, String, String)>>>()?;
                let mut update = c.prepare(&format!("UPDATE {table} SET data_json = ? WHERE id = ?"))?;
                for (id, state, data) in &rows {
                    update.execute(params![compacted(data, keep, state), id])?;
                }
                Ok(rows.len())
            })?;
            std::thread::sleep(PAUSE);
        }
        Ok(n)
    }
}

fn compacted(data: &str, keep: &[String], resolution: &str) -> String {
    let data: Map<String, Value> = serde_json::from_str(data).unwrap_or_default();
    let mut out: Map<String, Value> = data.into_iter().filter(|(k, _)| keep.contains(k)).collect();
    out.insert("resolution".into(), resolution.into());
    out.insert("compacted".into(), true.into());
    dumps(&out)
}

/// Applies the policy; a dry run only counts. The counts, in the order they are printed.
pub fn run(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &RetentionCfg,
    dry_run: bool,
) -> Result<Vec<(&'static str, usize)>> {
    let now = clock.now();
    let before = |days: i64| iso(shift(now, -(days as f64) * 86400.0));
    let job = Job { conn, dry_run };
    let none = Vec::new();
    let keep = |entity: Entity| cfg.keep_fields.get(entity.name()).unwrap_or(&none);
    let old = |days: i64| vec![text(&before(days))];
    let stamp = text(&iso(now));
    let counts = vec![
        (
            "tasks_done",
            job.delete(
                "tasks",
                "id",
                "status = 'done' AND updated_at < ?",
                &old(cfg.tasks_done_days),
            )?,
        ),
        (
            "tasks_dead",
            job.delete(
                "tasks",
                "id",
                "status = 'dead' AND updated_at < ?",
                &old(cfg.tasks_dead_days),
            )?,
        ),
        (
            "runs",
            job.delete(
                "runs",
                "id",
                "status != 'running' AND started_at < ?",
                &old(cfg.runs_days),
            )?,
        ),
        ("llm_calls", job.roll_up_llm_calls(&before(cfg.llm_calls_days))?),
        (
            "events",
            job.delete(
                "events",
                "id",
                // the funnel's history is kept
                "ts < ? AND entity NOT IN ('application', 'conversation', 'side_effect')",
                &old(cfg.events_days),
            )?,
        ),
        (
            "jobs_compacted",
            job.compact(
                Entity::Job,
                &JOB_NOT_OK,
                &before(cfg.jobs_compact_days),
                keep(Entity::Job),
            )?,
        ),
        (
            "applications_compacted",
            job.compact(
                Entity::Application,
                &Entity::Application.terminal(),
                &before(cfg.applications_compact_days),
                keep(Entity::Application),
            )?,
        ),
        (
            // no running cooldown or breaker and no failures: the row says nothing
            "provider_state",
            job.delete(
                "provider_state",
                "provider",
                "consecutive_failures = 0 AND (cooldown_until IS NULL OR cooldown_until < ?) \
                 AND (breaker_until IS NULL OR breaker_until < ?)",
                &[stamp.clone(), stamp],
            )?,
        ),
        (
            "side_effects_compacted",
            job.each(
                "UPDATE side_effects SET data_json = '{}'",
                "side_effects",
                "key",
                "status IN ('done', 'failed') AND updated_at < ? AND data_json != '{}'",
                &old(cfg.side_effects_compact_days),
            )?,
        ),
        (
            // recruiter mail keeps its headers and category, the text goes
            "messages_compacted",
            job.each(
                "UPDATE messages SET body = '', data_json = json_remove(data_json, '$.links')",
                "messages",
                "id",
                "ts < ? AND body != '' AND processed_at IS NOT NULL",
                &old(cfg.messages_compact_days),
            )?,
        ),
    ];
    if !dry_run {
        give_back(conn)?;
    }
    Ok(counts)
}

/// Returns free pages to the disk in short steps.
fn give_back(conn: &Connection) -> Result<()> {
    let free = || conn.query_row("PRAGMA freelist_count", [], |r| r.get::<_, i64>(0));
    let run = |sql: &str| -> Result<()> {
        let mut q = conn.prepare(sql)?;
        let mut rows = q.query([])?;
        while rows.next()?.is_some() {}
        Ok(())
    };
    let mut left = free()?;
    while left > 0 {
        run(&format!("PRAGMA incremental_vacuum({VACUUM_PAGES})"))?;
        let now = free()?;
        if now >= left {
            break; // not an auto_vacuum file: nothing to give back
        }
        left = now;
        std::thread::sleep(PAUSE);
    }
    run("PRAGMA wal_checkpoint(TRUNCATE)")
}

/// Form screenshots older than `days` leave the disk; the ones sent to the owner stay in Telegram.
pub fn prune_screenshots(data_dir: &Path, clock: &dyn Clock, days: i64, dry_run: bool) -> usize {
    let cut = system_time(shift(clock.now(), -(days as f64) * 86400.0));
    let entries = |dir: &Path| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
    };
    let old = |p: &Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < cut)
    };
    entries(&data_dir.join("artifacts"))
        .flat_map(|dir| entries(&dir).collect::<Vec<_>>())
        .filter(|p| p.extension().is_some_and(|e| e == "png") && old(p))
        .filter(|p| dry_run || std::fs::remove_file(p).is_ok())
        .count()
}
