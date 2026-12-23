//! `run digest` (`services/digest.py`): every job that passed the prefilter and was never sent before, once a day.
//! A job is marked `digested_at` only after every message was delivered, so a failed send is repeated by the next
//! digest and no job is sent twice.

use jobpipe_collect::text::norm_company;
use jobpipe_core::Result;
use jobpipe_core::clock::{Clock, iso, local};
use jobpipe_core::control::{get_flag, set_flag};
use jobpipe_core::db::tx;
use jobpipe_core::notifier::{Notifier, is_muted};
use jobpipe_core::pystr::{head, squeeze};
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::failures;

const LAST_DIGEST: &str = "digest.last_at";
const MAX_MESSAGE: usize = 3800;

pub struct Digest {
    pub messages: Vec<String>,
    pub job_ids: Vec<String>,
    /// The failures summary in it looked up to here (ADR 0038).
    pub failed_until: String,
}

/// What the digest shows of a job. The descriptions stay in the database.
struct Item {
    id: String,
    company: String,
    title: String,
    url: String,
    /// The location, else the country.
    place: String,
    visa: &'static str,
    remote: bool,
    salary: String,
    /// The label's score and track.
    label: Option<(i64, String)>,
    rank: (i64, String),
}

fn visa(v: Option<&str>) -> Option<&'static str> {
    match v {
        Some("explicit") => Some("explicit"),
        Some("relocation_only") => Some("relocation_only"),
        Some("no") => Some("no"),
        _ => None,
    }
}

fn items(conn: &Connection) -> Result<Vec<Item>> {
    let mut q = conn.prepare(
        "SELECT id, company, title, url, location, country, kind, posted_at, \
         json_object('visa', json_extract(data_json, '$.visa'), 'remote', json_extract(data_json, '$.remote'), \
         'salary', json_extract(data_json, '$.salary'), 'score', json_extract(data_json, '$.label.score'), \
         'track', json_extract(data_json, '$.label.track'), 'label_visa', json_extract(data_json, '$.label.visa')) \
         FROM jobs WHERE state IN ('prefiltered', 'labeled', 'shortlisted') AND digested_at IS NULL",
    )?;
    let mut rows = q.query([])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let text = |i| -> rusqlite::Result<String> { Ok(r.get::<_, Option<String>>(i)?.unwrap_or_default()) };
        let sig: Value = serde_json::from_str(&text(8)?).unwrap_or_default();
        let (title, location, country, kind) = (text(2)?, text(4)?, text(5)?, text(6)?);
        let own = visa(sig["visa"].as_str());
        let remote = sig["remote"] == "remote";
        let score = sig["score"].as_f64().map(|s| s as i64);
        // a labeled job ranks by its score, above every unlabeled one
        let rank = score.map_or_else(
            || {
                let points = match own {
                    Some("explicit") => 4,
                    Some("relocation_only") => 2,
                    _ => 0,
                };
                points
                    + if remote { 2 } else { 0 }
                    + if country == "KZ" { 2 } else { 0 }
                    + i64::from(kind == "ats")
                    + if title.to_lowercase().contains("c++") {
                        2
                    } else {
                        0
                    }
            },
            |s| 1000 + s,
        );
        out.push(Item {
            id: r.get(0)?,
            company: text(1)?,
            title,
            url: text(3)?,
            place: if location.is_empty() { country } else { location },
            visa: visa(sig["label_visa"].as_str()).or(own).unwrap_or(""),
            remote,
            salary: match &sig["salary"] {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                other => other.to_string(),
            },
            label: score.map(|s| (s, sig["track"].as_str().unwrap_or("").to_owned())),
            rank: (rank, text(7)?),
        });
    }
    out.sort_by(|a, b| b.rank.cmp(&a.rank));
    Ok(out)
}

fn joined(parts: &[&str], by: &str) -> String {
    let full: Vec<&str> = parts.iter().filter(|p| !p.is_empty()).copied().collect();
    full.join(by)
}

/// `group`: the best copy of a role, then its copies in other places.
fn line(group: &[&Item]) -> String {
    let first = group[0];
    let label = first.label.as_ref().map_or(String::new(), |(score, track)| {
        format!("{score}/100 {track}").trim().to_owned()
    });
    let visa = match first.visa {
        "explicit" => "виза ✓",
        "relocation_only" => "релокация",
        _ => "",
    };
    let meta = joined(
        &[
            head(&first.place, 50),
            &label,
            visa,
            if first.remote { "remote" } else { "" },
            head(&first.salary, 40),
        ],
        " · ",
    );
    let mut out = format!("• {}", joined(&[&first.company, &first.title], " — "));
    if !meta.is_empty() {
        out += &format!("\n  {meta}");
    }
    let also = &group[1..];
    if !also.is_empty() {
        let name = |i: &&Item| {
            if i.place.is_empty() {
                "?".to_owned()
            } else {
                head(&i.place, 30).to_owned()
            }
        };
        let shown: Vec<String> = also.iter().take(6).map(name).collect();
        let more = if also.len() > 6 { "…" } else { "" };
        out += &format!("\n  ещё {}: {}{more}", also.len(), shown.join(", "));
    }
    format!("{out}\n  {}", first.url)
}

/// One entry per company and title, in the order of the best copy.
fn grouped(items: &[Item]) -> Vec<Vec<&Item>> {
    let mut at = std::collections::HashMap::new();
    let mut out: Vec<Vec<&Item>> = Vec::new();
    for item in items {
        let company = norm_company(&item.company);
        let company = if company.is_empty() {
            item.id.clone()
        } else {
            company
        };
        let key = (company, squeeze(&item.title.to_lowercase()));
        let i = *at.entry(key).or_insert(out.len());
        if i == out.len() {
            out.push(Vec::new());
        }
        out[i].push(item);
    }
    out
}

/// How the funnel moved since the last digest, what waits for the owner, and the rejections by platform.
fn metrics(conn: &Connection, since: &str) -> Result<String> {
    let names = [
        ("applied", "подано"),
        ("replied", "ответили"),
        ("screening", "скрининг"),
        ("interview", "интервью"),
        ("offer", "оффер"),
        ("rejected", "отказ"),
        ("ghosted", "тишина"),
    ];
    let count = |sql: &str, args: &[&str]| -> Result<i64> {
        Ok(conn
            .prepare_cached(sql)?
            .query_row(rusqlite::params_from_iter(args), |r| r.get(0))?)
    };
    let mut parts = Vec::new();
    for (state, name) in names {
        let n = count(
            "SELECT COUNT(*) FROM events WHERE entity = 'application' AND kind = 'transition' AND ts >= ? \
             AND to_state = ?",
            &[since, state],
        )?;
        if n > 0 {
            parts.push(format!("{name} {n}"));
        }
    }
    let waiting = count(
        "SELECT COUNT(*) FROM applications WHERE state IN ('awaiting_approval', 'submit_unknown', 'apply_failed')",
        &[],
    )?;
    let drafts = count(
        "SELECT COUNT(*) FROM conversations WHERE state = 'draft_ready'",
        &[],
    )?;
    if waiting + drafts > 0 {
        parts.push(format!("ждут тебя: заявок {waiting}, ответов {drafts}"));
    }
    let mut out = Vec::new();
    if !parts.is_empty() {
        out.push(format!("Воронка: {}", parts.join(", ")));
    }
    let mut q = conn.prepare(
        "SELECT CASE WHEN entity_id LIKE 'app:%' THEN substr(entity_id, 5, instr(substr(entity_id, 5), ':') - 1) \
         ELSE '?' END p, COUNT(*) FROM events WHERE entity = 'application' AND kind = 'transition' \
         AND to_state = 'rejected' AND ts >= ? GROUP BY p ORDER BY 2 DESC",
    )?;
    let platforms = q
        .query_map([since], |r| {
            Ok(format!("{} {}", r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !platforms.is_empty() {
        out.push(format!("Отказы по площадкам: {}", platforms.join(", ")));
    }
    Ok(out.join("\n"))
}

pub fn build(conn: &Connection, clock: &dyn Clock, tz: &str, max_items: usize) -> Result<Digest> {
    let items = items(conn)?;
    let last = get_flag(conn, LAST_DIGEST)?.filter(|v| !v.is_empty());
    let since = last.unwrap_or_else(|| "0000".into());
    let (fetched, new, dropped): (i64, i64, i64) = conn.query_row(
        "SELECT COALESCE(SUM(fetched),0), COALESCE(SUM(new),0), COALESCE(SUM(dropped),0) FROM source_runs \
         WHERE started_at >= ?",
        [&since],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let day = local(clock.now(), tz)?.strftime("%d.%m").to_string();
    let mut header = format!(
        "Дайджест {day}: {} новых вакансий после фильтра (получено {fetched}, новых {new}, отсеяно {dropped}).",
        items.len()
    );
    let moved = metrics(conn, &since)?;
    if !moved.is_empty() {
        header += &format!("\n{moved}");
    }
    let failed_until = iso(clock.now());
    if let Some(failed) = failures::summary(conn, &failures::window_start(conn, clock)?, &failed_until)? {
        header += &format!("\n{failed}");
    }
    let mut q = conn.prepare(
        "SELECT s.source, s.status FROM source_runs s JOIN (SELECT source, MAX(id) id FROM source_runs \
         GROUP BY source) m ON m.id = s.id WHERE s.status NOT IN ('ok', 'skipped') ORDER BY s.source",
    )?;
    let unhealthy = q
        .query_map([], |r| {
            Ok(format!("{} ({})", r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !unhealthy.is_empty() {
        header += &format!("\nИсточники с проблемами: {}", unhealthy.join(", "));
    }
    let groups = grouped(&items);
    let mut lines: Vec<String> = groups.iter().take(max_items).map(|g| line(g)).collect();
    if groups.len() > max_items {
        let rest: usize = groups[max_items..].iter().map(Vec::len).sum();
        lines.push(format!(
            "…и ещё {rest} с меньшим приоритетом (разметка в S2 отберёт лучшие)."
        ));
    }
    if items.is_empty() {
        lines.push("Новых вакансий нет.".into());
    }
    let (mut messages, mut current) = (Vec::new(), header);
    let mut length = current.chars().count();
    for line in lines {
        let n = line.chars().count();
        if length + n + 2 > MAX_MESSAGE {
            messages.push(std::mem::replace(&mut current, line));
            length = n;
        } else {
            current += &format!("\n\n{line}");
            length += n + 2;
        }
    }
    messages.push(current);
    Ok(Digest {
        messages,
        job_ids: items.into_iter().map(|i| i.id).collect(),
        failed_until,
    })
}

/// Builds and sends. None when a message was not delivered, or while the owner asked for quiet (ADR 0037): a held
/// digest would count as delivered and reach him as one line.
pub fn send(
    conn: &Connection,
    clock: &dyn Clock,
    notifier: &dyn Notifier,
    tz: &str,
    max_items: usize,
) -> Result<Option<Digest>> {
    if is_muted(conn, clock)? {
        return Ok(None);
    }
    let d = build(conn, clock, tz, max_items)?;
    for (i, m) in d.messages.iter().enumerate() {
        if !notifier.send(m, i > 0) {
            return Ok(None);
        }
    }
    let now = iso(clock.now());
    tx(conn, |c| {
        let mut mark = c.prepare("UPDATE jobs SET digested_at = ? WHERE id = ?")?;
        for id in &d.job_ids {
            mark.execute(params![now, id])?;
        }
        Ok(())
    })?;
    set_flag(conn, clock, LAST_DIGEST, &now, "digest")?;
    failures::mark_reported(conn, clock, &d.failed_until)?;
    Ok(Some(d))
}
