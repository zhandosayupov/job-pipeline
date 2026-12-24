//! The owner's hh account in the worker's browser (`services/collect.py`): raising the resumes in the search, and what the
//! owner hears when hh asks for a captcha or has signed the worker out (ADR 0034, 0039, 0041, 0045, 0048).

use jiff::{SignedDuration, Timestamp};
use jobpipe_core::clock::{Clock, iso, parse_iso};
use jobpipe_core::config::Config;
use jobpipe_core::control::{self, SideEffects, get_flag, set_flag};
use jobpipe_core::notifier::Notifier;
use jobpipe_core::queue::{NewTask, enqueue};
use jobpipe_core::{Error, Result};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use crate::source::{py_str, truthy};

/// «Поднять в поиске» on the owner's resumes.
pub const RAISE: &str = "hh.raise";
/// Read new employer messages.
pub const CHATS: &str = "hh.chats";
/// Search pages to read; not only hh's.
pub const WEB_SCAN: &str = "scan.web";

/// No look before this time.
const RAISE_HOLD: &str = "hh.raise.hold_until";
/// When the owner last heard that hh signed the worker out.
const LOGIN_NOTED: &str = "login.noted.hh.kz";
/// "1": the owner heard about this captcha episode.
const RAISE_NOTED: &str = "hh.raise.check_noted";
const HOLD_HOURS: i64 = 4;
/// hh frees a resume this long after its raise, with a minute of margin.
const RAISE_EVERY: SignedDuration = SignedDuration::from_mins(4 * 60 + 1);
/// Between two looks.
const RAISE_GAP: SignedDuration = SignedDuration::from_mins(25);
const HOUR: SignedDuration = SignedDuration::from_hours(1);
const ACTOR: &str = "worker";

/// Queues a look at the resumes about every half hour: a page load when nothing is free, a click on each resume that is.
/// hh counts four hours per resume from its own last raise. One look waits for the worker at a time, so a laptop that
/// sleeps does not collect a queue of them. Called by `run apply`; true when one was queued.
pub fn queue_raise(conn: &Connection, clock: &dyn Clock, cfg: &Config) -> Result<bool> {
    let Some(source) = cfg.sources.sources.get("hh").filter(|s| s.enabled) else {
        return Ok(false);
    };
    if source.params.get("raise_resumes").is_some_and(|v| !truthy(v)) || control::is_paused(conn)? {
        return Ok(false);
    }
    let now = clock.now();
    if get_flag(conn, RAISE_HOLD)?.unwrap_or_default() > iso(now) {
        return Ok(false); // hh asked for a captcha: raising waits
    }
    let waiting = "SELECT 1 FROM tasks WHERE type = ? AND status IN ('pending', 'running') LIMIT 1";
    if conn.query_row(waiting, [RAISE], |_| Ok(())).optional()?.is_some() {
        return Ok(false);
    }
    let sql = "SELECT COALESCE(MAX(created_at), '') FROM tasks WHERE type = ?";
    let last: String = conn.query_row(sql, [RAISE], |r| r.get(0))?;
    if last > iso(now - RAISE_GAP) && !is_due(conn, now, &last)? {
        return Ok(false);
    }
    // an external action: its key is reserved before the task exists
    let key = format!("hh.raise:{}", now.strftime("%Y-%m-%dT%H:%M"));
    if !(SideEffects {
        conn,
        clock,
        run_id: None,
    })
    .plan(&key, "hh_raise", &json!({"at": key}))?
    {
        return Ok(false);
    }
    let task = NewTask {
        kind: RAISE,
        payload: &json!({"platform": "hh", "key": key}),
        key: Some(&key),
        delay_s: 0.0,
        max_attempts: 1,
    };
    enqueue(conn, clock, &task)?;
    Ok(true)
}

/// True when hh has freed a resume and no look was queued since; without this the next look could come half an hour late.
fn is_due(conn: &Connection, now: Timestamp, last: &str) -> Result<bool> {
    let sql = "SELECT ts, COALESCE(data_json, '{}') FROM events WHERE entity = 'hh' AND entity_id = 'resumes' \
               AND kind = 'raised' AND ts > ?";
    let mut q = conn.prepare(sql)?;
    let rows = q.query_map([iso(now - RAISE_EVERY - HOUR)], |r| Ok((r.get(0)?, r.get(1)?)))?;
    for row in rows {
        let (ts, data): (String, String) = row?;
        let data: Value = serde_json::from_str(&data).map_err(|e| Error::Invalid(format!("event: {e}")))?;
        let free = iso(parse_iso(&ts)? + RAISE_EVERY);
        if truthy(&data["raised"]) && last < free.as_str() && free <= iso(now) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// hh asked for a captcha after a click on «Поднять в поиске». Nothing is bypassed: raising waits, and the owner hears it
/// once per episode. `raised`: how many it raised before that.
pub fn hold_raise(
    conn: &Connection,
    clock: &dyn Clock,
    notifier: &dyn Notifier,
    raised: &Value,
) -> Result<()> {
    let until = iso(clock.now() + HOUR * HOLD_HOURS as i32);
    set_flag(conn, clock, RAISE_HOLD, &until, ACTOR)?;
    if get_flag(conn, RAISE_NOTED)?.as_deref() == Some("1") {
        return Ok(());
    }
    set_flag(conn, clock, RAISE_NOTED, "1", ACTOR)?;
    let done = if truthy(raised) {
        format!(" До проверки поднято: {}.", py_str(raised))
    } else {
        String::new()
    };
    notifier.send(
        &format!(
            "🧩 hh просит подтвердить, что ты не робот, когда воркер жмёт «Поднять в поиске».{done} Ничего не обхожу: \
             подъём на паузе на {HOLD_HOURS} ч. Резюме можно поднять руками (hh.kz → «Мои резюме»); hh там же \
             предлагает своего бота-подъёмщика: кнопка «Пусть поднимает бот» после ручного подъёма."
        ),
        false,
    );
    Ok(())
}

/// A look raised something: hh lets the worker through again, and the next captcha is news again.
pub fn end_raise_episode(conn: &Connection, clock: &dyn Clock) -> Result<()> {
    if get_flag(conn, RAISE_NOTED)?.as_deref() == Some("1") {
        set_flag(conn, clock, RAISE_NOTED, "", ACTOR)?;
    }
    Ok(())
}

/// `error` is what the worker met on an hh page. Signed out: nothing works there until the owner signs in, so they hear
/// it, once a day while it lasts. An empty error means the page was really read, which clears the mark.
pub fn note_login(conn: &Connection, clock: &dyn Clock, notifier: &dyn Notifier, error: &str) -> Result<()> {
    let last = get_flag(conn, LOGIN_NOTED)?.unwrap_or_default();
    if error.is_empty() {
        if !last.is_empty() {
            set_flag(conn, clock, LOGIN_NOTED, "", ACTOR)?;
        }
        return Ok(());
    }
    let recent = !last.is_empty() && last >= iso(clock.now() - HOUR * 24);
    if !error.starts_with("sign in to hh needed") || recent {
        return Ok(());
    }
    let told = notifier.send(
        "🔑 hh вышел из аккаунта в браузере воркера: резюме не поднимаются, чаты не читаются, отклики не уходят.\n\
         Войди на ноутбуке, PowerShell в папке проекта, по очереди:\n\
         Disable-ScheduledTask jobpipe-worker; Stop-ScheduledTask jobpipe-worker\n\
         .venv\\Scripts\\jobpipe worker --login hh --login-url https://hh.kz/account/login\n\
         Enable-ScheduledTask jobpipe-worker; Start-ScheduledTask jobpipe-worker",
        false,
    );
    if told {
        set_flag(conn, clock, LOGIN_NOTED, &iso(clock.now()), ACTOR)?;
    }
    Ok(())
}
