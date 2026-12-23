//! `jobpipe funnel` and `jobpipe jobs regate` (`services/funnel.py`): which kind of application gets answers, counted
//! from the local database only, and the old shortlist under the hard gates.
//!
//! Per group: sent, answered by a person, rejected, silent, and confirmed (the company's side shows it arrived). A low
//! confirmed share means the submits themselves fail. `submit_unknown` is not counted as sent; it has its own line.

use std::collections::{BTreeMap, HashSet};

use jiff::civil::DateTime;
use jobpipe_collect::prefilter::Prefilter;
use jobpipe_collect::source::truthy;
use jobpipe_collect::text::required_years;
use jobpipe_core::Result;
use jobpipe_core::clock::Clock;
use jobpipe_core::config::Config;
use jobpipe_core::events::transition;
use jobpipe_core::pystr::head;
use jobpipe_core::states::Entity;
use jobpipe_services::label::gate;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::limits::platform_of;

pub const DIMENSIONS: [&str; 10] = [
    "platform", "track", "level", "legal", "years", "score", "age", "variant", "country", "delivery",
];

/// A number as a range: `0-3 d`, `9-11`, `31+ d`; `?` when it is not known.
fn band(v: Option<i64>, edges: &[i64], unit: &str) -> String {
    let Some(v) = v else { return "?".into() };
    let mut low = 0;
    for edge in edges {
        if v < *edge {
            return if low == edge - 1 {
                format!("{low}{unit}")
            } else {
                format!("{low}-{}{unit}", edge - 1)
            };
        }
        low = *edge;
    }
    format!("{low}+{unit}")
}

/// `confirmed` when the company's side shows that a sent application arrived: a mail about it, a reply or a rejection.
pub fn delivery(state: &str, acked: bool) -> &'static str {
    if acked
        || matches!(
            state,
            "replied" | "screening" | "interview" | "offer" | "rejected"
        )
    {
        "confirmed"
    } else {
        "unconfirmed"
    }
}

/// Applications whose submit has an unknown outcome: reported apart, never counted as sent.
pub fn submit_unknown(conn: &Connection) -> Result<i64> {
    let sql = "SELECT COUNT(*) FROM applications WHERE state = 'submit_unknown'";
    Ok(conn.query_row(sql, [], |r| r.get(0))?)
}

/// Microseconds since 1970. A time without an offset counts as UTC, which is what `events.ts` is in.
fn micros(s: &str) -> Option<i64> {
    if let Ok(t) = s.parse::<jiff::Timestamp>() {
        return Some(t.as_microsecond());
    }
    let t: DateTime = s.parse().ok()?;
    let there = t.to_zoned_datetime(jiff::tz::TimeZone::UTC).ok()?;
    Some(there.timestamp().as_microsecond())
}

/// Whole days from the posting to the submit.
fn age_days(posted: Option<&str>, sent: Option<&str>) -> Option<i64> {
    let (posted, sent) = (micros(posted?)?, micros(sent?)?);
    Some((sent - posted).div_euclid(86_400_000_000).max(0))
}

/// A sent application with what the dimensions look at.
struct Row {
    state: String,
    acked: bool,
    platform: Option<&'static str>,
    country: String,
    posted: Option<String>,
    sent: Option<String>,
    label: Value,
    years: Option<i64>,
}

/// The years a posting asks for: from the labeling, else read from the description.
fn years(known: Option<i64>, description: Option<&str>) -> Option<i64> {
    known.or_else(|| description.and_then(required_years))
}

fn rows(conn: &Connection) -> Result<Vec<Row>> {
    // an "application received" mail in the conversation
    let acked: HashSet<String> = conn
        .prepare(
            "SELECT DISTINCT c.application_id FROM messages m JOIN conversations c ON c.id = m.conversation_id \
             WHERE m.category = 'ack' AND c.application_id IS NOT NULL",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut q = conn.prepare(
        "SELECT a.id, a.state, j.url, j.source, j.country, j.posted_at, json_extract(j.data_json, '$.label'), \
         json_extract(j.data_json, '$.req_years'), CASE WHEN json_extract(j.data_json, '$.req_years') IS NULL \
         THEN json_extract(j.data_json, '$.description') END, (SELECT MIN(ts) FROM events WHERE entity = \
         'application' AND entity_id = a.id AND to_state IN ('submitting', 'applied')) \
         FROM applications a JOIN jobs j ON j.id = a.job_id WHERE a.state IN ('applied', 'replied', 'screening', \
         'interview', 'offer', 'rejected', 'ghosted')",
    )?;
    let rows = q.query_map([], |r| {
        let text = |i: usize| r.get::<_, Option<String>>(i);
        let id: String = r.get(0)?;
        Ok(Row {
            state: r.get(1)?,
            acked: acked.contains(&id),
            platform: platform_of(&text(2)?.unwrap_or_default(), text(3)?.as_deref()),
            country: text(4)?.unwrap_or_default(),
            posted: text(5)?,
            sent: text(9)?,
            label: text(6)?
                .and_then(|l| serde_json::from_str(&l).ok())
                .unwrap_or_default(),
            years: years(r.get(7)?, text(8)?.as_deref()),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The group of an application in one of [`DIMENSIONS`].
fn group(dim: &str, r: &Row) -> String {
    let word = |key: &str| match r.label[key].as_str() {
        None | Some("") => "?".to_owned(),
        Some(w) => w.to_owned(),
    };
    match dim {
        "platform" => r.platform.unwrap_or("?").to_owned(),
        "variant" => word("resume_variant"),
        "legal" => band(r.label["breakdown"]["legal"].as_i64(), &[9, 12, 16, 22], ""),
        "score" => band(r.label["score"].as_i64(), &[50, 60, 70, 80], ""),
        "years" if r.years.is_none() => "none".to_owned(),
        "years" => band(r.years, &[3, 4, 5, 7], " y"),
        "age" => band(
            age_days(r.posted.as_deref(), r.sent.as_deref()),
            &[4, 8, 15, 31],
            " d",
        ),
        "country" if r.country.is_empty() => "?".to_owned(),
        "country" => r.country.to_uppercase(),
        "delivery" => delivery(&r.state, r.acked).to_owned(),
        _ => word(dim),
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Group {
    pub sent: i64,
    pub answered: i64,
    pub rejected: i64,
    pub silent: i64,
    pub confirmed: i64,
}

/// Per dimension its groups, in the order they were met.
pub type Funnel = Vec<(&'static str, Vec<(String, Group)>)>;

pub fn funnel(conn: &Connection) -> Result<Funnel> {
    let rows = rows(conn)?;
    let of = |dim: &'static str| {
        let mut groups: Vec<(String, Group)> = Vec::new();
        for r in &rows {
            let key = group(dim, r);
            let at = groups.iter().position(|(k, _)| *k == key).unwrap_or_else(|| {
                groups.push((key, Group::default()));
                groups.len() - 1
            });
            let g = &mut groups[at].1;
            g.sent += 1;
            g.confirmed += i64::from(delivery(&r.state, r.acked) == "confirmed");
            *match r.state.as_str() {
                "replied" | "screening" | "interview" | "offer" => &mut g.answered,
                "rejected" => &mut g.rejected,
                _ => &mut g.silent,
            } += 1;
        }
        (dim, groups)
    };
    Ok(DIMENSIONS.into_iter().map(of).collect())
}

pub fn render(result: &Funnel, unknown: i64) -> String {
    let first = result.first().map_or(&[][..], |(_, groups)| groups);
    let total: i64 = first.iter().map(|(_, g)| g.sent).sum();
    let confirmed: i64 = first.iter().map(|(_, g)| g.confirmed).sum();
    let mut lines = vec![
        format!("sent applications: {total} (answer = a reply from a person, screening, interview or offer)"),
        format!(
            "delivery confirmed: {confirmed} of {total} sent (an \"application received\" mail, a reply or a rejection)"
        ),
        format!(
            "submit_unknown: {unknown} (the worker could not tell whether the submit went through; not counted above)"
        ),
    ];
    for (dim, groups) in result {
        lines.push(format!("\n{dim}"));
        lines.push(format!(
            "  {:14} {:>5} {:>7} {:>7} {:>7} {:>9}",
            "group", "sent", "answer", "reject", "silent", "confirmed"
        ));
        let mut groups: Vec<_> = groups.iter().collect();
        groups.sort_by_key(|(_, g)| std::cmp::Reverse(g.sent));
        for (key, g) in groups {
            let percent = format!("{:.0}%", 100.0 * g.answered as f64 / g.sent as f64);
            lines.push(format!(
                "  {:14} {:5} {:4} {percent:>3} {:6} {:7} {:9}",
                head(key, 14),
                g.sent,
                g.answered,
                g.rejected,
                g.silent,
                g.confirmed
            ));
        }
    }
    lines.join("\n")
}

#[derive(Debug, Default, PartialEq)]
pub struct Regated {
    pub checked: usize,
    pub skipped: usize,
    /// How many per kind of gate.
    pub reasons: BTreeMap<String, usize>,
}

/// Moves shortlisted jobs that fail a gate, have no application and are not protected to `skipped`, with the gate in
/// the label. `dry_run` only counts.
pub fn regate(conn: &Connection, clock: &dyn Clock, cfg: &Config, dry_run: bool) -> Result<Regated> {
    let filter = Prefilter::new(&cfg.filters, &cfg.policy.work_authorized_countries)?;
    let jobs = conn
        .prepare(
            "SELECT id, COALESCE(title, '') || char(10) || COALESCE(company, ''), \
             json_extract(data_json, '$.label'), json_extract(data_json, '$.req_years') FROM jobs j \
             WHERE state = 'shortlisted' AND protected = 0 \
             AND NOT EXISTS (SELECT 1 FROM applications a WHERE a.job_id = j.id AND a.state != 'withdrawn')",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<Vec<(String, String, Option<String>, Option<i64>)>>>()?;
    let mut out = Regated::default();
    for (id, name, label, known) in jobs {
        let label: Value = label
            .and_then(|l| serde_json::from_str(&l).ok())
            .unwrap_or_default();
        let Some(label) = label
            .as_object()
            .filter(|l| l.get("breakdown").is_some_and(truthy))
        else {
            continue;
        };
        out.checked += 1;
        let mut reason = gate(label, &cfg.settings.label);
        if reason.is_none()
            && let Some(most) = cfg.filters.max_required_years
        {
            let sql = "SELECT json_extract(data_json, '$.description') FROM jobs WHERE id = ?";
            let text: Option<String> = match known {
                Some(_) => None,
                None => conn.query_row(sql, [&id], |r| r.get(0))?,
            };
            reason = years(known, text.as_deref())
                .filter(|y| *y > most && !filter.years_excepted(&name))
                .map(|y| format!("years:{y}"));
        }
        let Some(reason) = reason else { continue };
        let kind = reason.split(':').next().unwrap_or_default();
        *out.reasons.entry(kind.to_owned()).or_default() += 1;
        out.skipped += 1;
        if dry_run {
            continue;
        }
        conn.execute(
            "UPDATE jobs SET data_json = json_set(data_json, '$.label.gate', ?) WHERE id = ?",
            params![reason, id],
        )?;
        let (from, data) = (Some("shortlisted"), json!({"gate": reason}));
        transition(
            conn,
            clock,
            Entity::Job,
            &id,
            "skipped",
            from,
            "regate",
            Some(&data),
        )?;
    }
    Ok(out)
}
