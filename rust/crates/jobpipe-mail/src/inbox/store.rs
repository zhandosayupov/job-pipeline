//! What is kept of the mailbox, and which conversation and application a message belongs to.

use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use jobpipe_apply::kb::Kb;
use jobpipe_collect::text::norm_company;
use jobpipe_core::Result;
use jobpipe_core::clock::{Clock, iso};
use jobpipe_core::config::Config;
use jobpipe_core::events::create;
use jobpipe_core::pyjson::dumps;
use jobpipe_core::pystr::{PyRegex, head, squeeze};
use jobpipe_core::states::Entity;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde_json::{Value, json};

use super::sha1_hex;
use crate::message::InMessage;
use crate::triage::{Senders, by_rules, is_job_related, rx};

pub(super) const LIVE_APPS: [&str; 7] = [
    "applied",
    "submit_unknown",
    "replied",
    "screening",
    "interview",
    "offer",
    "ghosted",
];

/// The owner's own addresses: mail from them is outbound.
pub fn owner_addresses(cfg: &Config, kb: Option<&Kb>) -> HashSet<String> {
    let own = [
        cfg.settings.inbox.gmail_user.as_deref(),
        kb.and_then(|k| k.profile.email.as_deref()),
    ];
    let own = own.into_iter().flatten().filter(|a| !a.is_empty());
    own.map(str::to_lowercase).collect()
}

fn conversation_id(m: &InMessage) -> String {
    let given = |id: Option<&String>| id.filter(|k| !k.is_empty()).cloned();
    let root = given(m.thread_key.as_ref())
        .or_else(|| match m.references.first() {
            Some(first) => given(Some(first)),
            None => given(m.in_reply_to.as_ref()),
        })
        .unwrap_or_else(|| m.ext_id.clone());
    format!("conv:{}:{}", m.channel, head(&sha1_hex(&root), 16))
}

fn find_conversation(conn: &Connection, m: &InMessage) -> Result<Option<String>> {
    let cid = conversation_id(m);
    let known = conn
        .query_row("SELECT 1 FROM conversations WHERE id = ?", [&cid], |_| Ok(()))
        .optional()?;
    if known.is_some() {
        return Ok(Some(cid));
    }
    if let Some(thread) = m.thread_key.as_ref().filter(|t| !t.is_empty()) {
        let found = conn
            .query_row(
                "SELECT conversation_id FROM messages WHERE channel = ? AND thread_key = ? \
                 AND conversation_id IS NOT NULL LIMIT 1",
                [&m.channel, thread],
                |r| r.get(0),
            )
            .optional()?;
        if found.is_some() {
            return Ok(found);
        }
    }
    let ids: Vec<&String> = m
        .in_reply_to
        .iter()
        .chain(&m.references)
        .filter(|x| !x.is_empty())
        .collect();
    if ids.is_empty() {
        return Ok(None);
    }
    let sql = format!(
        "SELECT conversation_id FROM messages WHERE ext_id IN ({}) AND conversation_id IS NOT NULL LIMIT 1",
        vec!["?"; ids.len()].join(",")
    );
    Ok(conn
        .query_row(&sql, params_from_iter(ids), |r| r.get(0))
        .optional()?)
}

/// Words between single spaces, with one at both ends. Keeps c++ and c#.
fn words(s: &str) -> String {
    static NO_WORD: LazyLock<PyRegex> = LazyLock::new(|| rx(r"[^\w+#]+"));
    format!(" {} ", squeeze(&NO_WORD.replace(&s.to_lowercase(), " ")))
}

/// (application id, ambiguous): a live application whose company is named in the sender, the subject or the text. Of
/// several at one company the one whose title matches best, else the latest.
pub fn link_application(conn: &Connection, m: &InMessage) -> Result<(Option<String>, bool)> {
    let domain = m.domain();
    let hay = words(&format!(
        "{} {} {} {}",
        m.from_name,
        domain.replace('.', " "),
        m.subject,
        head(&m.text, 3000)
    ));
    let domain = domain.replace('-', "");
    let site = domain.split('.').next().unwrap_or("");
    let sql = format!(
        "SELECT a.id, a.updated_at, j.company, j.title FROM applications a JOIN jobs j ON j.id = a.job_id \
         WHERE a.state IN ({})",
        vec!["?"; LIVE_APPS.len()].join(",")
    );
    let mut q = conn.prepare_cached(&sql)?;
    let mut rows = q.query(LIVE_APPS)?;
    let mut found: Vec<(usize, String, String, String)> = Vec::new();
    while let Some(r) = rows.next()? {
        let company = norm_company(r.get::<_, Option<String>>(2)?.as_deref().unwrap_or(""));
        if company.chars().count() < 3 {
            continue;
        }
        if !hay.contains(&format!(" {company} ")) && !site.contains(&company.replace(' ', "")) {
            continue;
        }
        let title = words(r.get::<_, Option<String>>(3)?.as_deref().unwrap_or(""));
        let title: BTreeSet<&str> = title.split(' ').collect();
        let telling = |w: &str| w.chars().count() > 3 || w.contains(['+', '#']);
        let hits = title
            .into_iter()
            .filter(|w| telling(w) && hay.contains(&format!(" {w} ")));
        found.push((hits.count(), r.get(1)?, r.get(0)?, company));
    }
    found.sort_by(|a, b| b.cmp(a));
    let Some(best) = found.first() else {
        return Ok((None, false));
    };
    let ambiguous = found.iter().any(|c| c.3 != best.3) || found.get(1).is_some_and(|c| c.0 == best.0);
    Ok((Some(best.2.clone()), ambiguous))
}

/// Keeps a message if it is job-related (or with `force`: the accounts of the other channels are for jobs only).
/// Returns its id, or None when it was skipped or is stored already.
pub fn store(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    m: &mut InMessage,
    owner: &HashSet<String>,
    force: bool,
) -> Result<Option<String>> {
    let id = m.id();
    let known = conn
        .query_row("SELECT 1 FROM messages WHERE id = ?", [&id], |_| Ok(()))
        .optional()?;
    if known.is_some() {
        return Ok(None);
    }
    let ic = &cfg.settings.inbox;
    m.outgoing |= owner.contains(&m.from_addr.to_lowercase());
    let mut conv = find_conversation(conn, m)?;
    if m.outgoing && conv.is_none() {
        return Ok(None); // the owner's own mail outside a tracked thread is not ours to read
    }
    // alerts feed postings, not conversations
    let alert = !m.outgoing && by_rules(m, &ic.alert_senders).is_some_and(|t| t.category == "job_alert");
    let new = conv.is_none() && !alert;
    let (app, ambiguous) = if new {
        link_application(conn, m)?
    } else {
        (None, false)
    };
    let senders = Senders {
        ats_domains: &ic.ats_domains,
        alert_senders: &ic.alert_senders,
        ignore: &ic.ignore_senders,
    };
    if !force && conv.is_none() && !is_job_related(m, &senders, app.is_some()) {
        return Ok(None);
    }
    let now = iso(clock.now());
    if new {
        let cid = conversation_id(m);
        let columns = [
            ("application_id", app.into()),
            ("channel", m.channel.clone().into()),
        ];
        let data = json!({"subject": m.subject, "counterpart": m.from_addr, "name": m.from_name,
                          "link_ambiguous": ambiguous});
        create(conn, clock, Entity::Conversation, &cid, "inbox", &columns, &data)?;
        conv = Some(cid);
    }
    let data = json!({"to": m.to, "in_reply_to": m.in_reply_to, "references": m.references,
                      "links": &m.links[..m.links.len().min(200)], "auto": m.auto,
                      "invites": &m.invites[..m.invites.len().min(3)]});
    conn.execute(
        "INSERT INTO messages(id, conversation_id, channel, direction, ext_id, thread_key, from_addr, from_name, \
         subject, ts, body, data_json, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            id,
            conv,
            m.channel,
            if m.outgoing { "out" } else { "in" },
            m.ext_id,
            m.thread_key,
            m.from_addr,
            m.from_name,
            m.subject,
            m.ts,
            m.text,
            dumps(&data),
            now
        ],
    )?;
    Ok(Some(id))
}

/// A row of `messages` as it is read back.
pub(super) struct Stored {
    pub id: String,
    pub conversation: Option<String>,
    pub category: Option<String>,
    pub data: Value,
    pub message: InMessage,
}

impl Stored {
    pub fn from_row(r: &Row) -> rusqlite::Result<Self> {
        let text =
            |name: &str| Ok::<_, rusqlite::Error>(r.get::<_, Option<String>>(name)?.unwrap_or_default());
        let data: Value = serde_json::from_str(&text("data_json")?).unwrap_or_default();
        let links = data["links"].as_array().into_iter().flatten();
        let part = |link: &Value, n: usize| link[n].as_str().unwrap_or("").to_owned();
        let message = InMessage {
            channel: r.get("channel")?,
            ext_id: r.get("ext_id")?,
            ts: r.get("ts")?,
            from_addr: text("from_addr")?,
            from_name: text("from_name")?,
            to: strings(&data["to"]),
            subject: text("subject")?,
            text: r.get("body")?,
            links: links.map(|l| (part(l, 0), part(l, 1))).collect(),
            in_reply_to: data["in_reply_to"].as_str().map(str::to_owned),
            references: strings(&data["references"]),
            thread_key: r.get("thread_key")?,
            outgoing: text("direction")? == "out",
            invites: strings(&data["invites"]),
            auto: data["auto"].as_bool().unwrap_or(false),
        };
        Ok(Self {
            id: r.get("id")?,
            conversation: r.get("conversation_id")?,
            category: r.get("category")?,
            data,
            message,
        })
    }
}

/// A JSON list of texts; anything else is empty.
pub(super) fn strings(v: &Value) -> Vec<String> {
    let items = v.as_array().into_iter().flatten();
    items.filter_map(Value::as_str).map(str::to_owned).collect()
}
