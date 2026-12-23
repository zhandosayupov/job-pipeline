//! `/status` (`bot/status.py`): a snapshot, and its text.

use std::collections::BTreeMap;
use std::path::Path;

use jiff::Timestamp;
use jobpipe_core::Result;
use jobpipe_core::clock::{Clock, day_start, iso, local, parse_iso};
use jobpipe_core::control::{SideEffects, is_paused, running_runs};
use jobpipe_core::notifier::mute;
use jobpipe_core::pystr::head;
use jobpipe_core::queue::{Queue, SUPERSEDED};
use jobpipe_core::states::Entity;
use rusqlite::{Connection, params_from_iter};

use crate::limits::{Worker, workers_status};

/// The calls of one model today.
#[derive(Debug, Clone, PartialEq)]
pub struct LlmUse {
    pub provider: String,
    pub model: String,
    pub calls: i64,
    pub ok: i64,
    pub tokens: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub now: Timestamp,
    pub tz: String,
    pub paused: bool,
    /// The line of the mute mode, when it is on.
    pub quiet: Option<String>,
    pub schema_version: i64,
    pub db_size_kb: u64,
    /// Tasks per status.
    pub tasks: BTreeMap<String, i64>,
    pub due: i64,
    /// (id, type, error) of the newest dead tasks.
    pub dead: Vec<(i64, String, String)>,
    /// (command, pid, since)
    pub running: Vec<(String, u32, String)>,
    /// (command, status, at)
    pub last_runs: Vec<(String, String, String)>,
    pub llm_today: Vec<LlmUse>,
    /// Providers in a cooldown or with an open breaker.
    pub providers: BTreeMap<String, String>,
    pub unknown_effects: Vec<String>,
    /// (what, how many) wait for the owner.
    pub needs_human: Vec<(&'static str, i64)>,
    /// The latest status per source.
    pub sources: BTreeMap<String, String>,
    pub workers: Vec<Worker>,
    pub notes: Vec<String>,
}

/// How many items of each kind wait for the owner (ADR 0017), those with none left out.
pub fn needs_human_counts(conn: &Connection) -> Result<Vec<(&'static str, i64)>> {
    let mut out = Vec::new();
    for e in [Entity::Job, Entity::Application, Entity::Conversation] {
        let states = e.needs_human();
        let marks = vec!["?"; states.len()].join(", ");
        let also = if e == Entity::Job {
            " OR (state = 'shortlisted' AND protected = 1)"
        } else {
            ""
        };
        let sql = format!(
            "SELECT COUNT(*) FROM {} WHERE state IN ({marks}){also}",
            e.table()
        );
        out.push((
            e.name(),
            conn.query_row(&sql, params_from_iter(states), |r| r.get(0))?,
        ));
    }
    let dead = conn.query_row(
        "SELECT COUNT(*) FROM tasks WHERE status = 'dead' AND COALESCE(last_error, '') NOT LIKE ?",
        [SUPERSEDED],
        |r| r.get(0),
    )?;
    let sql = "SELECT COUNT(*) FROM side_effects WHERE status = 'unknown'";
    let unknown = conn.query_row(sql, [], |r| r.get(0))?;
    out.extend([("task", dead), ("side_effect", unknown)]);
    out.retain(|(_, n)| *n > 0);
    Ok(out)
}

pub fn latest_source_status(conn: &Connection) -> Result<BTreeMap<String, String>> {
    let mut q = conn.prepare(
        "SELECT s.source, s.status FROM source_runs s \
         JOIN (SELECT source, MAX(id) id FROM source_runs GROUP BY source) m ON m.id = s.id",
    )?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// `llm_router.provider_status`: which providers are left alone, and until when.
fn provider_status(conn: &Connection, clock: &dyn Clock) -> Result<BTreeMap<String, String>> {
    let now = iso(clock.now());
    let mut q = conn.prepare("SELECT provider, breaker_until, cooldown_until FROM provider_state")?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let mut out = BTreeMap::new();
    for (name, breaker, cooldown) in
        rows.collect::<rusqlite::Result<Vec<(String, Option<String>, Option<String>)>>>()?
    {
        for (what, until) in [("breaker", breaker), ("cooldown", cooldown)] {
            if let Some(until) = until.filter(|u| *u > now) {
                let at = parse_iso(&until)?.strftime("%H:%M").to_string();
                out.insert(name, format!("{what} until {at} UTC"));
                break;
            }
        }
    }
    Ok(out)
}

pub fn gather(
    conn: &Connection,
    clock: &dyn Clock,
    queue: &Queue,
    tz: &str,
    db_path: &Path,
) -> Result<Snapshot> {
    let last_runs = conn
        .prepare(
            "SELECT command, status, COALESCE(finished_at, started_at) FROM runs WHERE status != 'running' \
             ORDER BY id DESC LIMIT 3",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let llm_today = conn
        .prepare(
            "SELECT provider, model, COUNT(*) AS calls, SUM(status = 'ok'), \
             COALESCE(SUM(tokens_in + tokens_out), 0) FROM llm_calls WHERE ts >= ? \
             GROUP BY provider, model ORDER BY provider, calls DESC",
        )?
        .query_map([iso(day_start(clock.now(), tz)?)], |r| {
            Ok(LlmUse {
                provider: r.get(0)?,
                model: r.get(1)?,
                calls: r.get(2)?,
                ok: r.get(3)?,
                tokens: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let effects = SideEffects {
        conn,
        clock,
        run_id: None,
    };
    Ok(Snapshot {
        now: clock.now(),
        tz: tz.to_owned(),
        paused: is_paused(conn)?,
        quiet: mute::status_line(conn, clock, tz)?,
        schema_version: conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |r| r.get(0),
        )?,
        db_size_kb: std::fs::metadata(db_path).map_or(0, |m| m.len() / 1024),
        tasks: queue.counts()?,
        due: queue.due_count()?,
        dead: queue
            .dead(3)?
            .into_iter()
            .map(|t| (t.id, t.kind, t.last_error.unwrap_or_default()))
            .collect(),
        running: running_runs(conn)?
            .into_iter()
            .map(|r| (r.command, r.pid, r.started_at))
            .collect(),
        last_runs,
        llm_today,
        providers: provider_status(conn, clock)?,
        unknown_effects: effects.unknown(false)?,
        needs_human: needs_human_counts(conn)?,
        sources: latest_source_status(conn)?,
        workers: workers_status(conn, clock)?,
        notes: Vec::new(),
    })
}

fn joined(parts: impl Iterator<Item = String>) -> String {
    parts.collect::<Vec<_>>().join(", ")
}

pub fn render(s: &Snapshot) -> Result<String> {
    let shown = |t: Timestamp| -> Result<String> { Ok(local(t, &s.tz)?.strftime("%d.%m %H:%M").to_string()) };
    let at = |stamp: &str| shown(parse_iso(stamp)?);
    let mut lines = vec![
        format!(
            "jobpipe {} · {} ({})",
            env!("CARGO_PKG_VERSION"),
            shown(s.now)?,
            s.tz
        ),
        if s.paused {
            "Пауза: ВКЛЮЧЕНА — внешние действия остановлены".into()
        } else {
            "Пауза: нет".into()
        },
        s.quiet.clone().unwrap_or_else(|| "Тишина: нет".into()),
    ];
    if !s.needs_human.is_empty() {
        let name = |kind: &str| match kind {
            "job" => "вакансии",
            "application" => "заявки",
            "conversation" => "переписки",
            "task" => "dead-задачи",
            _ => "неизвестный исход",
        };
        let counts = joined(s.needs_human.iter().map(|(k, n)| format!("{} {n}", name(k))));
        lines.push(format!("Ждёт тебя: {counts}"));
    }
    let tasks = if s.tasks.is_empty() {
        "пусто".into()
    } else {
        joined(s.tasks.iter().map(|(k, n)| format!("{k} {n}")))
    };
    let due = match s.due {
        0 => String::new(),
        n => format!(" · к запуску сейчас {n}"),
    };
    lines.extend([String::new(), format!("Очередь: {tasks}{due}")]);
    if !s.unknown_effects.is_empty() {
        lines.push("Исход неизвестен (реши: jobpipe effects resolve KEY done|failed|reset):".into());
        lines.extend(s.unknown_effects.iter().take(10).map(|k| format!("  {k}")));
    }
    if !s.dead.is_empty() {
        lines.push("Dead-letter (последние):".into());
        let line = |(id, kind, error): &(i64, String, String)| format!("  #{id} {kind}: {}", head(error, 80));
        lines.extend(s.dead.iter().map(line));
    }
    if !s.running.is_empty() {
        lines.push("Сейчас работает:".into());
        for (command, pid, since) in &s.running {
            lines.push(format!("  {command} (pid {pid}) с {}", at(since)?));
        }
    }
    if !s.last_runs.is_empty() {
        lines.push("Последние запуски:".into());
        for (command, status, when) in &s.last_runs {
            lines.push(format!("  {command}: {status}, {}", at(when)?));
        }
    }
    lines.push(String::new());
    if s.llm_today.is_empty() {
        lines.push("LLM сегодня: вызовов не было".into());
    } else {
        lines.push("LLM сегодня:".into());
    }
    for u in &s.llm_today {
        let target = if u.model.is_empty() {
            u.provider.clone()
        } else {
            format!("{}/{}", u.provider, u.model)
        };
        let (calls, ok, tokens) = (u.calls, u.ok, u.tokens);
        lines.push(format!("  {target}: {calls} вызовов, ok {ok}, {tokens} токенов"));
    }
    lines.extend(
        s.providers
            .iter()
            .map(|(name, state)| format!("  {name}: {state}")),
    );
    for w in &s.workers {
        let state = if w.online { "online" } else { "офлайн" };
        lines.push(format!(
            "Воркер {}: {state} (последний сигнал {})",
            w.id,
            at(&w.last_seen)?
        ));
    }
    if !s.sources.is_empty() {
        let bad: Vec<_> = s
            .sources
            .iter()
            .filter(|(_, status)| !matches!(status.as_str(), "ok" | "skipped"))
            .collect();
        let problems = if bad.is_empty() {
            String::new()
        } else {
            let each = joined(bad.iter().map(|(name, status)| format!("{name} ({status})")));
            format!(" · проблемы: {each}")
        };
        lines.push(format!("Источники: ok {}{problems}", s.sources.len() - bad.len()));
    }
    lines.push(format!("\nБД: схема v{}, {} КБ", s.schema_version, s.db_size_kb));
    lines.extend(s.notes.iter().cloned());
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_snapshot_reads_as_a_message() {
        let used = |model: &str, calls, ok, tokens| LlmUse {
            provider: "gemini".into(),
            model: model.into(),
            calls,
            ok,
            tokens,
        };
        let at = |t: &str| format!("2026-11-26T05:{t}:00.000000Z");
        let s = Snapshot {
            now: "2026-11-26T06:00:00Z".parse().unwrap(),
            tz: "Asia/Almaty".into(),
            paused: true,
            schema_version: 1,
            tasks: BTreeMap::from([("dead".into(), 1), ("pending".into(), 2)]),
            due: 1,
            dead: vec![(7, "selftest.fail".into(), "RuntimeError: boom".into())],
            running: vec![("run queue".into(), 123, at("59"))],
            last_runs: vec![("run queue".into(), "ok".into(), at("58"))],
            llm_today: vec![used("flash-lite", 3, 2, 120), used("", 2, 0, 0)],
            providers: BTreeMap::from([("gemini".into(), "cooldown until 06:01 UTC".into())]),
            db_size_kb: 64,
            sources: BTreeMap::from([
                ("greenhouse".into(), "ok".into()),
                ("hn".into(), "blocked".into()),
            ]),
            needs_human: vec![("application", 2), ("side_effect", 1)],
            unknown_effects: vec!["apply:acme:1".into()],
            notes: vec!["note".into()],
            ..Snapshot::default()
        };
        let want = "jobpipe 0.1.0 · 26.11 11:00 (Asia/Almaty)
Пауза: ВКЛЮЧЕНА — внешние действия остановлены
Тишина: нет
Ждёт тебя: заявки 2, неизвестный исход 1

Очередь: dead 1, pending 2 · к запуску сейчас 1
Исход неизвестен (реши: jobpipe effects resolve KEY done|failed|reset):
  apply:acme:1
Dead-letter (последние):
  #7 selftest.fail: RuntimeError: boom
Сейчас работает:
  run queue (pid 123) с 26.11 10:59
Последние запуски:
  run queue: ok, 26.11 10:58

LLM сегодня:
  gemini/flash-lite: 3 вызовов, ok 2, 120 токенов
  gemini: 2 вызовов, ok 0, 0 токенов
  gemini: cooldown until 06:01 UTC
Источники: ok 1 · проблемы: hn (blocked)

БД: схема v1, 64 КБ
note";
        assert_eq!(render(&s).unwrap(), want);
    }
}
