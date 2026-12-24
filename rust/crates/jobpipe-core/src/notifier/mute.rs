//! Mute mode (`services/mute.py`, ADR 0037): while the owner's quiet lasts messages are held in the database. When it
//! ends they come as one digest, never as a burst of cards.

use std::path::PathBuf;
use std::sync::LazyLock;

use jiff::{SignedDuration, Timestamp, ToSpan, tz::TimeZone};
use rusqlite::{Connection, params};
use serde_json::json;

use super::{Buttons, Edited, Notifier};
use crate::clock::{Clock, iso, local, parse_iso};
use crate::control::{get_flag, set_flag};
use crate::db::{self, tx};
use crate::pystr::{PyRegex, head, splitlines, strip};
use crate::{Error, Result, log};

pub const MUTE_UNTIL: &str = "mute.until"; // empty or past: not muted
const DEFAULT: SignedDuration = SignedDuration::from_hours(2);
const LONGEST: SignedDuration = SignedDuration::from_hours(24); // the digest must come some day
const KEEP: i64 = 200;
const DIGEST_LINES: usize = 15;

/// When the quiet ends. None when it is not on, is over, or the flag cannot be read: never a quiet nobody can end.
pub fn until(conn: &Connection, clock: &dyn Clock) -> Result<Option<Timestamp>> {
    let end = get_flag(conn, MUTE_UNTIL)?.and_then(|v| parse_iso(&v).ok());
    Ok(end.filter(|end| *end > clock.now()))
}

pub fn is_muted(conn: &Connection, clock: &dyn Clock) -> Result<bool> {
    Ok(until(conn, clock)?.is_some())
}

/// The end of the quiet from `/mute <arg>`: nothing (2 h), `30m`, `1.5ч`, `1d`, `до 18:00`, `18:00` (the next time it
/// is that o'clock for the owner). At most 24 hours. [`Error::Invalid`] when it is not understood.
pub fn parse(arg: &str, now: Timestamp, tz: &str) -> Result<Timestamp> {
    static LENGTH: LazyLock<PyRegex> = LazyLock::new(|| {
        let p = concat!(
            r"^(\d+(?:[.,]\d+)?)\s*(m|mins?|minutes?|м|мин|минут[ауы]?|h|hrs?|hours?|ч|час|часа|часов|",
            r"d|days?|д|день|дня|дней)\.?$", // «1 месяц» is not a minute
        );
        PyRegex::new(p, true).expect("a valid pattern")
    });
    static TIME: LazyLock<PyRegex> = LazyLock::new(|| {
        PyRegex::new(r"^(?:until|till|до)?\s*(\d{1,2})[:.](\d{2})$", true).expect("a valid pattern")
    });
    let text = strip(arg);
    let refused = || Error::Invalid(text.to_owned());
    let groups = |rx: &PyRegex| {
        let found = rx.captures_iter(text).next()?;
        let part = |i: usize| found.get(i).copied().flatten().map_or("", |(a, b)| &text[a..b]);
        Some((part(1).to_owned(), part(2).to_lowercase()))
    };
    let end = if text.is_empty() {
        now + DEFAULT
    } else if let Some((amount, unit)) = groups(&LENGTH) {
        let amount: f64 = amount.replace(',', ".").parse().map_err(|_| refused())?;
        let minutes = match unit.chars().next() {
            Some('m' | 'м') => 1.0,
            Some('h' | 'ч') => 60.0,
            _ => 1440.0,
        };
        let micros = (amount * minutes * 60e6).round_ties_even();
        // capped before the conversion: "9999999999d" is a day too
        now + SignedDuration::from_micros(micros.min(LONGEST.as_micros() as f64) as i64)
    } else if let Some((hour, minute)) = groups(&TIME) {
        let (hour, minute) = (
            hour.parse().map_err(|_| refused())?,
            minute.parse().map_err(|_| refused())?,
        );
        let here = local(now, tz)?;
        let time = jiff::civil::Time::new(hour, minute, 0, 0).map_err(|_| refused())?;
        let mut target = here.date().to_datetime(time);
        if target <= here.datetime() {
            target = target.checked_add(1.day()).map_err(|_| refused())?;
        }
        let there = target.to_zoned_datetime(here.time_zone().clone());
        there.map_err(|_| refused())?.timestamp()
    } else {
        return Err(refused());
    };
    if end <= now {
        return Err(refused());
    }
    Ok(end.min(now + LONGEST))
}

/// A length of time as the owner says it: `45 мин`, `2 ч`, `1 ч 30 мин`.
pub fn span(length: SignedDuration) -> String {
    let minutes = (length.as_secs_f64() / 60.0).round_ties_even().max(1.0) as i64;
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} мин"),
        (h, 0) => format!("{h} ч"),
        (h, m) => format!("{h} ч {m} мин"),
    }
}

pub fn start(conn: &Connection, clock: &dyn Clock, end: Timestamp) -> Result<()> {
    set_flag(conn, clock, MUTE_UNTIL, &iso(end), "owner")
}

pub fn stop(conn: &Connection, clock: &dyn Clock) -> Result<()> {
    set_flag(conn, clock, MUTE_UNTIL, "", "owner")
}

/// Keeps one message back. The same text again (a retried alert) only raises its count.
pub fn hold(conn: &Connection, clock: &dyn Clock, text: &str, buttons: bool) -> Result<()> {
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

/// How many messages were held, repeats included.
pub fn held_count(conn: &Connection) -> Result<i64> {
    let sql = "SELECT COALESCE(sum(n), 0) FROM held_messages";
    Ok(conn.query_row(sql, [], |r| r.get(0))?)
}

struct Held {
    at: String,
    text: String,
    buttons: i64,
    n: i64,
}

/// When the quiet is over, the held messages go out as one digest. Returns how many they were. A digest that could not
/// be sent is put back.
pub fn release(conn: &Connection, clock: &dyn Clock, notifier: &dyn Notifier, tz: &str) -> Result<i64> {
    if is_muted(conn, clock)? || held_count(conn)? == 0 {
        return Ok(0); // the usual case: one read, no write lock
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
    if rows.is_empty() {
        return Ok(0);
    }
    if notifier.send(&digest(&rows, tz, clock.now()), false) {
        return Ok(rows.iter().map(|r| r.n).sum());
    }
    tx(conn, |c| {
        for r in &rows {
            c.execute(
                "INSERT INTO held_messages(created_at, text, buttons, n) VALUES (?, ?, ?, ?) \
                 ON CONFLICT(text) DO UPDATE SET n = n + excluded.n",
                params![r.at, r.text, r.buttons, r.n],
            )?;
        }
        Ok(0)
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
        let line = splitlines(strip(&r.text)).first().copied().unwrap_or("");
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

/// The line of the dashboard and /status. None when there is no quiet.
pub fn status_line(conn: &Connection, clock: &dyn Clock, tz: &str) -> Result<Option<String>> {
    let Some(end) = until(conn, clock)? else {
        return Ok(None);
    };
    let held = match held_count(conn)? {
        0 => String::new(),
        n => format!(", придержано сообщений: {n}"),
    };
    let end = local(end, tz)?.strftime("%H:%M");
    Ok(Some(format!("🔕 Тишина до {end}{held} (/unmute)")))
}

/// The owner's notifier with the mute mode: a message is held while the quiet lasts, and what was held goes out before
/// the next message once it has ended. If the database cannot be read the message is sent: never lose one to a failed
/// check. The pinned dashboard passes always: its edits are silent.
pub struct Quiet<'a, N> {
    pub inner: N,
    pub db_path: PathBuf,
    pub clock: &'a dyn Clock,
    pub timezone: String,
}

impl<N: Notifier> Quiet<'_, N> {
    /// True when the quiet is on; `keep` stores what must not be sent now. When it is off, the digest goes out first.
    fn held(&self, keep: impl FnOnce(&Connection) -> Result<()>) -> bool {
        let held = db::open(&self.db_path).and_then(|conn| {
            if is_muted(&conn, self.clock)? {
                return keep(&conn).map(|()| true);
            }
            release(&conn, self.clock, &self.inner, &self.timezone).map(|_| false)
        });
        held.unwrap_or_else(|e| {
            let data = json!({"error": e.to_string()});
            log::error(
                "notifier",
                "mute state could not be read: the message is sent",
                data,
            );
            false
        })
    }
}

impl<N: Notifier> Notifier for Quiet<'_, N> {
    fn send_card(&self, text: &str, silent: bool, buttons: &Buttons) -> bool {
        self.held(|conn| hold(conn, self.clock, text, !buttons.is_empty()))
            || self.inner.send_card(text, silent, buttons)
    }

    /// While the quiet lasts the file is left out: it belongs to a held message.
    fn send_file(&self, path: &str, caption: &str) -> bool {
        self.held(|_| Ok(())) || self.inner.send_file(path, caption)
    }

    fn can_edit(&self) -> bool {
        self.inner.can_edit()
    }

    fn post(&self, text: &str, silent: bool, buttons: &Buttons) -> Option<i64> {
        self.inner.post(text, silent, buttons)
    }

    fn edit(&self, message_id: i64, text: &str, buttons: &Buttons) -> Edited {
        self.inner.edit(message_id, text, buttons)
    }

    fn pin(&self, message_id: i64) -> bool {
        self.inner.pin(message_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FakeClock;
    use crate::db::testing::{memory_db, migrate};
    use crate::notifier::Recording;

    const TZ: &str = "Asia/Almaty"; // UTC+5: the clock's 06:00 is 11:00 there
    const HOUR: SignedDuration = SignedDuration::from_hours(1);

    fn env() -> (Connection, FakeClock) {
        (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"))
    }

    /// Telegram does not take the message.
    struct Refusing;

    impl Notifier for Refusing {
        fn send_card(&self, _: &str, _: bool, _: &Buttons) -> bool {
            false
        }
    }

    /// A database file, removed at the end.
    struct File(PathBuf);

    impl File {
        fn new(name: &str) -> (Self, Connection) {
            let path = std::env::temp_dir().join(format!("jobpipe-{name}-{}.db", std::process::id()));
            let file = Self(path);
            file.remove();
            let conn = Connection::open(&file.0).unwrap();
            migrate(&conn).unwrap();
            (file, conn)
        }

        fn remove(&self) {
            for ext in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{ext}", self.0.display()));
            }
        }

        fn quiet<'a>(&self, clock: &'a FakeClock) -> Quiet<'a, Recording> {
            Quiet {
                inner: Recording::default(),
                db_path: self.0.clone(),
                clock,
                timezone: TZ.into(),
            }
        }
    }

    impl Drop for File {
        fn drop(&mut self) {
            self.remove();
        }
    }

    #[test]
    fn a_length_or_a_clock_time_is_read() {
        let now = env().1.now();
        for (arg, minutes) in [
            ("", 120),
            ("30m", 30),
            ("2h", 120),
            ("1.5ч", 90),
            ("1,5 часа", 90),
            ("45 мин", 45),
            ("90min", 90),
            ("1d", 1440),
            ("3д", 1440), // never longer than a day
            ("99999999999999999999d", 1440),
            ("до 18:00", 420),
            ("until 18:00", 420),
            ("18:00", 420),
            ("до 10:00", 23 * 60), // already past today: tomorrow
        ] {
            let end = parse(arg, now, TZ).unwrap();
            assert_eq!(
                end.duration_since(now),
                SignedDuration::from_mins(minutes),
                "{arg}"
            );
        }
        for arg in ["abc", "0m", "-5m", "25:00", "до 18:61", "2 weeks", "h"] {
            assert!(matches!(parse(arg, now, TZ), Err(Error::Invalid(_))), "{arg}");
        }
        let said = [1, 45, 60, 90, 120].map(|m| span(SignedDuration::from_mins(m)));
        assert_eq!(said, ["1 мин", "45 мин", "1 ч", "1 ч 30 мин", "2 ч"]);
    }

    #[test]
    fn the_quiet_is_on_until_its_end_and_not_after() {
        let (conn, clock) = env();
        let line = || status_line(&conn, &clock, TZ).unwrap();
        assert_eq!(line(), None);
        start(&conn, &clock, clock.now() + HOUR * 2).unwrap();
        assert_eq!(line().unwrap(), "🔕 Тишина до 13:00 (/unmute)");
        hold(&conn, &clock, "x", false).unwrap();
        assert_eq!(
            line().unwrap(),
            "🔕 Тишина до 13:00, придержано сообщений: 1 (/unmute)"
        );
        clock.advance(2 * 3600 + 1);
        assert!(!is_muted(&conn, &clock).unwrap());
        start(&conn, &clock, clock.now() + HOUR).unwrap();
        stop(&conn, &clock).unwrap();
        assert!(!is_muted(&conn, &clock).unwrap());
        set_flag(&conn, &clock, MUTE_UNTIL, "tomorrow-ish", "owner").unwrap();
        assert!(!is_muted(&conn, &clock).unwrap());
    }

    #[test]
    fn a_long_quiet_keeps_the_newest_messages_only() {
        let (conn, clock) = env();
        for i in 0..KEEP + 25 {
            hold(&conn, &clock, &format!("message {i}"), false).unwrap();
        }
        let ends: (i64, i64, String) = conn
            .query_row("SELECT count(*), min(id), text FROM held_messages", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(ends, (KEEP, 26, "message 25".into()));
    }

    #[test]
    fn the_digest_is_one_short_message() {
        let (conn, clock) = env();
        let captcha = "🧩 Воркер упёрся в капчу: https://x/1\nокно появится";
        hold(&conn, &clock, captcha, false).unwrap();
        clock.advance(1800);
        hold(&conn, &clock, "📨 Заявка ждёт тебя: Acme\nещё строка", true).unwrap();
        hold(&conn, &clock, captcha, false).unwrap();
        clock.advance(1800);
        hold(&conn, &clock, &"x".repeat(300), false).unwrap();
        assert_eq!(held_count(&conn).unwrap(), 4);
        let out = Recording::default();
        assert_eq!(release(&conn, &clock, &out, TZ).unwrap(), 4);
        let want = [
            "🔔 Пока была тишина (11:00–12:00): сообщений 4",
            "• 🧩 Воркер упёрся в капчу: https://x/1 (×2)",
            "• 🔘 📨 Заявка ждёт тебя: Acme",
            &format!("• {}…", "x".repeat(107)),
            "Что ждёт тебя: /pending · /questions · /todo · /inbox (🔘 — карточка, кнопки там же)",
        ];
        assert_eq!(*out.messages.borrow(), [want.join("\n")]);
        assert_eq!(
            release(&conn, &clock, &out, TZ).unwrap(),
            0,
            "taken out: sent once"
        );
        for i in 0..DIGEST_LINES + 4 {
            hold(&conn, &clock, &format!("message {i}"), false).unwrap();
        }
        release(&conn, &clock, &out, TZ).unwrap();
        let text = out.messages.borrow()[1].clone();
        assert!(text.contains("… и ещё 4") && text.matches("• ").count() == DIGEST_LINES);
    }

    #[test]
    fn nothing_is_released_in_the_quiet_and_a_refused_digest_is_kept() {
        let (conn, clock) = env();
        let out = Recording::default();
        start(&conn, &clock, clock.now() + HOUR).unwrap();
        for (text, card) in [("alert", false), ("alert", false), ("card", true)] {
            hold(&conn, &clock, text, card).unwrap();
        }
        assert_eq!(release(&conn, &clock, &out, TZ).unwrap(), 0);
        clock.advance(3601);
        assert_eq!(release(&conn, &clock, &Refusing, TZ).unwrap(), 0);
        assert_eq!(held_count(&conn).unwrap(), 3, "counts survive the round trip");
        assert_eq!(release(&conn, &clock, &out, TZ).unwrap(), 3);
        assert!(out.messages.borrow()[0].contains("• alert (×2)"));
    }

    #[test]
    fn a_message_is_held_in_the_quiet_and_comes_in_one_digest() {
        let clock = FakeClock::new("2026-11-26T06:00:00Z");
        let (file, conn) = File::new("mute");
        let q = file.quiet(&clock);
        assert!(q.send("plain", false));
        assert_eq!(*q.inner.messages.borrow(), ["plain"]);
        q.inner.messages.borrow_mut().clear();
        start(&conn, &clock, clock.now() + HOUR).unwrap();
        assert!(q.send("one\nmore", false) && q.send("one\nmore", false));
        assert!(q.send_file("shot.png", "x"));
        assert!(q.inner.messages.borrow().is_empty() && q.inner.files.borrow().is_empty());
        // silent, edited in place: the pin stays current
        let id = q.post("📌", true, &Buttons::new()).unwrap();
        assert_eq!(q.edit(id, "📌 2", &Buttons::new()), Edited::Done);
        assert!(q.pin(id) && q.can_edit());
        assert_eq!(q.inner.posted.borrow()[&id].0, "📌 2");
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
        assert!(q.send_file("a.pdf", ""));
        assert_eq!(*q.inner.files.borrow(), [("a.pdf".to_owned(), String::new())]);
    }

    #[test]
    fn a_database_that_cannot_be_read_never_costs_a_message() {
        let clock = FakeClock::new("2026-11-26T06:00:00Z");
        let q = Quiet {
            inner: Recording::default(),
            db_path: "/no/such/dir.db".into(),
            clock: &clock,
            timezone: TZ.into(),
        };
        assert!(q.send("still sent", false) && q.send_file("a.pdf", ""));
        assert_eq!(*q.inner.messages.borrow(), ["still sent"]);
        assert_eq!(q.inner.files.borrow().len(), 1);
    }
}
