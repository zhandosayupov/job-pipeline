//! What the worker says between tasks, and the security code a site mails after the submit click (ADR 0031, 0036). A code
//! is taken only from mail that is newer than the click, and one found in the mailbox is offered once.

use jiff::tz::{Offset, TimeZone};
use jiff::{Timestamp, civil::DateTime};
use jobpipe_apply::limits::captcha_name;
use jobpipe_collect::source::{py_str, some, text};
use jobpipe_core::clock::{iso, shift};
use jobpipe_core::control::{get_flag, is_paused, set_flag};
use jobpipe_core::notifier::is_muted;
use jobpipe_core::pyjson::dumps;
use jobpipe_core::pystr::head;
use jobpipe_core::{Error, Result, log};
use jobpipe_mail::mail::security_code;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::{ACTOR, WorkerApi, lock};

/// The job whose submit waits for an e-mailed code.
pub const CODE_PENDING: &str = "code.pending";
/// The code to type: from the mailbox, or sent by the owner in Telegram.
pub const CODE_VALUE: &str = "code.value";
/// The code found in the mailbox for this prompt.
pub const CODE_OFFERED: &str = "code.offered";
pub const CODE_CHECKED: &str = "code.checked_at";
/// The submit click: only mail newer than this counts.
pub const CODE_SINCE: &str = "code.since";
/// `/view`, `/hide`: the worker's windows on the screen.
pub const VIEW_FLAG: &str = "worker.view";

/// The laptop's clock against the mail server's.
const CODE_SKEW_S: f64 = 30.0;
/// Between two searches of the mailbox.
const LOOK_EVERY_S: f64 = 5.0;
/// Of the mail with a code. The text and the time decide, so a wide net only costs a search.
const CODE_SUBJECTS: [&str; 3] = ["Security code", "verification code", "код подтверждения"];
const NEWEST: usize = 10;

/// A timestamp in any of the shapes the laptop, the VM and a mail's Date header write; as texts they do not compare.
/// Without a zone it is UTC. None when it is not a timestamp.
pub fn moment(value: &str) -> Option<Timestamp> {
    value.parse().ok().or_else(|| {
        let wall: DateTime = value.parse().ok()?;
        Offset::UTC.to_timestamp(wall).ok()
    })
}

impl WorkerApi {
    /// Keeps the worker's state, tells the owner of a captcha or a code prompt, and answers what the owner has switched.
    pub fn heartbeat(&self, worker: &str, info: &Value) -> Result<Value> {
        let conn = &self.open()?;
        if let Some(url) = text(info, "captcha") {
            self.stopped_at(conn, &url, info)?;
        }
        conn.execute(
            "INSERT INTO workers(id, last_seen, info_json) VALUES (?, ?, ?) ON CONFLICT(id) DO UPDATE \
             SET last_seen = excluded.last_seen, info_json = excluded.info_json",
            params![head(worker, 64), iso(self.clock.now()), head(&dumps(info), 4000)],
        )?;
        let view = get_flag(conn, VIEW_FLAG)?.as_deref() == Some("1");
        // mute: no window comes on the screen, no captcha waits for the owner (ADR 0037)
        Ok(json!({"paused": is_paused(conn)?, "view": view, "mute": is_muted(conn, &*self.clock)?}))
    }

    /// The worker met a check at `url`. The owner hears it once per job and kind: a captcha met while filling must not
    /// silence the code prompt of the same job's submit.
    fn stopped_at(&self, conn: &Connection, url: &str, info: &Value) -> Result<()> {
        let state = info.get("state").map(py_str).unwrap_or_default();
        let for_code = state.contains("e-mailed code");
        let clicked = some(info, "code_since").map(py_str);
        if for_code && let Some(clicked) = &clicked {
            self.new_code_prompt(conn, url, self.code_since(clicked))?;
        }
        let kind = match () {
            () if for_code => "code",
            () if state.contains("after the click") => "click", // the window is on the screen already (ADR 0036)
            () => "captcha",
        };
        if !lock(&self.alerted).insert((url.to_owned(), kind)) {
            return Ok(());
        }
        if for_code {
            let since = iso(self.code_since(clicked.as_deref().unwrap_or("")));
            for (flag, value) in [(CODE_PENDING, url), (CODE_VALUE, ""), (CODE_SINCE, &since)] {
                set_flag(conn, &*self.clock, flag, value, ACTOR)?;
            }
        }
        let name = match captcha_name(info.get("captcha_kind").and_then(Value::as_str)) {
            "" => String::new(),
            name => format!(" ({name})"),
        };
        let text = match kind {
            "code" => format!(
                "✉️ Нужен код из письма, чтобы отправить заявку: {url}\n\
                 Ищу письмо с кодом в почте и введу его сам. Если код не придёт или не подойдёт — пришли его сюда \
                 сообщением. Ждёт до 5 минут."
            ),
            "click" => format!(
                "🧩 Капча после «Отправить»{name}: {url}\n\
                 Окно Edge на экране ноута: реши проверку там, заявка отправится сама (жду до 5 минут)."
            ),
            _ => format!(
                "🧩 Воркер упёрся в капчу/проверку{name}: {url}\n\
                 Сначала пробует локальный решатель (ADR 0031). Не получилось — окно Edge само появится на экране \
                 ноута: реши проверку там, задача продолжится сама (ждёт до 5 минут)."
            ),
        };
        self.notifier.send(&text, false);
        Ok(())
    }

    /// From when on a mail may hold the code of this click.
    fn code_since(&self, clicked: &str) -> Timestamp {
        shift(moment(clicked).unwrap_or_else(|| self.clock.now()), -CODE_SKEW_S)
    }

    /// A new click waits for a code: what the last prompt left is cleared, or the mailbox is never searched again.
    fn new_code_prompt(&self, conn: &Connection, url: &str, since: Timestamp) -> Result<()> {
        let since = iso(since);
        let same = |flag, value: &str| Ok::<_, Error>(get_flag(conn, flag)?.as_deref() == Some(value));
        if same(CODE_PENDING, url)? && same(CODE_SINCE, &since)? {
            return Ok(()); // the same prompt, heard again
        }
        for (flag, value) in [
            (CODE_PENDING, url),
            (CODE_SINCE, &since),
            (CODE_VALUE, ""),
            (CODE_OFFERED, ""),
            (CODE_CHECKED, ""),
        ] {
            set_flag(conn, &*self.clock, flag, value, ACTOR)?;
        }
        Ok(())
    }

    /// The code for the pending prompt, handed out once: found in the mailbox, or sent by the owner.
    pub fn take_code(&self) -> Result<Option<String>> {
        let conn = &self.open()?;
        let value = || Ok::<_, Error>(get_flag(conn, CODE_VALUE)?.filter(|v| !v.is_empty()));
        let mut code = value()?;
        if code.is_none() {
            self.offer_code(conn)?;
            code = value()?;
        }
        if code.is_some() {
            set_flag(conn, &*self.clock, CODE_VALUE, "", ACTOR)?;
            set_flag(conn, &*self.clock, CODE_PENDING, "", ACTOR)?;
        }
        Ok(code)
    }

    /// Looks for the mail with the code while a prompt waits. The owner is told what is typed and can send another.
    fn offer_code(&self, conn: &Connection) -> Result<()> {
        let flag = |name| Ok::<_, Error>(get_flag(conn, name)?.unwrap_or_default());
        if flag(CODE_PENDING)?.is_empty() || !flag(CODE_OFFERED)?.is_empty() {
            return Ok(()); // a code went out for this prompt: a different one must come from the owner
        }
        let now = self.clock.now();
        if flag(CODE_CHECKED)? > iso(shift(now, -LOOK_EVERY_S)) {
            return Ok(());
        }
        set_flag(conn, &*self.clock, CODE_CHECKED, &iso(now), ACTOR)?;
        let since = moment(&flag(CODE_SINCE)?).unwrap_or_else(|| shift(now, -15.0 * 60.0));
        let Some((code, subject)) = self.code_from_mail(since)? else {
            return Ok(());
        };
        set_flag(conn, &*self.clock, CODE_VALUE, &code, ACTOR)?;
        set_flag(conn, &*self.clock, CODE_OFFERED, &code, ACTOR)?;
        let text = format!(
            "✉️ {subject}\nКод {code} найден в почте и вводится в форму; результат придёт отдельным сообщением. Если \
             код не подошёл — пришли верный сюда сообщением."
        );
        self.notifier.send(&text, false);
        Ok(())
    }

    /// (code, subject) of the newest mail with a security code that arrived at `since` or later.
    fn code_from_mail(&self, since: Timestamp) -> Result<Option<(String, String)>> {
        let Some(connect) = self.mailbox(self.kb().as_ref()) else {
            return Ok(None);
        };
        let day = since.to_zoned_datetime(TimeZone::UTC).date();
        let mails = connect().and_then(|mut mailbox| {
            let found = mailbox.recent_by_subject(&CODE_SUBJECTS, day, NEWEST);
            found.map_err(|e| Error::Invalid(e.0))
        });
        let mails = match mails {
            Ok(mails) => mails,
            Err(e) => {
                let data = json!({"error": e.to_string()});
                log::warning("api.worker", "the mailbox could not be searched for a code", data);
                return Ok(None);
            }
        };
        for raw in mails {
            let found = security_code(&raw, self.clock.now()).unwrap_or_else(|e| {
                // a mail nobody can read: the next one may have the code
                let data = json!({"error": e.to_string()});
                log::warning("api.worker", "a mail could not be read for a code", data);
                None
            });
            if let Some((code, subject, ts)) = found
                && moment(&ts).is_some_and(|mailed| mailed >= since)
            {
                return Ok(Some((code, subject)));
            }
        }
        Ok(None)
    }
}
