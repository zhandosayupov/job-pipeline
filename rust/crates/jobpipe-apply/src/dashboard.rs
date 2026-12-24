//! The pinned dashboard (`services/dashboard.py`): one Telegram message, edited in place after every run and every tap.
//! Its id lives in the control table; only a deleted message is replaced by a new pinned one.

use std::collections::HashMap;

use jobpipe_collect::source::{py_str, truthy};
use jobpipe_core::clock::{Clock, iso, local};
use jobpipe_core::config::Config;
use jobpipe_core::control::{get_flag, is_dry_run, is_paused, put};
use jobpipe_core::notifier::{Buttons, Edited, Notifier, mute};
use jobpipe_core::pyjson::dumps_ascii;
use jobpipe_core::{Error, Result};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cards::todo_rows;

const KEY_ID: &str = "dashboard.message_id";
const KEY_HASH: &str = "dashboard.hash";
const PLATFORMS: [&str; 4] = ["greenhouse", "lever", "ashby", "hh"];

/// `text` when there is something to show for `n`, else nothing.
fn when(n: i64, text: impl Into<String>) -> String {
    if n == 0 { String::new() } else { text.into() }
}

pub fn build(conn: &Connection, cfg: &Config, clock: &dyn Clock) -> Result<(String, Buttons)> {
    let tz = &cfg.settings.timezone;
    let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0));
    let todo = todo_rows(conn, clock, cfg, false)?.len();
    let protected = todo_rows(conn, clock, cfg, true)?.len() as i64;
    let apps: HashMap<String, i64> = conn
        .prepare("SELECT state, count(*) FROM applications GROUP BY state")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let of = |states: &[&str]| -> i64 { states.iter().filter_map(|s| apps.get(*s)).sum() };
    let replies = count("SELECT count(*) FROM conversations WHERE state = 'draft_ready'")?;
    let questions = count("SELECT count(*) FROM questions WHERE state = 'open'")?;
    let waiting = of(&["awaiting_approval", "submit_unknown"])
        + count(
            "SELECT COUNT(*) FROM applications WHERE state = 'apply_failed' \
             AND json_extract(data_json, '$.owner_manual')",
        )?;
    let today = &iso(clock.now())[..10]; // the UTC day
    let sent_today: i64 = conn.query_row(
        "SELECT count(*) FROM events WHERE entity = 'application' AND kind = 'transition' \
         AND to_state = 'applied' AND ts >= ?",
        [today],
        |r| r.get(0),
    )?;

    let mut lines = vec![format!(
        "📌 jobpipe · {}",
        local(clock.now(), tz)?.strftime("%d.%m %H:%M")
    )];
    if is_paused(conn)? {
        lines.push("⏸ ПАУЗА: внешние действия остановлены (/resume)".into());
    }
    lines.extend(mute::status_line(conn, clock, tz)?);
    let more = when(protected, format!(" · 🛡 protected: {protected} ← /protected"));
    lines.extend([
        String::new(),
        format!("🗂 Вакансии ждут решения: {todo}{more}"),
        format!(
            "❓ Вопросы из форм ждут ответа: {questions}{}",
            when(questions, "  ← /questions")
        ),
        format!(
            "📨 Ждут тебя по заявкам: {waiting}{}",
            when(waiting, "  ← /pending")
        ),
        format!(
            "✍️ Ответы рекрутерам на проверку: {replies}{}",
            when(replies, "  ← /inbox")
        ),
        String::new(),
        format!(
            "Заявки: в подготовке {} · готовы {} · у воркера {} · отправлено {} (сегодня {sent_today})",
            of(&["draft", "tailoring"]),
            of(&["ready"]),
            of(&["filling", "submitting"]),
            of(&[
                "applied",
                "replied",
                "screening",
                "interview",
                "offer",
                "rejected",
                "ghosted"
            ]),
        ),
    ]);
    let (interviews, offers) = (of(&["interview"]), of(&["offer"]));
    if interviews + offers > 0 {
        lines.push(format!("🎯 Интервью {interviews} · офферы {offers}"));
    }
    let worker: Option<(String, String)> = conn
        .query_row(
            "SELECT last_seen, info_json FROM workers ORDER BY last_seen DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((seen, info)) = worker {
        let info: Value = serde_json::from_str(&info).unwrap_or_default();
        let doing = [&info["why"], &info["state"]].into_iter().find(|v| truthy(v));
        let doing = doing.map_or_else(|| "на связи".into(), py_str);
        let at = seen.get(11..16).unwrap_or("");
        lines.push(format!("💻 Воркер: {doing} (сигнал {at} UTC)"));
    }
    let mut dry = Vec::new();
    for p in PLATFORMS {
        if is_dry_run(conn, p)? {
            dry.push(p);
        }
    }
    let dry = if dry.is_empty() {
        "выключен везде".into()
    } else {
        dry.join(", ")
    };
    lines.push(format!("🧪 Dry run (без отправки): {dry}"));

    let row = |label: String, data: &str| vec![(label, data.to_owned())];
    let mut buttons = Buttons::new();
    if todo > 0 {
        buttons.push(row(format!("🗂 Разобрать ({todo})"), "t:next:0"));
    }
    if waiting > 0 {
        buttons.push(row(format!("📨 Заявки ({waiting})"), "p:next:0"));
    }
    if questions > 0 {
        buttons.push(row(format!("❓ Ответить на вопросы ({questions})"), "q:next:0"));
    }
    buttons.push(row("🔄 Обновить".into(), "d:refresh:0"));
    Ok((lines.join("\n"), buttons))
}

/// The first 16 hexadecimal digits of the SHA-256 of what is shown, without the clock line. The same as Python writes,
/// so that the two versions do not edit the message in turns.
fn digest(text: &str, buttons: &Buttons) -> String {
    let body = text.split_once('\n').map_or(text, |(_, body)| body);
    let hash = Sha256::digest(format!("{body}{}", dumps_ascii(buttons)));
    hash.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Edits the pinned dashboard. A new one is posted and pinned only when the old message is really gone, never on a
/// passing failure or for an unchanged text. False when the notifier cannot do it.
pub fn refresh(conn: &Connection, cfg: &Config, clock: &dyn Clock, notifier: &dyn Notifier) -> Result<bool> {
    if !notifier.can_edit() {
        return Ok(false);
    }
    let (text, buttons) = build(conn, cfg, clock)?;
    let digest = digest(&text, &buttons);
    let message = get_flag(conn, KEY_ID)?.filter(|m| !m.is_empty());
    if let Some(m) = &message {
        if get_flag(conn, KEY_HASH)?.as_deref() == Some(&*digest) {
            return Ok(true);
        }
        let id = m
            .parse()
            .map_err(|_| Error::Invalid(format!("{KEY_ID}: {m:?}")))?;
        match notifier.edit(id, &text, &buttons) {
            Edited::Later => return Ok(true), // the next refresh tries again
            Edited::Done => {
                put(conn, clock, KEY_HASH, &digest)?;
                return Ok(true);
            }
            // another process has just posted the new one
            Edited::Gone if get_flag(conn, KEY_ID)?.as_ref() != Some(m) => return Ok(true),
            Edited::Gone => {}
        }
    }
    let Some(new) = notifier.post(&text, true, &buttons) else {
        return Ok(false);
    };
    notifier.pin(new);
    put(conn, clock, KEY_ID, &new.to_string())?;
    put(conn, clock, KEY_HASH, &digest)?;
    Ok(true)
}
