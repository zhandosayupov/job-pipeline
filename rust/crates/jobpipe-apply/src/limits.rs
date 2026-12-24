//! Where an application goes and whether it may go now (`services/apply.py`): the platform, the companies' own limits,
//! hosts that refuse us, and what waits for the owner.

use std::path::Path;

use jiff::Timestamp;
use jobpipe_core::clock::{Clock, day_start, iso, shift};
use jobpipe_core::config::{CompanyCap, Config, Level, Policy};
use jobpipe_core::control::{get_flag, set_flag};
use jobpipe_core::http::hostname;
use jobpipe_core::pystr::strip;
use jobpipe_core::{Error, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::app_data::AppData;

const DAY: f64 = 86400.0;

/// The worker's `captcha_kind` as a name for a message; empty when it could not tell.
pub fn captcha_name(kind: Option<&str>) -> &'static str {
    match kind.unwrap_or("") {
        "hcaptcha" => "hCaptcha",
        "recaptcha" => "Google reCAPTCHA",
        "turnstile" => "Cloudflare Turnstile",
        "cloudflare" => "Cloudflare",
        "smartcaptcha" => "Yandex SmartCaptcha",
        "arkose" => "Arkose",
        "geetest" => "GeeTest",
        "datadome" => "DataDome",
        "perimeterx" => "PerimeterX",
        _ => "",
    }
}

/// Which applier opens the site. Whole domain labels only: a lookalike host is just a site. None without a host.
pub fn platform_of(url: &str, source: Option<&str>) -> Option<&'static str> {
    let host = hostname(url);
    let on = |domain: &str| {
        let sub = host.as_deref().and_then(|h| h.strip_suffix(domain));
        sub.is_some_and(|s| s.is_empty() || s.ends_with('.'))
    };
    if on("greenhouse.io") {
        return Some("greenhouse");
    }
    if on("jobs.lever.co") {
        return Some("lever");
    }
    if on("ashbyhq.com") {
        return Some("ashby");
    }
    if on("hh.kz") || on("hh.ru") {
        return Some("hh");
    }
    match source {
        Some("greenhouse") => Some("greenhouse"),
        Some("lever") => Some("lever"),
        Some("ashby") => Some("ashby"),
        // the worker follows the page's "Apply" link in the owner's browser
        _ => host.map(|_| "generic"),
    }
}

/// Where the worker opens the form. A Greenhouse job often points at the employer's careers page, which embeds the
/// form and can be slow or blocked: Greenhouse's own embed always serves the form itself.
pub fn form_url(id: &str, source: Option<&str>, url: &str) -> String {
    let rest = id.split_once(':').map_or(id, |(_, rest)| rest);
    if source == Some("greenhouse")
        && let Some((board, job)) = rest.split_once(':')
        && !board.is_empty()
        && !job.is_empty()
        && job.bytes().all(|b| b.is_ascii_digit())
    {
        return format!("https://job-boards.greenhouse.io/embed/job_app?for={board}&token={job}");
    }
    url.to_owned()
}

/// The autonomy level of `apply`: L1 when the policy does not name it.
pub fn policy_level(policy: &Policy) -> Level {
    policy.autonomy.get("apply").copied().unwrap_or(Level::L1)
}

/// The key a submit reserves in `side_effects`.
pub fn side_effect_key(conn: &Connection, app_id: &str) -> Result<String> {
    conn.query_row(
        "SELECT idempotency_key FROM applications WHERE id = ?",
        [app_id],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| Error::NotFound(app_id.to_owned()))
}

// --- the companies' own limits ---------------------------------------------------------------------------------

/// A company as the limits compare it. Not SQLite's lower(), which leaves Cyrillic alone.
pub fn company_key(company: Option<&str>) -> String {
    strip(company.unwrap_or("")).to_lowercase()
}

/// The company's own limit, else `default`, which is for every named company.
pub fn company_cap(policy: &Policy, company: Option<&str>) -> Option<CompanyCap> {
    let caps = &policy.company_caps;
    let named = company.is_some_and(|c| !c.is_empty());
    caps.get(&company_key(company))
        .or_else(|| caps.get("default").filter(|_| named))
        .copied()
}

/// An application that went out.
#[derive(Debug, Clone, PartialEq)]
pub struct Sent {
    /// See [`company_key`].
    pub company: String,
    pub app_id: String,
    /// When it was first sent. A later change of its state does not move it.
    pub at: String,
}

/// Every sent application, in two queries. Read it once for a list of companies: a query per company took 10 s on the
/// VM. Do not keep it past a change of an application.
pub fn sent_rows(conn: &Connection) -> Result<Vec<Sent>> {
    let mut q = conn.prepare(
        "SELECT j.company, a.id, COALESCE(f.ts, a.updated_at) FROM applications a JOIN jobs j ON j.id = a.job_id \
         LEFT JOIN (SELECT entity_id, MIN(ts) AS ts FROM events WHERE entity = 'application' \
         AND to_state IN ('submitting', 'applied') GROUP BY entity_id) f ON f.entity_id = a.id \
         WHERE a.state IN ('submitting', 'submit_unknown', 'applied', 'replied', 'screening', 'interview', 'offer', \
         'rejected', 'ghosted')",
    )?;
    let rows = q.query_map([], |r| {
        Ok(Sent {
            company: company_key(r.get::<_, Option<String>>(0)?.as_deref()),
            app_id: r.get(1)?,
            at: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Applications the company still takes in its window, `except_app` not counted. None without a limit. The window runs
/// from when each one was sent: a rejection must not push the cooldown out.
pub fn slots_left(
    sent: &[Sent],
    now: Timestamp,
    policy: &Policy,
    company: Option<&str>,
    except_app: &str,
) -> Option<i64> {
    let cap = company_cap(policy, company)?;
    let since = iso(shift(now, -DAY * cap.days as f64));
    let name = company_key(company);
    let used = sent
        .iter()
        .filter(|s| s.company == name && s.app_id != except_app && s.at >= since)
        .count();
    Some(cap.max - i64::try_from(used).unwrap_or(i64::MAX))
}

/// False when the slots of the job's company are used, or when better scored applications wait for those left.
pub fn cap_allows(conn: &Connection, clock: &dyn Clock, policy: &Policy, app_id: &str) -> Result<bool> {
    let company: Option<String> = conn
        .query_row(
            "SELECT j.company FROM jobs j JOIN applications a ON a.job_id = j.id WHERE a.id = ?",
            [app_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| Error::NotFound(app_id.to_owned()))?;
    let company = company.as_deref();
    if company_cap(policy, company).is_none() {
        return Ok(true);
    }
    let left = slots_left(&sent_rows(conn)?, clock.now(), policy, company, app_id).unwrap_or(0);
    let Some(left) = usize::try_from(left).ok().filter(|n| *n > 0) else {
        return Ok(false);
    };
    let name = company_key(company);
    let mut q = conn.prepare(
        "SELECT a.id, j.company FROM applications a JOIN jobs j ON j.id = a.job_id \
         WHERE a.state IN ('draft', 'tailoring', 'ready', 'filling', 'awaiting_approval') \
         ORDER BY CAST(COALESCE(json_extract(j.data_json, '$.label.score'), 0) AS INTEGER) DESC, a.created_at",
    )?;
    let waiting = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, Option<String>)>>>()?;
    Ok(waiting
        .iter()
        .filter(|(_, c)| company_key(c.as_deref()) == name)
        .take(left)
        .any(|(id, _)| id == app_id))
}

/// Applications sent on a platform since the owner's midnight, for the daily cap.
pub fn applied_today(conn: &Connection, clock: &dyn Clock, cfg: &Config, platform: &str) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(DISTINCT a.id) FROM events e JOIN applications a ON a.id = e.entity_id \
         WHERE e.entity = 'application' AND e.to_state = 'submitting' AND e.ts >= ? \
         AND json_extract(a.data_json, '$.platform') = ?",
        params![iso(day_start(clock.now(), &cfg.settings.timezone)?), platform],
        |r| r.get(0),
    )?)
}

// --- workers and hosts -----------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Worker {
    pub id: String,
    pub online: bool,
    pub last_seen: String,
}

/// A worker is online when it was heard within three minutes.
pub fn workers_status(conn: &Connection, clock: &dyn Clock) -> Result<Vec<Worker>> {
    let cutoff = iso(shift(clock.now(), -180.0));
    let mut q = conn.prepare("SELECT id, last_seen FROM workers ORDER BY id")?;
    let rows = q.query_map([], |r| {
        let last_seen: String = r.get(1)?;
        Ok(Worker {
            id: r.get(0)?,
            online: last_seen >= cutoff,
            last_seen,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Refusals by one host within a day after which it is left alone. One is often a hiccup.
pub(crate) const BLOCK_HOST_AFTER: i64 = 3;

/// The refusals of a host in the day that began with the first one: (its start, count). The flag is `start|count`.
fn refusals(conn: &Connection, clock: &dyn Clock, host: &str) -> Result<Option<(String, i64)>> {
    let flag = get_flag(conn, &format!("blocked.hits.{host}"))?.unwrap_or_default();
    let day_ago = iso(shift(clock.now(), -DAY));
    Ok(flag
        .split_once('|')
        .and_then(|(since, n)| Some((since.to_owned(), n.parse().ok()?)))
        .filter(|(since, _)| *since >= day_ago))
}

/// Counts one refusal (403, 429, a bot wall) by a host and returns the count of the day.
pub fn note_refusal(conn: &Connection, clock: &dyn Clock, host: &str) -> Result<i64> {
    let (since, n) = refusals(conn, clock, host)?.unwrap_or_else(|| (iso(clock.now()), 0));
    let flag = format!("blocked.hits.{host}");
    set_flag(conn, clock, &flag, &format!("{since}|{}", n + 1), "apply")?;
    Ok(n + 1)
}

/// A refusal stops the platform (CLAUDE.md): after the third one in a day nothing else is sent to that host.
pub fn host_paused(conn: &Connection, clock: &dyn Clock, host: &str) -> Result<bool> {
    if host.is_empty() {
        return Ok(false);
    }
    Ok(refusals(conn, clock, host)?.is_some_and(|(_, n)| n >= BLOCK_HOST_AFTER))
}

// --- /pending: what waits for the owner ------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub rowid: i64,
    pub id: String,
    pub state: String,
    pub data_json: String,
    pub company: Option<String>,
    pub title: Option<String>,
    pub url: Option<String>,
}

/// Applications that wait for Approve, that went out with no confirmation seen, or that failed three times. Oldest
/// first; «Позже» moves one to the end.
pub fn pending_rows(conn: &Connection) -> Result<Vec<Pending>> {
    let mut q = conn.prepare(
        "SELECT a.rowid, a.id, a.state, a.data_json, j.company, j.title, j.url FROM applications a \
         JOIN jobs j ON j.id = a.job_id WHERE (a.state IN ('awaiting_approval', 'submit_unknown') OR (a.state = \
         'apply_failed' AND json_extract(a.data_json, '$.owner_manual'))) \
         ORDER BY COALESCE(json_extract(a.data_json, '$.later_at'), ''), a.updated_at",
    )?;
    let rows = q.query_map([], |r| {
        Ok(Pending {
            rowid: r.get(0)?,
            id: r.get(1)?,
            state: r.get(2)?,
            data_json: r.get(3)?,
            company: r.get(4)?,
            title: r.get(5)?,
            url: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The newest screenshot of an application that is still on the disk (the one after the click).
pub fn last_screenshot(data_json: &str) -> Result<Option<String>> {
    let data = AppData::from_json(data_json)?;
    let shots = data.screenshots();
    let last = shots.iter().rev().find(|p| Path::new(p).exists());
    Ok(last.map(|p| (*p).to_owned()))
}

pub fn pending_screenshot(conn: &Connection, rowid: i64) -> Result<Option<String>> {
    let sql = "SELECT data_json FROM applications WHERE rowid = ?";
    let raw: Option<String> = conn.query_row(sql, [rowid], |r| r.get(0)).optional()?;
    raw.map_or(Ok(None), |raw| last_screenshot(&raw))
}
