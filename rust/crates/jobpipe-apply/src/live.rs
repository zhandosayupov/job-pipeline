//! Companies where a hiring process is already going on (`services/live.py`, ADR 0054): no cold applications there, and
//! the people who wrote get an answer the same day.

use std::collections::HashMap;

use jiff::SignedDuration;
use jobpipe_collect::posting::Posting;
use jobpipe_collect::protected::Pool;
use jobpipe_collect::text::norm_company;
use jobpipe_core::clock::{Clock, iso, local, parse_iso};
use jobpipe_core::config::{self, Config, Protected, ProtectedEntry};
use jobpipe_core::control::{get_flag, is_paused, set_flag};
use jobpipe_core::events::{Event, record, transition};
use jobpipe_core::notifier::Notifier;
use jobpipe_core::pystr::{squeeze, strip};
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use crate::app_data::AppData;
use crate::protect::{FILE, is_named, mark_jobs, save, unmark_jobs};

const PROTECT_DAYS: i64 = 60;
const REMIND_HOUR: i8 = 17;
const REMIND_FLAG: &str = "inbox.replies_reminded_on";
const REMIND_DAYS: i64 = 14;
const REMIND_LINES: usize = 8;
/// "acme.co.uk": the company stands before these.
const SECOND_LEVEL: [&str; 8] = ["ac", "co", "com", "edu", "gov", "net", "or", "org"];
/// What a company adds to its name in the domain's place.
const ENDINGS: [&str; 8] = ["", "ai", "inc", "hq", "labs", "io", "tech", "group"];

fn days_ago(clock: &dyn Clock, days: i64) -> String {
    iso(clock.now() - SignedDuration::from_hours(24 * days))
}

/// (Name in the sender's domain, when) of invitations that belong to no application of ours: the process began before
/// jobpipe applied there, or outside it.
fn senders(conn: &Connection, cfg: &Config, since: &str) -> Result<Vec<(String, String)>> {
    let inbox = &cfg.settings.inbox;
    let platforms: Vec<String> = inbox
        .ats_domains
        .iter()
        .chain(&inbox.alert_senders)
        .map(|d| d.to_lowercase())
        .collect();
    let mut q = conn.prepare(
        "SELECT m.from_addr, MAX(m.ts) FROM messages m JOIN conversations c ON c.id = m.conversation_id \
         WHERE m.category = 'invite' AND m.direction = 'in' AND c.application_id IS NULL AND m.ts >= ? \
         GROUP BY m.from_addr",
    )?;
    let rows = q.query_map([since], |r| Ok((r.get::<_, Option<String>>(0)?, r.get(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (addr, ts) = row?;
        let addr = addr.unwrap_or_default().to_lowercase();
        let domain = addr.rsplit('@').next().unwrap_or_default();
        let platform = |p: &String| {
            domain
                .strip_suffix(p.as_str())
                .is_some_and(|d| d.is_empty() || d.ends_with('.'))
        };
        if platforms.iter().any(platform) {
            continue;
        }
        let mut labels = domain.rsplit('.');
        let country = labels.next().is_some_and(|l| l.chars().count() == 2);
        let mut name = labels.next();
        if country && name.is_some_and(|n| SECOND_LEVEL.contains(&n)) {
            name = labels.next().or(name);
        }
        if let Some(name) = name.filter(|n| n.chars().count() >= 4) {
            out.push((name.to_owned(), ts));
        }
    }
    Ok(out)
}

/// (Normalised name, name, when it last moved) of companies with a process going on now.
fn live_companies(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
) -> Result<Vec<(String, String, String)>> {
    let since = days_ago(clock, PROTECT_DAYS);
    let mut out: Vec<(String, String, String)> = Vec::new();
    let mut q = conn.prepare(
        "SELECT j.company, a.updated_at FROM applications a JOIN jobs j ON j.id = a.job_id \
         WHERE a.state IN ('screening', 'interview', 'offer') AND a.updated_at >= ? ORDER BY a.updated_at",
    )?;
    let rows = q.query_map([&since], |r| Ok((r.get::<_, Option<String>>(0)?, r.get(1)?)))?;
    for row in rows {
        let (company, ts) = row?;
        let company = company.unwrap_or_default();
        let key = norm_company(&company);
        match out.iter_mut().find(|(k, ..)| *k == key) {
            _ if key.is_empty() => {}
            Some(known) => (known.1, known.2) = (company, ts),
            None => out.push((key, company, ts)),
        }
    }
    let senders = senders(conn, cfg, &since)?;
    if senders.is_empty() {
        return Ok(out);
    }
    let mut q = conn.prepare(
        "SELECT DISTINCT j.company FROM applications a JOIN jobs j ON j.id = a.job_id UNION \
         SELECT DISTINCT company FROM jobs WHERE state = 'shortlisted'",
    )?;
    for company in q.query_map([], |r| r.get::<_, Option<String>>(0))? {
        let company = company?.unwrap_or_default();
        let key = norm_company(&company);
        if key.is_empty() || out.iter().any(|(k, ..)| *k == key) {
            continue;
        }
        let joined = key.replace(' ', "");
        let is_theirs = |name: &str| {
            joined
                .strip_prefix(name)
                .is_some_and(|end| ENDINGS.contains(&end))
        };
        if let Some((_, ts)) = senders.iter().find(|(name, _)| is_theirs(name)) {
            out.push((key, company, ts.clone()));
        }
    }
    Ok(out)
}

/// Puts companies with a live process into protected.yaml for [`PROTECT_DAYS`], and withdraws the applications the
/// threshold chose there and nobody has sent yet. `/unprotect` wins until the process moves again. Jobs of an entry whose
/// `until` has passed are no longer marked. Returns the names.
pub fn protect_live(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    notifier: &dyn Notifier,
) -> Result<Vec<String>> {
    let dir = cfg.home.join("config");
    let mut file: Protected = config::read(&dir, FILE)?;
    let today = local(clock.now(), &cfg.settings.timezone)?.date();
    let active = Pool::new(&file, today)?;
    let days = SignedDuration::from_hours(24 * PROTECT_DAYS);
    let until = today
        .checked_add(days)
        .map_err(|e| Error::Invalid(format!("date: {e}")))?;
    let mut added: Vec<String> = Vec::new();
    for (key, company, moved) in live_companies(conn, clock, cfg)? {
        let job = Posting {
            company: company.clone(),
            ..Posting::default()
        };
        let sql = "SELECT 1 FROM events WHERE entity = 'protected' AND entity_id = ? AND kind = 'removed' AND ts >= ?";
        if active.find(&job).is_some()
            || conn
                .query_row(sql, [&key, &moved], |_| Ok(()))
                .optional()?
                .is_some()
        {
            continue;
        }
        let company = strip(&company).to_owned();
        match file.companies.iter_mut().find(|e| is_named(e, &key)) {
            // it was protected before, and that ended
            Some(old) => {
                old.until = Some(until.to_string());
                old.reason = "active_process".into();
            }
            None => file.companies.push(ProtectedEntry {
                name: company.clone(),
                aliases: Vec::new(),
                domains: Vec::new(),
                ats_tokens: Vec::new(),
                reason: "active_process".into(),
                until: Some(until.to_string()),
            }),
        }
        added.push(company);
    }
    let pool = Pool::new(&file, today)?;
    let day = today.to_string();
    let ended = |e: &ProtectedEntry| e.until.as_ref().is_some_and(|u| !u.is_empty() && *u < day);
    if file.companies.iter().any(ended) {
        unmark_jobs(conn, &pool)?;
    }
    if added.is_empty() {
        return Ok(added);
    }
    save(&dir, &file)?;
    mark_jobs(conn, &pool)?;
    let keys: Vec<String> = added.iter().map(|c| norm_company(c)).collect();
    for (company, key) in added.iter().zip(&keys) {
        let event = Event {
            entity: "protected",
            entity_id: key,
            kind: "added",
            actor: "inbox",
            data: Some(&json!({"name": company, "reason": "active_process", "until": until.to_string()})),
            ..Event::default()
        };
        record(conn, clock, &event)?;
    }
    let withdrawn = match withdraw_unsent(conn, clock, &keys)? {
        0 => String::new(),
        n => format!(" Снял неотправленных заявок: {n}."),
    };
    let text = format!(
        "🛡 Идёт процесс, холодных заявок туда больше не шлю: {}. До {}, вернуть раньше: /unprotect <компания>.{withdrawn}",
        added.join(", "),
        until.strftime("%d.%m"),
    );
    notifier.send(&text, true);
    Ok(added)
}

/// One the owner took into work stays and asks.
fn withdraw_unsent(conn: &Connection, clock: &dyn Clock, companies: &[String]) -> Result<usize> {
    let mut q = conn.prepare(
        "SELECT a.id, a.state, a.data_json, j.company FROM applications a JOIN jobs j ON j.id = a.job_id \
         WHERE a.state IN ('draft', 'ready', 'awaiting_approval')",
    )?;
    type Row = (String, String, Option<String>, Option<String>);
    let rows = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<Vec<Row>>>()?;
    let mut n = 0;
    for (id, state, data, company) in rows {
        let theirs = companies.contains(&norm_company(company.as_deref().unwrap_or("")));
        if theirs && AppData::from_json(data.as_deref().unwrap_or(""))?.auto_approved() {
            let why = json!({"reason": "a process is going on at this company"});
            let (app, to) = (Entity::Application, "withdrawn");
            transition(conn, clock, app, &id, to, Some(&state), "policy", Some(&why))?;
            n += 1;
        }
    }
    Ok(n)
}

#[derive(Default)]
struct Waiting {
    n: usize,
    ts: String,
    person: bool,
    name: String,
    subject: String,
    word: &'static str,
}

/// `, 26.11`. A message keeps the time as its sender wrote it; nothing when it is not a time: one odd message must not
/// stop the mailbox.
fn day(ts: &str, tz: &str) -> Result<String> {
    let moment = parse_iso(ts).or_else(|_| parse_iso(&format!("{ts}Z"))); // without a zone it is UTC
    Ok(match moment {
        Ok(moment) => format!(", {}", local(moment, tz)?.strftime("%d.%m")),
        Err(_) => String::new(),
    })
}

/// One message a day, from [`REMIND_HOUR`] local time, about conversations whose draft still waits for the owner. A tap
/// on its card or an answer from the mailbox takes a conversation off the list. Returns how many it named.
pub fn remind_replies(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    notifier: &dyn Notifier,
) -> Result<usize> {
    let tz = &cfg.settings.timezone;
    let now = local(clock.now(), tz)?;
    let today = now.date().to_string();
    if now.hour() < REMIND_HOUR || is_paused(conn)? || get_flag(conn, REMIND_FLAG)?.as_ref() == Some(&today) {
        return Ok(0);
    }
    let mut q = conn.prepare(
        "SELECT c.data_json, MAX(m.ts) FROM conversations c JOIN messages m ON m.conversation_id = c.id \
         AND m.direction = 'in' WHERE c.state = 'draft_ready' GROUP BY c.id",
    )?;
    let rows = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(Option<String>, String)>>>()?;
    let fresh = days_ago(clock, REMIND_DAYS);
    let mut groups: Vec<Waiting> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut older = 0;
    for (raw, ts) in rows {
        if ts < fresh {
            older += 1;
            continue;
        }
        let data: Value = serde_json::from_str(raw.as_deref().unwrap_or("{}"))
            .map_err(|e| Error::Invalid(format!("conversation: {e}")))?;
        let said = |key: &str| data[key].as_str().unwrap_or("");
        let who = Some(said("counterpart")).filter(|w| !w.is_empty()).unwrap_or("?");
        let i = *at.entry(who.to_owned()).or_insert_with(|| {
            groups.push(Waiting::default());
            groups.len() - 1
        });
        let g = &mut groups[i];
        g.n += 1;
        g.person |= data["draft"]["web_only"] != true;
        if ts >= g.ts {
            let name = Some(strip(said("name"))).filter(|n| !n.is_empty());
            g.name = name.unwrap_or(who.strip_prefix("hh:").unwrap_or(who)).to_owned();
            g.subject = squeeze(said("subject"));
            g.word = match data["draft"]["category"].as_str() {
                Some("invite") => "приглашение",
                Some("screening_question") => "вопросы",
                Some("info_request") => "просят данные",
                _ => "письмо",
            };
            g.ts = ts;
        }
    }
    if groups.is_empty() {
        return Ok(0);
    }
    groups.sort_by(|a, b| (b.person, &b.ts).cmp(&(a.person, &a.ts)));
    let count = |groups: &[Waiting]| groups.iter().map(|g| g.n).sum::<usize>();
    let total = count(&groups);
    let shown = &groups[..groups.len().min(REMIND_LINES)];
    let mut lines = vec![format!(
        "⏰ Ждут твоего ответа: {total}. Ответь сегодня, живые процессы остывают."
    )];
    for g in shown {
        let mut line = format!("• {}, {}{}", g.name, g.word, day(&g.ts, tz)?);
        if g.n > 1 {
            line += &format!(" (писем: {})", g.n);
        }
        if !g.subject.is_empty() {
            line += &format!(": {}", g.subject.chars().take(80).collect::<String>());
        }
        lines.push(line);
    }
    let rest = total - count(shown);
    if rest > 0 {
        lines.push(format!("…и ещё {rest}"));
    }
    if older > 0 {
        lines.push(format!("Старше {REMIND_DAYS} дней: {older}"));
    }
    lines.push("Черновики и кнопки: /inbox".into());
    if !notifier.send(&lines.join("\n"), false) {
        return Ok(0); // not delivered: the next run tries again
    }
    set_flag(conn, clock, REMIND_FLAG, &today, "inbox")?;
    Ok(total)
}
