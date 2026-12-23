//! `jobpipe run inbox` (`services/inbox.py`, S5, ADR 0023): reads recruiter mail, links it to applications, moves the
//! funnel, and drafts replies for the owner's Approve. Code never sends a message: an approved reply becomes a draft in
//! Gmail or Telegram that the owner sends.
//!
//! * store: only job-related mail is kept; the rest of the mailbox is skipped and never reaches an LLM.
//! * process: triage, then the stage of the application, then the conversation: a draft and a card for invites, screening
//!   questions and requests, waiting otherwise.
//! * outbound: the owner's sent reply closes the loop, and whether the draft went out unedited is recorded.
//! * ghosted: applied, and no reply for `inbox.ghosted_after_days`.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use jiff::tz::TimeZone;
use jobpipe_apply::kb::Kb;
use jobpipe_apply::live::{protect_live, remind_replies};
use jobpipe_collect::collector::Collector;
use jobpipe_core::clock::{Clock, iso, local, shift};
use jobpipe_core::config::Config;
use jobpipe_core::control::{get_flag, is_paused, set_flag};
use jobpipe_core::notifier::Notifier;
use jobpipe_core::pyjson::dumps;
use jobpipe_core::pystr::{PyRegex, head, squeeze, strip};
use jobpipe_core::queue::Queue;
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result, log};
use jobpipe_services::llm::{LlmError, Router};
use jobpipe_services::remind::remind;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use crate::calendar::{BusyCalendar, parse_ics};
use crate::imap::{Cursor, ImapError, Mailbox, gmail_imap};
use crate::mail::parse_email;
use crate::message::InMessage;
use crate::triage::{self, NEEDS_REPLY, host_matches, rx};

mod drafts;
mod postings;
mod similar;
mod steps;
mod store;

pub use drafts::{
    DRAFT, FILL_FLAG, REPLY, TG_DRAFT, card_buttons, clean_approvals, draft_bytes, fill_next, fill_pending,
    is_clean, message_decision, put_draft,
};
pub use postings::alert_postings;
pub use steps::{advance_application, mark_ghosted};
pub use store::{link_application, owner_addresses, store};

use steps::{Conversation, note, reopen, steps_to_waiting, walk, walk_to_waiting};
use store::Stored;

/// The task that triages the messages of the other channels at once instead of at the next run.
pub const PROCESS: &str = "inbox.process";

/// Opens a signed-in mailbox.
pub type Connect<'a> = dyn Fn() -> Result<Box<dyn Mailbox + 'a>> + 'a;

/// What one run did.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    pub fetched: usize,
    pub stored: usize,
    pub skipped: usize,
    pub processed: usize,
    pub categories: BTreeMap<String, usize>,
    pub drafts: usize,
    pub postings: usize,
    pub ghosted: usize,
    pub reminders: usize,
    pub errors: usize,
}

fn gmail_user(cfg: &Config, kb: Option<&Kb>) -> Option<String> {
    let given = |a: Option<&String>| a.filter(|a| !a.is_empty()).cloned();
    given(cfg.settings.inbox.gmail_user.as_ref()).or_else(|| given(kb?.profile.email.as_ref()))
}

/// Signs in to the owner's Gmail. None when it is not configured (no app password).
pub fn mailbox_factory(cfg: &Config, kb: Option<&Kb>) -> Option<Box<Connect<'static>>> {
    let password = cfg.secrets.get("GMAIL_APP_PASSWORD").filter(|p| !p.is_empty())?;
    let (user, password) = (gmail_user(cfg, kb)?, password.replace(' ', ""));
    let host = cfg.settings.inbox.imap_host.clone();
    Some(Box::new(move || {
        let mailbox = gmail_imap(&user, &password, &host).map_err(imap_error)?;
        Ok(Box::new(mailbox))
    }))
}

fn imap_error(e: ImapError) -> Error {
    Error::Invalid(e.0)
}

fn plain(e: LlmError) -> Error {
    match e {
        LlmError::Other(e) => e,
        e => Error::Invalid(e.to_string()),
    }
}

fn sha1_hex(text: &str) -> String {
    Sha1::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn digits(text: &str) -> String {
    static NO_DIGIT: LazyLock<PyRegex> = LazyLock::new(|| rx(r"\D"));
    NO_DIGIT.replace(text, "")
}

fn snippet(text: &str, n: usize) -> String {
    let text = squeeze(text);
    let short = head(&text, n);
    let more = if short.len() < text.len() { "…" } else { "" };
    format!("{short}{more}")
}

/// The company and the job, or who wrote.
fn title_of(conn: &Connection, app: Option<&str>, m: &InMessage) -> Result<String> {
    let job: Option<(Option<String>, Option<String>)> = match app {
        Some(app) => conn
            .query_row(
                "SELECT j.company, j.title FROM applications a JOIN jobs j ON j.id = a.job_id WHERE a.id = ?",
                [app],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?,
        None => None,
    };
    Ok(match job {
        Some((company, title)) => {
            let or_none = |v: Option<String>| v.unwrap_or_else(|| "None".into());
            format!("{} — {}", or_none(company), or_none(title))
        }
        None if m.from_name.is_empty() => m.from_addr.clone(),
        None => m.from_name.clone(),
    })
}

/// The name Python gives an exception, for the note a failed message keeps.
fn error_text(e: &Error) -> String {
    let kind = match e {
        Error::InvalidTransition(_) => "InvalidTransition",
        Error::StaleState(_) => "StaleState",
        Error::Paused => "Paused",
        Error::Sqlite(_) => "OperationalError",
        _ => "ValueError",
    };
    let text = match e {
        Error::Invalid(text) => text.clone(),
        e => e.to_string(),
    };
    format!("{kind}: {}", head(&text, 200))
}

/// Everything the processing of messages needs.
pub struct Inbox<'a> {
    pub conn: &'a Connection,
    pub clock: &'a dyn Clock,
    pub cfg: &'a Config,
    /// None: it did not load, so no drafts are made.
    pub kb: Option<&'a Kb>,
    pub router: Option<&'a Router<'a>>,
    pub notifier: &'a dyn Notifier,
    pub queue: &'a Queue<'a>,
    pub calendar: &'a BusyCalendar<'a>,
    /// Takes the vacancies of job alerts.
    pub collector: Option<&'a Collector<'a>>,
}

impl Inbox<'_> {
    /// The timer's run: reads the mailbox when there is one, then everything stored and not processed yet.
    pub fn run(&self, mailbox: Option<&Connect>) -> Result<Outcome> {
        let mut res = Outcome::default();
        if is_paused(self.conn)? {
            return Ok(res);
        }
        if let Some(connect) = mailbox {
            self.fetch(&mut *connect()?, &mut res)?;
        }
        self.process_into(100, &mut res)?;
        let ic = &self.cfg.settings.inbox;
        res.ghosted = mark_ghosted(self.conn, self.clock, ic.ghosted_after_days)?;
        res.reminders = remind(self.conn, self.clock, &self.cfg.settings.timezone, self.notifier)?;
        protect_live(self.conn, self.clock, self.cfg, self.notifier)?; // after the mail that may start a process
        remind_replies(self.conn, self.clock, self.cfg, self.notifier)?;
        Ok(res)
    }

    fn fetch(&self, mailbox: &mut dyn Mailbox, res: &mut Outcome) -> Result<()> {
        let ic = &self.cfg.settings.inbox;
        let owner = owner_addresses(self.cfg, self.kb);
        let since = shift(self.clock.now(), -86400.0 * ic.first_run_days as f64);
        let since = since.to_zoned_datetime(TimeZone::UTC).date();
        for folder in ["inbox", "sent"] {
            let flag = format!("inbox.cursor.{folder}");
            let cursor = get_flag(self.conn, &flag)?.filter(|c| !c.is_empty());
            let cursor: Option<Cursor> = serde_json::from_str(cursor.as_deref().unwrap_or("null"))
                .map_err(|e| Error::Invalid(format!("{flag}: {e}")))?;
            let (mails, cursor) = mailbox
                .fetch_new(folder, cursor, since, ic.max_per_run)
                .map_err(imap_error)?;
            res.fetched += mails.len();
            for mail in mails {
                let now = self.clock.now();
                let mut m = match parse_email(&mail.raw, mail.thread.as_deref(), ic.body_chars, now) {
                    Ok(m) => m,
                    Err(e) => {
                        log::error("inbox", "unparsable message", json!({"error": e.to_string()}));
                        res.errors += 1;
                        continue;
                    }
                };
                m.outgoing |= folder == "sent";
                match store(self.conn, self.clock, self.cfg, &mut m, &owner, false)? {
                    Some(_) => res.stored += 1,
                    None => res.skipped += 1,
                }
            }
            // after the messages are stored: a run that dies before this reads them again and skips the known ones
            set_flag(self.conn, self.clock, &flag, &dumps(&cursor), "inbox")?;
        }
        Ok(())
    }

    /// Triages the stored messages that were not processed yet, oldest first.
    pub fn process(&self, limit: usize) -> Result<Outcome> {
        let mut res = Outcome::default();
        self.process_into(limit, &mut res)?;
        Ok(res)
    }

    fn process_into(&self, limit: usize, res: &mut Outcome) -> Result<()> {
        let conn = self.conn;
        let waiting: Vec<Stored> = conn
            .prepare("SELECT * FROM messages WHERE processed_at IS NULL ORDER BY ts LIMIT ?")?
            .query_map([limit as i64], Stored::from_row)?
            .collect::<rusqlite::Result<_>>()?;
        for row in waiting {
            if is_paused(conn)? {
                break;
            }
            let category = match self.process_one(&row, res) {
                Ok(category) => category,
                Err(e) => {
                    // one bad message must not stop the others
                    let error = error_text(&e);
                    log::error("inbox", "message failed", json!({"id": row.id, "error": error}));
                    res.errors += 1;
                    conn.execute(
                        "UPDATE messages SET data_json = json_set(data_json, '$.error', ?) WHERE id = ?",
                        [&error, &row.id],
                    )?;
                    "error".into()
                }
            };
            conn.execute(
                "UPDATE messages SET processed_at = ?, category = COALESCE(category, ?) WHERE id = ?",
                [&iso(self.clock.now()), &category, &row.id],
            )?;
            res.processed += 1;
            *res.categories.entry(category).or_default() += 1;
        }
        Ok(())
    }

    fn process_one(&self, row: &Stored, res: &mut Outcome) -> Result<String> {
        let (conn, clock, m) = (self.conn, self.clock, &row.message);
        let ic = &self.cfg.settings.inbox;
        if m.outgoing {
            if let Some(conv) = &row.conversation {
                self.on_outbound(conv, m)?;
            }
            return Ok("outbound".into());
        }
        let mut t = triage::triage(self.router, m, &ic.alert_senders).map_err(plain)?;
        let said = json!({"by": t.by, "questions": t.questions, "topics": t.topics, "summary": t.summary});
        conn.execute(
            "UPDATE messages SET category = ?, data_json = json_set(data_json, '$.triage', json(?)) WHERE id = ?",
            params![t.category, dumps(&said), row.id],
        )?;
        if t.category == "job_alert" {
            let postings = alert_postings(m);
            if let (Some(first), Some(collector)) = (postings.first(), self.collector) {
                let source = first.source.clone();
                res.postings += collector.ingest_postings(&source, postings)?.kept;
            }
            if let Some(conv) = &row.conversation {
                walk_to_waiting(conn, clock, conv)?;
            }
            return Ok(t.category);
        }
        let Some(conv_id) = row.conversation.as_deref() else {
            return Ok(t.category);
        };
        let app = Conversation::load(conn, conv_id)?.application;
        let title = title_of(conn, app.as_deref(), m)?;
        let recorded = self.record_invites(conv_id, app.as_deref(), m)?;
        if !recorded.is_empty() {
            let text = format!(
                "📅 {title}: приглашение в календаре — {}\nПринять или перенести — в календаре/письме, сам. Напомню за \
                 сутки и за час.",
                recorded.join("; ")
            );
            self.notifier.send(&text, false);
            if !NEEDS_REPLY.contains(&t.category.as_str()) {
                t.category = "invite".into();
            }
        }
        let target = match t.category.as_str() {
            "rejection" => Some("rejected"),
            "invite" => Some("interview"),
            "screening_question" => Some("screening"),
            "info_request" => Some("replied"),
            "ack" => Some("applied"),
            _ => None,
        };
        if let (Some(app), Some(target)) = (&app, target) {
            let evidence = format!("{}:{}", m.channel, head(&m.subject, 120));
            let moved = advance_application(conn, clock, app, target, &evidence)?;
            if t.category == "ack" && !moved.is_empty() {
                let text = format!("✅ {title}: письмо подтверждает, что отклик дошёл — статус applied.");
                self.notifier.send(&text, true);
            }
        }
        let mut state = reopen(conn, clock, conv_id)?;
        if state == "new" {
            let data = json!({"category": t.category, "by": t.by});
            walk(conn, clock, conv_id, &["triaged"], Some(&data), "inbox")?;
            state = "triaged".into();
        }
        if NEEDS_REPLY.contains(&t.category.as_str()) {
            let subject = &m.subject;
            match self.kb {
                _ if state == "approved" => {
                    let text = format!(
                        "✉️ {title}: новое письмо, а черновик на прошлое уже в черновиках — посмотри тред.\nТема: \
                         {subject}"
                    );
                    self.notifier.send(&text, false);
                }
                None => {
                    let text = format!(
                        "✉️ {title}: {}, но база знаний не загрузилась — черновик не сделан.\nТема: {subject}",
                        t.category
                    );
                    self.notifier.send(&text, false);
                }
                Some(kb) => {
                    self.make_draft(kb, conv_id, m, &t)?;
                    res.drafts += 1;
                }
            }
            return Ok(t.category);
        }
        walk_to_waiting(conn, clock, conv_id)?;
        // No message for a rejection (the owner: "do not rub it in"), the daily digest counts them; nor for each
        // notification of a platform, the first live run sent 54 of them from one site.
        let platform = host_matches(m, &ic.ats_domains) || host_matches(m, &ic.alert_senders);
        if t.category == "other" && !m.auto && !platform {
            let text = format!(
                "✉️ {title}: письмо, которое я не разобрал — прочитай сам.\nТема: {}\n«{}»",
                m.subject,
                snippet(&m.text, 240)
            );
            self.notifier.send(&text, true);
        }
        Ok(t.category)
    }

    /// The owner answered: with the draft or without it.
    fn on_outbound(&self, conv_id: &str, m: &InMessage) -> Result<()> {
        let (conn, clock) = (self.conn, self.clock);
        let conv = Conversation::load(conn, conv_id)?;
        let outcome = |clean: bool, via: &str| {
            let data = json!({"clean": clean, "via": via});
            note(
                conn,
                clock,
                Entity::Conversation,
                conv_id,
                "reply_outcome",
                "owner",
                &data,
            )
        };
        match conv.state.as_str() {
            "approved" => {
                let draft = conv.data["draft"]["text"].as_str().unwrap_or("");
                let clean = is_clean(draft, &m.text);
                let data = json!({"clean": clean});
                walk(conn, clock, conv_id, &["sent", "waiting"], Some(&data), "owner")?;
                outcome(clean, "draft")
            }
            state @ ("draft_ready" | "new" | "triaged") => {
                let data = json!({"owner": "replied without the draft"});
                walk(
                    conn,
                    clock,
                    conv_id,
                    steps_to_waiting(state),
                    Some(&data),
                    "owner",
                )?;
                if state == "draft_ready" {
                    outcome(false, "self")?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Interviews from calendar invitations, kept on the conversation. Returns a line for each new one.
    fn record_invites(&self, conv_id: &str, app: Option<&str>, m: &InMessage) -> Result<Vec<String>> {
        let tz = &self.cfg.settings.timezone;
        if m.invites.is_empty() {
            return Ok(Vec::new());
        }
        let mut conv = Conversation::load(self.conn, conv_id)?;
        let mut interviews = conv.data["interviews"].as_array().cloned().unwrap_or_default();
        let mut out = Vec::new();
        for ics in &m.invites {
            for e in parse_ics(ics, tz)? {
                let start = iso(e.start);
                let known = interviews
                    .iter()
                    .any(|i| i["uid"] == e.uid && i["start"] == start);
                if e.end < self.clock.now() || known {
                    continue;
                }
                interviews.push(
                    json!({"uid": e.uid, "start": start, "end": iso(e.end), "summary": e.summary,
                                       "url": e.url, "reminded": []}),
                );
                let when = local(e.start, tz)?.strftime("%a %d.%m %H:%M").to_string();
                let mut line = strip(&format!("{when} (Алматы) {}", e.summary)).to_owned();
                if !e.url.is_empty() {
                    line = format!("{line} {}", e.url);
                }
                out.push(line);
            }
        }
        if !out.is_empty() {
            conv.data["interviews"] = Value::Array(interviews);
            conv.save(self.conn)?;
            if let Some(app) = app {
                let evidence = format!("calendar invite: {}", head(&m.subject, 100));
                advance_application(self.conn, self.clock, app, "interview", &evidence)?;
            }
        }
        Ok(out)
    }
}

/// `/wa <phone or name>`, a line break and the pasted message: stored as a WhatsApp conversation and triaged like mail.
/// Returns the answer to the owner.
pub fn whatsapp_inbound(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    queue: &Queue,
    raw: &str,
) -> Result<String> {
    static PHONE: LazyLock<PyRegex> = LazyLock::new(|| rx(r"\+?\d[\d\s()-]{6,}\d"));
    let (who, text) = strip(raw).split_once('\n').unwrap_or((strip(raw), ""));
    let (who, text) = (strip(who), strip(text));
    if who.is_empty() || text.is_empty() {
        return Ok(
            "Формат: /wa +77001234567 Имя\n<текст сообщения из WhatsApp>\n(первая строка — номер или имя рекрутера, \
             дальше вставь сообщение)"
                .into(),
        );
    }
    let phone = PHONE.find(who).map(|(a, b)| &who[a..b]);
    let number = digits(phone.unwrap_or(""));
    let name = phone.map_or_else(|| who.to_owned(), |p| who.replace(p, ""));
    let name = name.trim_matches([' ', ',', '-']);
    let key = if number.is_empty() {
        name.to_lowercase()
    } else {
        number.clone()
    };
    let mut m = InMessage {
        channel: "whatsapp".into(),
        ext_id: format!("wa:{key}:{}", head(&sha1_hex(text), 12)),
        ts: iso(clock.now()),
        from_addr: format!("wa:{}", if number.is_empty() { name } else { &number }),
        from_name: name.to_owned(),
        text: head(text, 6000).to_owned(),
        thread_key: Some(key),
        ..InMessage::default()
    };
    let Some(id) = store(conn, clock, cfg, &mut m, &Default::default(), true)? else {
        return Ok("Это сообщение уже было.".into());
    };
    queue.enqueue(PROCESS, &json!({}), Some(&format!("{PROCESS}:{id}")), 0.0)?;
    Ok("Принял. Разберу и пришлю черновик в течение минуты.".into())
}
