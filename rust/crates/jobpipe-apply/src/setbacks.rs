//! What goes wrong on the way of an application, and how it gets back on it (`services/apply.py`): walls and refusals,
//! a broken worker, lost results and the daily second try. An unknown outcome of a submit goes to the owner.

use jobpipe_core::Result;
use jobpipe_core::clock::{Clock, local};
use jobpipe_core::config::{Config, Interrupted};
use jobpipe_core::control::{get_flag, set_flag};
use jobpipe_core::events::transition;
use jobpipe_core::log;
use jobpipe_core::notifier::{Buttons, Notifier};
use jobpipe_core::pystr::head;
use jobpipe_core::queue::Queue;
use jobpipe_core::states::Entity;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::app_data;
use crate::apply::{
    EMAIL, FILL, Job, PLATFORM, Report, SUBMIT, due, enqueue, forget_reservation, in_minutes, send,
    side_effects, step,
};
use crate::limits::{BLOCK_HOST_AFTER, note_refusal, side_effect_key};
use crate::{Rx, rx_case};

const LOGIN_RETRY_H: i64 = 6;
const LOGIN_RETRIES: i64 = 4;
const SITE_NOTE_H: i64 = 24;
const INFRA_RETRY_MIN: i64 = 30;
const INFRA_NOTE_H: i64 = 6;
/// Tries per application before the owner is asked.
const MAX_TRIES: i64 = 3;
const REQUEUE_FLAG: &str = "apply.requeued_on";
const REQUEUE_HOUR: i8 = 6;
const LOST_MIN: i64 = 30;

/// Back to `ready` for a later attempt. The states let a submit go back only through `awaiting_approval`.
fn back_to_ready(
    conn: &Connection,
    clock: &dyn Clock,
    app_id: &str,
    from: &str,
    reason: &str,
    data: &Value,
) -> Result<()> {
    let mut from = from;
    if from == "submitting" {
        let (to, why) = ([from, "awaiting_approval"], json!({"reason": reason}));
        step(conn, clock, app_id, to, "worker", &why)?;
        from = "awaiting_approval";
    }
    step(conn, clock, app_id, [from, "ready"], "worker", data)
}

/// The posting is gone, or the site wants a sign-in or refuses us. A gone posting is normal: the job is closed without
/// a message. A sign-in wall waits for the owner, a refusal for the next day: no defence is bypassed (CLAUDE.md).
pub(crate) fn gone_or_login(
    conn: &Connection,
    clock: &dyn Clock,
    notifier: &dyn Notifier,
    app_id: &str,
    job: &Job,
    r: &Report,
    from: &str,
) -> Result<()> {
    if r.gone {
        let why = json!({"gone": head(r.why(), 200)});
        step(conn, clock, app_id, [from, "withdrawn"], "worker", &why)?;
        if job.state != "closed" {
            transition(
                conn,
                clock,
                Entity::Job,
                &job.id,
                "closed",
                None,
                "worker",
                Some(&why),
            )?;
        }
        return Ok(());
    }
    if r.blocked {
        return refused(conn, clock, notifier, app_id, job, r, from);
    }
    // The page that asks for the sign-in is not always the job's site: the worker's message names it.
    static WALL: Rx = Rx::new(|| rx_case(r"sign in needed on ([\w.-]+)"));
    let wall = WALL.first_groups(r.why()).next().map(str::to_owned);
    let host = wall.or_else(|| job.host()).unwrap_or_else(|| "сайт".into());
    let mut data = app_data::load(conn, app_id)?;
    data.set_login_retries(data.login_retries() + 1);
    if data.login_retries() > LOGIN_RETRIES {
        app_data::save(conn, app_id, &data)?;
        let why = json!({"error": "sign in needed"});
        return step(conn, clock, app_id, [from, "apply_failed"], "worker", &why);
    }
    data.set_deferred_until(Some(&in_minutes(clock, LOGIN_RETRY_H * 60)));
    app_data::save(conn, app_id, &data)?;
    let why = json!({"deferred": ["sign in needed"], "login": host});
    back_to_ready(conn, clock, app_id, from, "sign in needed", &why)?;
    if due(conn, clock, &format!("login.noted.{host}"), SITE_NOTE_H)? {
        let text = format!(
            "🔑 Нужно войти на {host} в браузере воркера (на ноутбуке), иначе не подать.\n\
             Заявки туда повторю сами каждые {LOGIN_RETRY_H} ч. Пример: {}",
            job.heading()
        );
        send(notifier, &text, r.shot(), &Buttons::new());
    }
    Ok(())
}

fn refused(
    conn: &Connection,
    clock: &dyn Clock,
    notifier: &dyn Notifier,
    app_id: &str,
    job: &Job,
    r: &Report,
    from: &str,
) -> Result<()> {
    let (host, hits) = match job.host() {
        Some(host) => {
            let hits = note_refusal(conn, clock, &host)?;
            (host, hits)
        }
        None => ("сайт".to_owned(), 0),
    };
    let mut data = app_data::load(conn, app_id)?;
    data.set_deferred_until(Some(&in_minutes(clock, 24 * 60)));
    app_data::save(conn, app_id, &data)?;
    let why = json!({"deferred": ["blocked"], "error": head(r.why(), 200)});
    back_to_ready(conn, clock, app_id, from, "blocked", &why)?;
    if due(conn, clock, &format!("blocked.noted.{host}"), SITE_NOTE_H)? {
        let text = format!(
            "⛔ {host} отказывает в подаче ({}). Обходить не буду: эта заявка подождёт сутки; \
             после {BLOCK_HOST_AFTER} отказов за сутки жду по всему сайту.",
            head(r.why(), 120)
        );
        send(notifier, &text, r.shot(), &Buttons::new());
    }
    if hits == BLOCK_HOST_AFTER {
        let data = json!({"host": host, "refusals": hits});
        log::warning(
            "apply",
            "a site refused several applications in a day: paused",
            data,
        );
    }
    Ok(())
}

/// The laptop could not run the task (its browser did not start, or it died three times on it): the application goes
/// back for a later attempt. The owner hears of it once in six hours, not once per application.
pub fn worker_broken(
    conn: &Connection,
    clock: &dyn Clock,
    notifier: &dyn Notifier,
    app_id: &str,
    error: &str,
    from: &str,
) -> Result<()> {
    let mut data = app_data::load(conn, app_id)?;
    data.set_deferred_until(Some(&in_minutes(clock, INFRA_RETRY_MIN)));
    app_data::save(conn, app_id, &data)?;
    let why = json!({"deferred": ["worker broken"], "error": head(error, 200)});
    back_to_ready(conn, clock, app_id, from, "worker broken", &why)?;
    if !due(conn, clock, "worker.broken_noted", INFRA_NOTE_H)? {
        return Ok(());
    }
    let text = if error.contains("closed during the task") {
        // the worker's words for a lost browser: not a broken install
        format!(
            "🛠 Браузер воркера закрылся посреди задачи (ноутбук уходил в сон или закрыли окно): \
             заявки подождут {INFRA_RETRY_MIN} минут и повторятся сами."
        )
    } else {
        format!(
            "🛠 Воркер на ноутбуке не может работать, заявки ждут и будут повторены сами.\n{}\n\
             Обычно лечится: uv sync --group worker --group userbot",
            head(error, 300)
        )
    };
    notifier.send(&text, false);
    Ok(())
}

// --- an unknown outcome ----------------------------------------------------------------------------------------

/// `policy.interrupted_submits: retry` fills and submits an unknown one once more. A letter is never sent twice.
pub(crate) fn retry_unknown(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    app_id: &str,
    why: &str,
) -> Result<bool> {
    if cfg.policy.interrupted_submits != Interrupted::Retry {
        return Ok(false);
    }
    let mut data = app_data::load(conn, app_id)?;
    if data.platform() == Some(PLATFORM) || data.unknown_retries() >= 1 {
        return Ok(false);
    }
    data.set_unknown_retries(data.unknown_retries() + 1);
    data.clear(&["form", "decision", "changed_refills"]);
    app_data::save(conn, app_id, &data)?;
    side_effects(conn, clock).resolve(&side_effect_key(conn, app_id)?, "reset", "apply")?;
    let failed = ["submit_unknown", "apply_failed"];
    step(conn, clock, app_id, failed, "apply", &json!({"retry": why}))?;
    let refill = ["apply_failed", "filling"];
    step(conn, clock, app_id, refill, "apply", &Value::Null)?;
    let job = Job::of(conn, app_id)?;
    let payload = json!({"app_id": app_id, "platform": platform(&data, &job), "url": job.form_url()});
    let key = format!("fill:{app_id}:unknown-retry");
    enqueue(&queue(conn, clock, cfg), FILL, &payload, &key, 2)?;
    Ok(true)
}

fn platform<'a>(data: &'a app_data::AppData, job: &Job) -> Option<&'a str> {
    data.platform()
        .filter(|p| !p.is_empty())
        .or_else(|| job.platform())
}

fn queue<'a>(conn: &'a Connection, clock: &'a dyn Clock, cfg: &'a Config) -> Queue<'a> {
    Queue {
        conn,
        clock,
        cfg: &cfg.settings.queue,
    }
}

/// The lease of a submit ran out with no result, so the click may have happened. Tried once more when the owner chose
/// so, otherwise left to him.
pub fn submit_lost(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    notifier: &dyn Notifier,
    app_id: &str,
) -> Result<()> {
    const WHY: &str = "worker lease expired during submit";
    let key = side_effect_key(conn, app_id)?;
    let se = side_effects(conn, clock);
    if se.status(&key)?.as_deref() == Some("planned") {
        se.mark(&key, "unknown")?; // never over a known outcome
    }
    let sql = "SELECT state FROM applications WHERE id = ?";
    let state: String = conn.query_row(sql, [app_id], |r| r.get(0))?;
    if state == "submitting" {
        let to = ["submitting", "submit_unknown"];
        step(conn, clock, app_id, to, "apply", &json!({"error": WHY}))?;
    }
    let state: String = conn.query_row(sql, [app_id], |r| r.get(0))?;
    if state != "submit_unknown" {
        return Ok(()); // its result had arrived after all
    }
    // A retry frees the key, so only an unknown outcome is retried: a known one means it was (or was not) sent.
    if se.status(&key)?.as_deref() == Some("unknown") && retry_unknown(conn, clock, cfg, app_id, WHY)? {
        return Ok(());
    }
    let job = Job::of(conn, app_id)?;
    let text = format!(
        "❓ Воркер пропал во время отправки: {}\n{}\n\
         Клик мог произойти. Проверь на сайте: jobpipe effects resolve {key} done|failed",
        job.heading(),
        job.url
    );
    notifier.send(&text, false);
    Ok(())
}

// --- another try -----------------------------------------------------------------------------------------------

/// The data of the latest failure of an application, as stored.
pub(crate) fn last_failure(conn: &Connection, app_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT data_json FROM events WHERE entity = 'application' AND entity_id = ? \
             AND to_state = 'apply_failed' ORDER BY id DESC LIMIT 1",
            [app_id],
            |r| r.get(0),
        )
        .optional()?)
}

fn app_ids(conn: &Connection, state: &str) -> Result<Vec<String>> {
    let mut q = conn.prepare("SELECT id FROM applications WHERE state = ?")?;
    let ids = q.query_map([state], |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// Once a day from 06:00 of the owner's time every failed application goes back to be filled: a fix of the night or a
/// site that is up again reaches it. Only one that never went out: a submit that is done or unknown stays with the
/// owner. After three tries the owner sends it himself or drops it.
pub fn requeue_failed(conn: &Connection, clock: &dyn Clock, cfg: &Config, force: bool) -> Result<usize> {
    let now = local(clock.now(), &cfg.settings.timezone)?;
    let today = now.date().to_string();
    let early = now.hour() < REQUEUE_HOUR || get_flag(conn, REQUEUE_FLAG)?.as_deref() == Some(&today);
    if early && !force {
        return Ok(0);
    }
    set_flag(conn, clock, REQUEUE_FLAG, &today, "apply")?;
    let se = side_effects(conn, clock);
    let queue = queue(conn, clock, cfg);
    let mut n = 0;
    for app_id in app_ids(conn, "apply_failed")? {
        let app_id = app_id.as_str();
        let key = side_effect_key(conn, app_id)?;
        let status = se.status(&key)?;
        if matches!(status.as_deref(), Some("done" | "unknown")) {
            continue;
        }
        const LIMIT: &str = "company application limit";
        if last_failure(conn, app_id)?.is_some_and(|d| d.contains(LIMIT)) {
            // another try would be refused again
            let to = ["apply_failed", "withdrawn"];
            step(conn, clock, app_id, to, "apply", &json!({"reason": LIMIT}))?;
            continue;
        }
        let mut data = app_data::load(conn, app_id)?;
        if data.owner_manual() {
            continue; // already in /pending
        }
        if data.requeues() >= MAX_TRIES - 1 {
            data.set_owner_manual(true);
            app_data::save(conn, app_id, &data)?;
            continue;
        }
        if status.is_some() {
            se.resolve(&key, "reset", "apply")?;
        }
        data.set_requeues(data.requeues() + 1);
        data.clear(&["form", "decision", "changed_refills"]);
        app_data::save(conn, app_id, &data)?;
        let job = Job::of(conn, app_id)?;
        let to = ["apply_failed", "filling"];
        step(conn, clock, app_id, to, "apply", &json!({"requeue": today}))?;
        let payload = json!({
            "app_id": app_id,
            "platform": platform(&data, &job),
            "url": job.form_url(),
            "title": job.title,
        });
        // the count is in the key: a second requeue in a day must not get the finished task of the first one back
        let key = format!("fill:{app_id}:requeue-{today}-{}", data.requeues());
        enqueue(&queue, FILL, &payload, &key, 2)?;
        n += 1;
    }
    Ok(n)
}

/// An application in `filling` with no fill task waiting or running will never be filled: back to `ready`, and the next
/// [`crate::apply::schedule`] fills it under a new key.
pub fn heal_lost_fills(conn: &Connection, clock: &dyn Clock) -> Result<usize> {
    let mut q = conn.prepare(
        "SELECT a.id FROM applications a WHERE a.state = 'filling' AND a.updated_at < ? AND NOT EXISTS (\
         SELECT 1 FROM tasks t WHERE t.type = ? AND t.status IN ('pending', 'running') \
         AND json_extract(t.payload_json, '$.app_id') = a.id)",
    )?;
    let lost = q
        .query_map([in_minutes(clock, -LOST_MIN).as_str(), FILL], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    for app_id in &lost {
        let why = json!({"deferred": ["fill task lost"]});
        step(conn, clock, app_id, ["filling", "ready"], "apply", &why)?;
    }
    Ok(lost.len())
}

/// An application in `submitting` for half an hour with no submit task waiting or running is a ghost. The task of this
/// attempt tells which: when there is none, or it finished before the application entered `submitting`, the worker
/// never got this attempt and nothing went out. When it finished after that, the click may have happened and the
/// result was lost: [`submit_lost`].
pub fn heal_lost_submits(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    notifier: &dyn Notifier,
) -> Result<usize> {
    let cutoff = in_minutes(clock, -LOST_MIN);
    let mut q = conn.prepare(
        "SELECT a.id, (SELECT max(e.ts) FROM events e WHERE e.entity = 'application' AND e.entity_id = a.id \
         AND e.to_state = 'submitting') FROM applications a WHERE a.state = 'submitting' AND NOT EXISTS (\
         SELECT 1 FROM tasks t WHERE t.type IN (?, ?) AND t.status IN ('pending', 'running') \
         AND json_extract(t.payload_json, '$.app_id') = a.id)",
    )?;
    let ghosts = q
        .query_map([SUBMIT, EMAIL], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, Option<String>)>>>()?;
    let mut n = 0;
    for (app_id, since) in &ghosts {
        let Some(since) = since.as_ref().filter(|s| **s < cutoff) else {
            continue;
        };
        let task = format!(
            "submit:{app_id}:{}",
            app_data::load(conn, app_id)?.submit_attempt()
        );
        let sql = "SELECT updated_at FROM tasks WHERE idempotency_key = ?";
        let ended: Option<String> = conn.query_row(sql, params![task], |r| r.get(0)).optional()?;
        if ended.is_some_and(|t| t >= *since) {
            submit_lost(conn, clock, cfg, notifier, app_id)?;
        } else {
            forget_reservation(&side_effects(conn, clock), &side_effect_key(conn, app_id)?)?;
            let why = "the submit task was never created for this attempt: nothing went out";
            let to = ["submitting", "apply_failed"];
            step(conn, clock, app_id, to, "apply", &json!({"error": why}))?;
        }
        n += 1;
    }
    Ok(n)
}
