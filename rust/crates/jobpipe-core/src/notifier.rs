//! Messages to the owner (`adapters/notifier/telegram.py`, `services/mute.py`; ADR 0013, 0037).

use std::cell::RefCell;
use std::path::PathBuf;
use std::time::Duration;

use jiff::{Timestamp, tz::TimeZone};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::clock::{Clock, iso, parse_iso};
use crate::control::get_flag;
use crate::db::{self, tx};
use crate::http::{Request, Transport};
use crate::pystr::{head, strip};
use crate::{Result, log};

/// Rows of (label, callback data).
pub type Buttons = Vec<Vec<(String, String)>>;

pub trait Notifier {
    /// True when the message was delivered, or held by the mute mode.
    fn send(&self, text: &str, silent: bool) -> bool {
        self.send_card(text, silent, &Buttons::new())
    }

    /// The same with buttons under the message.
    fn send_card(&self, text: &str, silent: bool, buttons: &Buttons) -> bool;
}

pub fn keyboard(buttons: &Buttons) -> Value {
    let row = |r: &Vec<(String, String)>| -> Value {
        r.iter()
            .map(|(text, data)| json!({"text": text, "callback_data": data}))
            .collect()
    };
    json!({"inline_keyboard": buttons.iter().map(row).collect::<Value>()})
}

const MAX_LEN: usize = 4000; // Telegram's limit is 4096 characters

pub struct Telegram<'a> {
    pub transport: &'a dyn Transport,
    pub token: String,
    pub chat_id: i64,
    pub sleep: fn(Duration),
}

impl Notifier for Telegram<'_> {
    fn send_card(&self, text: &str, silent: bool, buttons: &Buttons) -> bool {
        let mut text = text.to_owned();
        if text.chars().count() > MAX_LEN {
            text = format!("{}\n…(обрезано)", head(&text, MAX_LEN - 20));
        }
        let url = format!("https://api.telegram.org/bot{}/sendMessage", self.token); // never logged
        let mut body = json!({"chat_id": self.chat_id, "text": text, "disable_web_page_preview": true,
                              "disable_notification": silent});
        if !buttons.is_empty() {
            body["reply_markup"] = keyboard(buttons);
        }
        let request = Request {
            url: &url,
            body: Some(&body),
            headers: &[],
            timeout: Duration::from_secs(15),
            follow_redirects: false,
        };
        let mut error = String::new();
        for attempt in 0..3u32 {
            let mut wait = 2.0 * f64::from(attempt + 1);
            match self.transport.send(&request) {
                Err(e) => error = e,
                Ok(r) if r.status == 200 => return true,
                Ok(mut r) => {
                    error = format!("HTTP {}", r.status);
                    let answer: Value =
                        serde_json::from_str(&r.text(65_536).unwrap_or_default()).unwrap_or_default();
                    if r.status == 429 {
                        wait = answer["parameters"]["retry_after"].as_f64().unwrap_or(wait);
                    } else if r.status < 500 {
                        let why = head(answer["description"].as_str().unwrap_or(""), 200);
                        log::error(
                            "notifier",
                            "telegram send failed",
                            json!({"error": format!("{error}: {why}")}),
                        );
                        return false;
                    }
                }
            }
            if attempt < 2 {
                (self.sleep)(Duration::from_secs_f64(wait.clamp(0.0, 30.0)));
            }
        }
        log::error("notifier", "telegram send failed", json!({"error": error}));
        false
    }
}

/// When Telegram is not configured: the message goes to the log.
pub struct LogOnly;

impl Notifier for LogOnly {
    fn send_card(&self, text: &str, _: bool, _: &Buttons) -> bool {
        log::warning(
            "notifier",
            "notification (telegram not configured)",
            json!({"text": head(text, 500)}),
        );
        false
    }
}

const KEEP: i64 = 200;
const DIGEST_LINES: usize = 15;

/// The owner's notifier with the mute mode: a message is held while the quiet lasts, and what was held goes out as one
/// digest when it has ended. If the database cannot be read the message is sent: never lose one to a failed check.
pub struct Quiet<'a, N> {
    pub inner: N,
    pub db_path: PathBuf,
    pub clock: &'a dyn Clock,
    pub timezone: String,
}

impl<N: Notifier> Notifier for Quiet<'_, N> {
    fn send_card(&self, text: &str, silent: bool, buttons: &Buttons) -> bool {
        let held = db::open(&self.db_path).and_then(|conn| {
            if is_muted(&conn, self.clock)? {
                hold(&conn, self.clock, text, !buttons.is_empty())?;
                return Ok(true);
            }
            release(&conn, self.clock, &self.inner, &self.timezone)?;
            Ok(false)
        });
        match held {
            Ok(true) => return true,
            Ok(false) => {}
            Err(e) => {
                let data = json!({"error": e.to_string()});
                log::error(
                    "notifier",
                    "mute state could not be read: the message is sent",
                    data,
                );
            }
        }
        self.inner.send_card(text, silent, buttons)
    }
}

pub fn is_muted(conn: &Connection, clock: &dyn Clock) -> Result<bool> {
    let until = get_flag(conn, "mute.until")?.and_then(|v| parse_iso(&v).ok());
    Ok(until.is_some_and(|end| end > clock.now()))
}

fn hold(conn: &Connection, clock: &dyn Clock, text: &str, buttons: bool) -> Result<()> {
    tx(conn, |c| {
        c.execute(
            "INSERT INTO held_messages(created_at, text, buttons) VALUES (?, ?, ?) \
             ON CONFLICT(text) DO UPDATE SET n = n + 1, buttons = max(buttons, excluded.buttons)",
            params![iso(clock.now()), text, buttons],
        )?;
        c.execute(
            "DELETE FROM held_messages WHERE id <= (SELECT max(id) FROM held_messages) - ?",
            [KEEP],
        )?;
        Ok(())
    })
}

struct Held {
    at: String,
    text: String,
    buttons: i64,
    n: i64,
}

fn release(conn: &Connection, clock: &dyn Clock, notifier: &dyn Notifier, tz: &str) -> Result<()> {
    let waiting: i64 = conn.query_row("SELECT COUNT(*) FROM held_messages", [], |r| r.get(0))?;
    if waiting == 0 {
        return Ok(()); // the usual case: one read, no write lock
    }
    // taken out in one step, so two processes never send the same digest
    let mut rows = tx(conn, |c| {
        let mut q = c.prepare("DELETE FROM held_messages RETURNING created_at, text, buttons, n")?;
        let rows = q.query_map([], |r| {
            Ok(Held {
                at: r.get(0)?,
                text: r.get(1)?,
                buttons: r.get(2)?,
                n: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    rows.sort_by(|a, b| a.at.cmp(&b.at));
    if rows.is_empty() || notifier.send(&digest(&rows, tz, clock.now()), false) {
        return Ok(());
    }
    tx(conn, |c| {
        for r in &rows {
            c.execute(
                "INSERT INTO held_messages(created_at, text, buttons, n) VALUES (?, ?, ?, ?) \
                 ON CONFLICT(text) DO UPDATE SET n = n + excluded.n",
                params![r.at, r.text, r.buttons, r.n],
            )?;
        }
        Ok(())
    })
}

fn digest(rows: &[Held], tz: &str, now: Timestamp) -> String {
    let zone = TimeZone::get(tz).unwrap_or(TimeZone::UTC);
    let hm = |s: &str| {
        parse_iso(s)
            .unwrap_or(now)
            .to_zoned_datetime(zone.clone())
            .strftime("%H:%M")
            .to_string()
    };
    let total: i64 = rows.iter().map(|r| r.n).sum();
    let (first, last) = (hm(&rows[0].at), hm(&rows[rows.len() - 1].at));
    let mut lines = vec![format!("🔔 Пока была тишина ({first}–{last}): сообщений {total}")];
    for r in rows.iter().take(DIGEST_LINES) {
        let line = strip(&r.text).lines().next().unwrap_or("");
        let line = if line.chars().count() <= 110 {
            line.to_owned()
        } else {
            format!("{}…", head(line, 107))
        };
        let mark = if r.buttons != 0 { "• 🔘 " } else { "• " };
        let times = if r.n > 1 {
            format!(" (×{})", r.n)
        } else {
            String::new()
        };
        lines.push(format!("{mark}{line}{times}"));
    }
    if rows.len() > DIGEST_LINES {
        lines.push(format!("… и ещё {}", rows.len() - DIGEST_LINES));
    }
    lines.push("Что ждёт тебя: /pending · /questions · /todo · /inbox (🔘 — карточка, кнопки там же)".into());
    lines.join("\n")
}

/// Keeps what was sent, for tests.
#[derive(Default)]
pub struct Recording {
    pub messages: RefCell<Vec<String>>,
    pub buttons: RefCell<Vec<Buttons>>,
}

impl Notifier for Recording {
    fn send_card(&self, text: &str, _: bool, buttons: &Buttons) -> bool {
        self.messages.borrow_mut().push(text.to_owned());
        self.buttons.borrow_mut().push(buttons.clone());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FakeClock;
    use crate::control::set_flag;
    use crate::http::FakeTransport;

    fn telegram(t: &FakeTransport) -> Telegram<'_> {
        Telegram {
            transport: t,
            token: "T".into(),
            chat_id: 1,
            sleep: |_| {},
        }
    }

    #[test]
    fn telegram_retries_only_what_may_pass() {
        let ok = FakeTransport::default().on("sendMessage", 200, "", b"{}");
        assert!(telegram(&ok).send("hi", false));
        for (status, tries) in [(400, 1), (429, 3), (502, 3)] {
            let t = FakeTransport::default().on("sendMessage", status, "", b"{}");
            assert!(!telegram(&t).send("hi", false));
            assert_eq!(t.seen.borrow().len(), tries, "HTTP {status}");
        }
    }

    #[test]
    fn a_message_is_held_in_the_quiet_and_comes_in_one_digest() {
        let path = std::env::temp_dir().join(format!("jobpipe-mute-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let conn = Connection::open(&path).unwrap();
        db::testing::migrate(&conn).unwrap();
        let clock = FakeClock::new("2026-11-26T06:00:00Z");
        set_flag(
            &conn,
            &clock,
            "mute.until",
            "2026-11-26T07:00:00.000000Z",
            "owner",
        )
        .unwrap();
        let q = Quiet {
            inner: Recording::default(),
            db_path: path.clone(),
            clock: &clock,
            timezone: "Asia/Almaty".into(),
        };
        assert!(q.send("one\nmore", false) && q.send("one\nmore", false));
        assert!(q.inner.messages.borrow().is_empty());
        clock.advance(3601);
        assert!(q.send("two", false));
        let sent = q.inner.messages.borrow().clone();
        assert_eq!(sent.len(), 2);
        assert!(
            sent[0].starts_with("🔔 Пока была тишина (11:00–11:00): сообщений 2\n• one (×2)\n"),
            "{}",
            sent[0]
        );
        assert_eq!(sent[1], "two");
        drop(conn);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }
}
