//! `/protect` and `/unprotect` (`services/protected.py`): they edit protected.yaml, mark the jobs and log an event. The
//! matching itself is `jobpipe_collect::protected::Pool`.

use std::path::Path;

use jiff::civil::Date;
use jobpipe_collect::posting::Posting;
use jobpipe_collect::protected::Pool;
use jobpipe_collect::text::norm_company;
use jobpipe_core::clock::Clock;
use jobpipe_core::config::{self, Protected, ProtectedEntry};
use jobpipe_core::events::{Event, record};
use jobpipe_core::pyjson::dumps;
use jobpipe_core::pystr::strip;
use jobpipe_core::{Error, Result};
use rusqlite::Connection;
use serde_json::{Value, json};

/// protected.yaml, in the config directory.
pub(crate) const FILE: &str = "protected.yaml";

/// Strings are written in double quotes, so that no YAML reader takes one for a date, a number or a yes.
fn quoted(value: &impl serde::Serialize) -> String {
    let mut out = String::new();
    for c in dumps(value).chars() {
        match c {
            '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{fffe}' | '\u{ffff}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn yaml(cfg: &Protected) -> String {
    if cfg.companies.is_empty() {
        return "companies: []\n".into();
    }
    let mut out = String::from("companies:\n");
    for e in &cfg.companies {
        out += &format!("- name: {}\n", quoted(&e.name));
        for (key, list) in [
            ("aliases", &e.aliases),
            ("domains", &e.domains),
            ("ats_tokens", &e.ats_tokens),
        ] {
            if !list.is_empty() {
                out += &format!("  {key}: {}\n", quoted(list));
            }
        }
        out += &format!("  reason: {}\n", quoted(&e.reason));
        if let Some(until) = &e.until {
            out += &format!("  until: {}\n", quoted(until));
        }
    }
    out
}

pub(crate) fn save(dir: &Path, cfg: &Protected) -> Result<()> {
    let tmp = dir.join(format!("{FILE}.tmp"));
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&tmp, yaml(cfg)))
        .and_then(|()| std::fs::rename(&tmp, dir.join(FILE)))
        .map_err(|e| Error::Config(format!("{FILE}: {e}")))
}

pub(crate) fn is_named(e: &ProtectedEntry, key: &str) -> bool {
    std::iter::once(&e.name)
        .chain(&e.aliases)
        .any(|n| norm_company(n) == key)
}

fn log(conn: &Connection, clock: &dyn Clock, key: &str, kind: &str, data: &Value) -> Result<()> {
    let event = Event {
        entity: "protected",
        entity_id: key,
        kind,
        actor: "owner",
        data: Some(data),
        ..Event::default()
    };
    record(conn, clock, &event)?;
    Ok(())
}

/// Adds a company and marks its live jobs. False when it was there already. `dir` holds protected.yaml.
pub fn protect(dir: &Path, conn: &Connection, clock: &dyn Clock, today: Date, name: &str) -> Result<bool> {
    let mut cfg: Protected = config::read(dir, FILE)?;
    let key = norm_company(name);
    if cfg.companies.iter().any(|e| is_named(e, &key)) {
        return Ok(false);
    }
    cfg.companies.push(ProtectedEntry {
        name: strip(name).to_owned(),
        aliases: Vec::new(),
        domains: Vec::new(),
        ats_tokens: Vec::new(),
        reason: "manual".into(),
        until: None,
    });
    let pool = Pool::new(&cfg, today)?;
    save(dir, &cfg)?;
    mark_jobs(conn, &pool)?;
    log(
        conn,
        clock,
        &key,
        "added",
        &json!({"name": name, "reason": "manual"}),
    )?;
    Ok(true)
}

/// Takes a company off the list, and the mark off the jobs nothing else on the list protects.
pub fn unprotect(dir: &Path, conn: &Connection, clock: &dyn Clock, today: Date, name: &str) -> Result<bool> {
    let mut cfg: Protected = config::read(dir, FILE)?;
    let (key, before) = (norm_company(name), cfg.companies.len());
    cfg.companies.retain(|e| !is_named(e, &key));
    if cfg.companies.len() == before {
        return Ok(false);
    }
    let pool = Pool::new(&cfg, today)?;
    save(dir, &cfg)?;
    unmark_jobs(conn, &pool)?;
    log(conn, clock, &key, "removed", &json!({"name": name}))?;
    Ok(true)
}

/// Clears `jobs.protected` where no entry of the pool holds any more.
pub fn unmark_jobs(conn: &Connection, pool: &Pool) -> Result<()> {
    let sql = "SELECT id, company, url, source FROM jobs WHERE protected = 1";
    for (id, job) in postings(conn, sql)? {
        if pool.find(&job).is_none() {
            conn.execute("UPDATE jobs SET protected = 0 WHERE id = ?", [id])?;
        }
    }
    Ok(())
}

/// Sets `jobs.protected` for every live job that matches the pool. Returns how many changed.
pub fn mark_jobs(conn: &Connection, pool: &Pool) -> Result<usize> {
    let sql = "SELECT id, company, url, source FROM jobs WHERE protected = 0 AND state NOT IN ('dropped', 'closed')";
    let mut n = 0;
    for (id, job) in postings(conn, sql)? {
        if pool.find(&job).is_some() {
            conn.execute("UPDATE jobs SET protected = 1 WHERE id = ?", [id])?;
            n += 1;
        }
    }
    Ok(n)
}

/// What the pool looks at, by job id.
fn postings(conn: &Connection, sql: &str) -> Result<Vec<(String, Posting)>> {
    let mut q = conn.prepare(sql)?;
    let rows = q.query_map([], |r| {
        let text =
            |i: usize| -> rusqlite::Result<String> { Ok(r.get::<_, Option<String>>(i)?.unwrap_or_default()) };
        let id: String = r.get(0)?;
        let job = Posting {
            source_job_id: id.split_once(':').map_or(&*id, |(_, rest)| rest).to_owned(),
            company: text(1)?,
            url: text(2)?,
            source: text(3)?,
            ..Posting::default()
        };
        Ok((id, job))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_reads_back_as_it_was() {
        let odd = |s: &str| s.to_owned();
        let cfg = Protected {
            companies: vec![
                ProtectedEntry {
                    name: odd("2026-01-01"),
                    aliases: vec![odd("yes"), odd("a: \"b\" # \\c"), odd("Ёлка\u{2028}\u{85}\n🛡")],
                    domains: vec![odd("x.example")],
                    ats_tokens: vec![odd("007")],
                    reason: odd("null"),
                    until: Some(odd("2030-01-01")),
                },
                ProtectedEntry {
                    name: odd("- Acme"),
                    aliases: vec![],
                    domains: vec![],
                    ats_tokens: vec![],
                    reason: odd("manual"),
                    until: None,
                },
            ],
        };
        let dir = std::env::temp_dir().join(format!("jobpipe-protect-{}", std::process::id()));
        for cfg in [cfg, Protected::default()] {
            save(&dir, &cfg).unwrap();
            let back: Protected = config::read(&dir, FILE).unwrap();
            assert_eq!(format!("{back:?}"), format!("{cfg:?}"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
