//! `run collect` (`services/collect.py: Collector`): store new postings, prefilter, dedupe, detect closures, record
//! per-source stats and tell the owner about unhealthy sources. One source is ported: Greenhouse.

use std::collections::HashSet;

use jobpipe_core::clock::{Clock, iso};
use jobpipe_core::config::Config;
use jobpipe_core::control;
use jobpipe_core::db::tx;
use jobpipe_core::events::{create, drop_data, transition};
use jobpipe_core::http::{FetchError, Http};
use jobpipe_core::notifier::Notifier;
use jobpipe_core::pyjson::dumps;
use jobpipe_core::pystr::{head, squeeze};
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result, log};
use rusqlite::{Connection, OptionalExtension, params, types::Value as Sql};
use serde_json::{Map, Value, json};

use crate::greenhouse;
use crate::html::html_to_text;
use crate::posting::{Posting, kind_rank};
use crate::prefilter::Prefilter;
use crate::protected::Pool;
use crate::text::{clip, fingerprint, norm_company};

/// The sources this binary can collect.
pub const PORTED: [&str; 1] = [greenhouse::NAME];
const DESCRIPTION_CHARS: usize = 8000;
const ACTOR: &str = "collect";

#[derive(Debug, Default, Clone)]
pub struct SourceResult {
    pub source: String,
    pub status: String,
    pub fetched: usize,
    pub new: usize,
    pub kept: usize,
    pub dropped: usize,
    pub closed: usize,
    pub protected: usize,
    pub errors: Vec<String>,
}

#[derive(Default)]
struct Boards {
    blocked: Vec<String>,
    errors: Vec<String>,
    /// Boards read to the end, with every job on them: only these may close jobs.
    complete: Vec<(String, HashSet<String>)>,
}

impl Boards {
    fn status(&self) -> &'static str {
        match (self.blocked.is_empty(), self.errors.is_empty()) {
            (true, true) => "ok",
            _ if !self.complete.is_empty() => "partial",
            (false, true) => "blocked",
            _ => "error",
        }
    }
}

pub struct Collector<'a> {
    conn: &'a Connection,
    clock: &'a dyn Clock,
    cfg: &'a Config,
    http: &'a Http<'a>,
    notifier: &'a dyn Notifier,
    base: String,
    prefilter: Prefilter,
    pool: Pool,
}

/// The half-open range of texts that start with `prefix`. It reads the index; `substr(id, 1, n) = prefix`, which the
/// Python version uses, reads the whole table once per board.
fn prefix_range(prefix: &str) -> (String, String) {
    let mut end = prefix.to_owned();
    if let Some(last) = end.pop() {
        end.push(char::from_u32(last as u32 + 1).unwrap_or(char::MAX)); // prefixes end in ':' or '|'
    }
    (prefix.to_owned(), end)
}

impl<'a> Collector<'a> {
    pub fn new(
        conn: &'a Connection,
        clock: &'a dyn Clock,
        cfg: &'a Config,
        http: &'a Http<'a>,
        notifier: &'a dyn Notifier,
        today: jiff::civil::Date,
    ) -> Result<Self> {
        Ok(Self {
            conn,
            clock,
            cfg,
            http,
            notifier,
            base: greenhouse::BASE.to_owned(),
            prefilter: Prefilter::new(&cfg.filters, &cfg.policy.work_authorized_countries)?,
            pool: Pool::new(&cfg.protected, today)?,
        })
    }

    /// Another address for the board API, to replay recorded boards.
    pub fn with_base(mut self, base: &str) -> Self {
        self.base = base.trim_end_matches('/').to_owned();
        self
    }

    /// Collects the named sources. Empty when the kill switch is on.
    pub fn run(&self, only: &[&str]) -> Result<Vec<SourceResult>> {
        if let Some(other) = only.iter().find(|s| !PORTED.contains(s)) {
            return Err(Error::Invalid(format!(
                "source {other:?} is not ported to Rust: run it with `jobpipe`"
            )));
        }
        if control::is_paused(self.conn)? {
            log::info("collect", "paused; collect skipped", Value::Null);
            return Ok(Vec::new());
        }
        let run_id = control::start_run(self.conn, self.clock, "run collect")?;
        let mut results = Vec::new();
        let outcome = self.run_sources(only, &mut results);
        let status = match &outcome {
            Ok(true) => "ok",
            Ok(false) => "stopped",
            Err(_) => "failed",
        };
        let info: Map<_, _> = results
            .iter()
            .map(|r| (r.source.clone(), json!(r.status)))
            .collect();
        let finished = control::finish_run(self.conn, self.clock, run_id, status, &Value::Object(info));
        outcome?;
        finished?;
        Ok(results)
    }

    /// False when the kill switch stopped it halfway.
    fn run_sources(&self, only: &[&str], results: &mut Vec<SourceResult>) -> Result<bool> {
        self.sweep_discovered()?;
        for name in only {
            if control::is_paused(self.conn)? {
                return Ok(false);
            }
            if self.cfg.sources.sources.contains_key(*name) {
                results.push(self.greenhouse()?);
            }
        }
        Ok(true)
    }

    fn greenhouse(&self) -> Result<SourceResult> {
        let started = iso(self.clock.now());
        let name = greenhouse::NAME;
        let mut res = SourceResult {
            source: name.into(),
            ..SourceResult::default()
        };
        let mut boards = Boards::default();
        if let Err(e) = self.boards(&mut res, &mut boards) {
            // a database error stops this source, not the run; nothing may be closed after it
            res.fetched = 0;
            boards = Boards {
                errors: vec![e.to_string()],
                ..Boards::default()
            };
        }
        res.status = boards.status().into();
        res.errors = boards.blocked;
        res.errors.append(&mut boards.errors);
        for (unit, present) in boards.complete {
            res.closed += self.close_missing(&unit, &present)?;
        }
        self.record_run(&res, &started)?;
        self.health(name)?;
        let data = json!({"source": res.source, "status": res.status, "fetched": res.fetched, "new": res.new,
                          "kept": res.kept, "dropped": res.dropped, "closed": res.closed,
                          "protected": res.protected, "errors": res.errors});
        log::info("collect", "source done", data);
        Ok(res)
    }

    fn boards(&self, res: &mut SourceResult, out: &mut Boards) -> Result<()> {
        for c in self
            .cfg
            .companies
            .companies
            .iter()
            .filter(|c| c.ats == greenhouse::NAME && c.enabled)
        {
            let unit = format!("{}:{}", greenhouse::NAME, c.token);
            let known = self.known_ids(&unit)?;
            let board = match greenhouse::fetch(self.http, &self.base, c, &known) {
                Ok(b) => b,
                Err(FetchError::Blocked(e)) => {
                    out.blocked.push(format!("{}: {e}", c.token));
                    continue;
                }
                Err(FetchError::Failed(e)) => {
                    out.errors.push(format!("{}: {e}", c.token));
                    continue;
                }
            };
            res.fetched += board.ids.len();
            self.seen(board.ids.iter().filter(|id| known.contains(*id)))?;
            for p in board.new {
                self.ingest(p, res)?;
            }
            match board.error {
                Some(e) => out.errors.push(format!("{}: {e}", c.token)),
                None => out.complete.push((unit, board.ids.into_iter().collect())),
            }
        }
        Ok(())
    }

    fn known_ids(&self, unit: &str) -> Result<HashSet<String>> {
        let (from, to) = prefix_range(&format!("{unit}:"));
        let mut q = self
            .conn
            .prepare_cached("SELECT id FROM jobs WHERE id >= ? AND id < ?")?;
        let ids = q
            .query_map([from, to], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// Known jobs only get `last_seen`: one short transaction per board.
    fn seen<'i>(&self, ids: impl Iterator<Item = &'i String>) -> Result<()> {
        let mut ids = ids.peekable();
        if ids.peek().is_none() {
            return Ok(());
        }
        let now = iso(self.clock.now());
        tx(self.conn, |c| {
            let mut q = c.prepare_cached("UPDATE jobs SET last_seen = ? WHERE id = ?")?;
            for id in ids {
                q.execute([&now, id])?;
            }
            Ok(())
        })
    }

    pub fn ingest(&self, mut p: Posting, res: &mut SourceResult) -> Result<()> {
        p.title = squeeze(&p.title);
        p.company = squeeze(&p.company);
        if p.url.is_empty() || p.title.is_empty() {
            return Ok(());
        }
        let id = p.id();
        let exists = self
            .conn
            .prepare_cached("SELECT 1 FROM jobs WHERE id = ?")?
            .query_row([&id], |_| Ok(()))
            .optional()?;
        if exists.is_some() {
            return self.seen(std::iter::once(&id)); // listed twice on one board
        }
        let now = iso(self.clock.now());
        res.new += 1;
        if p.description.is_empty()
            && let Some(raw) = p.description_html.take()
        {
            p.description = html_to_text(&raw, true);
        }
        let d = self.prefilter.decide(&p);
        let fp = fingerprint(&p.company, &p.title, p.location.as_deref());
        let mut data = json!({"description": clip(&p.description, DESCRIPTION_CHARS), "remote_text": p.remote,
                              "extra": p.extra});
        if let Value::Object(data) = &mut data {
            data.extend(d.signals);
        }
        let columns: [(&str, Sql); 10] = [
            ("source", p.source.clone().into()),
            ("kind", p.kind.clone().into()),
            ("company", p.company.clone().into()),
            ("title", p.title.clone().into()),
            ("url", p.url.clone().into()),
            ("location", p.location.clone().into()),
            ("country", p.country.clone().into()),
            ("posted_at", p.posted_at.clone().into()),
            ("fingerprint", fp.clone().into()),
            ("last_seen", now.into()),
        ];
        create(self.conn, self.clock, Entity::Job, &id, ACTOR, &columns, &data)?;
        if let Some(rule) = d.rule {
            self.drop_job(&id, "discovered", rule, d.matched.as_deref(), None)?;
            res.dropped += 1;
            return Ok(());
        }
        transition(
            self.conn,
            self.clock,
            Entity::Job,
            &id,
            "prefiltered",
            None,
            ACTOR,
            None,
        )?;
        if self.dedupe(&p, &fp)? {
            res.dropped += 1;
            return Ok(());
        }
        res.kept += 1;
        if let Some(entry) = self.pool.find(&p) {
            tx(self.conn, |c| {
                Ok(c.execute("UPDATE jobs SET protected = 1 WHERE id = ?", [&id])?)
            })?;
            res.protected += 1;
            self.notifier.send(
                &format!(
                    "🛡 Protected: {} — {}\n{}\n{}\nПричина: {}. Автоматически не подаём: разметка и карточка придут \
                     отдельно.",
                    p.company,
                    p.title,
                    p.location.as_deref().unwrap_or(""),
                    p.url,
                    entry.reason
                ),
                false,
            );
        }
        Ok(())
    }

    /// A crash between creating a job and prefiltering it leaves it `discovered`, and the next run knows its id already.
    /// Those are finished here, from what was stored, whatever source they came from.
    fn sweep_discovered(&self) -> Result<usize> {
        let mut q = self.conn.prepare(
            "SELECT id, source, kind, company, title, url, location, country, posted_at, fingerprint, data_json \
             FROM jobs WHERE state = 'discovered' AND drop_rule IS NULL",
        )?;
        let rows = q.query_map([], |r| {
            let id: String = r.get(0)?;
            let text = |i: usize| r.get::<_, Option<String>>(i).map(Option::unwrap_or_default);
            let data: Value = serde_json::from_str(&text(10)?).unwrap_or_default();
            let p = Posting {
                source_job_id: id
                    .split_once(':')
                    .map_or(id.as_str(), |(_, rest)| rest)
                    .to_owned(),
                source: text(1)?,
                kind: text(2)?,
                company: text(3)?,
                title: text(4)?,
                url: text(5)?,
                description: data["description"].as_str().unwrap_or_default().to_owned(),
                location: r.get(6)?,
                country: r.get(7)?,
                remote: data["remote_text"].as_str().map(str::to_owned),
                posted_at: r.get(8)?,
                ..Posting::default()
            };
            Ok((id, p, text(9)?))
        })?;
        let rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, p, fp) in &rows {
            let d = self.prefilter.decide(p);
            if let Some(rule) = d.rule {
                self.drop_job(id, "discovered", rule, d.matched.as_deref(), None)?;
                continue;
            }
            let data = json!({"swept": true});
            transition(
                self.conn,
                self.clock,
                Entity::Job,
                id,
                "prefiltered",
                Some("discovered"),
                ACTOR,
                Some(&data),
            )?;
            self.dedupe(p, fp)?;
        }
        Ok(rows.len())
    }

    fn drop_job(
        &self,
        id: &str,
        expected: &str,
        rule: &str,
        matched: Option<&str>,
        duplicate_of: Option<&str>,
    ) -> Result<()> {
        let data = drop_data(rule, matched, duplicate_of);
        transition(
            self.conn,
            self.clock,
            Entity::Job,
            id,
            "dropped",
            Some(expected),
            ACTOR,
            Some(&data),
        )?;
        tx(self.conn, |c| {
            c.prepare_cached("UPDATE jobs SET drop_rule = ?, duplicate_of = ? WHERE id = ?")?
                .execute(params![rule, duplicate_of, id])?;
            Ok(())
        })
    }

    /// One copy per fingerprint: an ATS record beats an aggregator, which beats a community post. True when the new
    /// posting was dropped.
    fn dedupe(&self, p: &Posting, fp: &str) -> Result<bool> {
        if norm_company(&p.company).is_empty() {
            return Ok(false); // no company: the fingerprint is too weak to merge on
        }
        let id = p.id();
        if p.kind != "ats" {
            // the company's own board already gave us this title: the same job, wherever it says it is
            let (from, to) = prefix_range(&fp[..fp.rfind('|').map_or(0, |i| i + 1)]);
            let ats: Option<String> = self
                .conn
                .query_row(
                    "SELECT id FROM jobs WHERE kind = 'ats' AND id != ? AND fingerprint >= ? AND fingerprint < ? \
                     AND state != 'closed' ORDER BY created_at, rowid LIMIT 1",
                    [&id, &from, &to],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(ats) = ats {
                self.drop_job(&id, "prefiltered", "duplicate", None, Some(&ats))?;
                return Ok(true);
            }
        }
        let twin = self
            .conn
            .prepare_cached(
                "SELECT id, kind, state, digested_at IS NULL FROM jobs WHERE fingerprint = ? AND id != ? \
                 AND state IN ('prefiltered', 'labeled', 'shortlisted') ORDER BY created_at LIMIT 1",
            )?
            .query_row([fp, &id], |r| {
                let kind: Option<String> = r.get(1)?;
                Ok((
                    r.get::<_, String>(0)?,
                    kind.unwrap_or_default(),
                    r.get::<_, String>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            })
            .optional()?;
        let Some((other, kind, state, undigested)) = twin else {
            return Ok(false);
        };
        if kind_rank(&p.kind) < kind_rank(&kind) && state == "prefiltered" && undigested {
            self.drop_job(&other, "prefiltered", "duplicate", None, Some(&id))?;
            return Ok(false);
        }
        self.drop_job(&id, "prefiltered", "duplicate", None, Some(&other))?;
        Ok(true)
    }

    /// A complete board no longer lists these jobs: they closed. A dropped job stays dropped.
    fn close_missing(&self, unit: &str, present: &HashSet<String>) -> Result<usize> {
        let (from, to) = prefix_range(&format!("{unit}:"));
        let mut gone: Vec<(i64, String, String)> = Vec::new();
        let mut q = self
            .conn
            .prepare_cached("SELECT rowid, id, state FROM jobs WHERE id >= ? AND id < ?")?;
        let mut rows = q.query([from, to])?;
        while let Some(r) = rows.next()? {
            let (id, state): (String, String) = (r.get(1)?, r.get(2)?);
            if !present.contains(&id) && state != "dropped" && !Entity::Job.is_terminal(&state) {
                gone.push((r.get(0)?, id, state));
            }
        }
        drop(rows);
        gone.sort_unstable(); // oldest first, the order Python closes them in
        for (_, id, state) in &gone {
            transition(
                self.conn,
                self.clock,
                Entity::Job,
                id,
                "closed",
                Some(state),
                ACTOR,
                None,
            )?;
        }
        Ok(gone.len())
    }

    fn record_run(&self, r: &SourceResult, started: &str) -> Result<()> {
        let errors = (!r.errors.is_empty()).then(|| dumps(&&r.errors[..r.errors.len().min(5)]));
        let n = |v: usize| v as i64;
        tx(self.conn, |c| {
            c.execute(
                "INSERT INTO source_runs(source, started_at, finished_at, status, fetched, new, kept, dropped, \
                 closed, error) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    r.source,
                    started,
                    iso(self.clock.now()),
                    r.status,
                    n(r.fetched),
                    n(r.new),
                    n(r.kept),
                    n(r.dropped),
                    n(r.closed),
                    errors
                ],
            )?;
            Ok(())
        })
    }

    /// A block is told at once; plain errors after N runs in a row that were not ok. Each is told once, and once when the
    /// source works again.
    fn health(&self, source: &str) -> Result<()> {
        let n = self.cfg.sources.health_alert_after;
        let mut q = self
            .conn
            .prepare("SELECT status, error FROM source_runs WHERE source = ? ORDER BY id DESC LIMIT ?")?;
        let rows = q.query_map(params![source, n.max(1) as i64 + 1], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })?;
        let rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let Some((status, error)) = rows.first() else {
            return Ok(());
        };
        let error = head(error, 500);
        if status == "blocked" && rows.get(1).is_none_or(|(s, _)| s != "blocked") {
            self.notifier.send(
                &format!(
                    "⛔ Источник {source} заблокировал запросы (403/429/капча/robots): остановлен до следующего \
                     запуска, ничего не обходим.\n{error}"
                ),
                false,
            );
            return Ok(());
        }
        let bad: Vec<bool> = rows
            .iter()
            .take(n + 1)
            .map(|(s, _)| s != "ok" && s != "skipped")
            .collect();
        if bad.len() >= n && bad[..n].iter().all(|b| *b) && (bad.len() == n || !bad[n]) {
            let text = format!("Источник {source}: {n} запуска подряд со статусом {status}.\n{error}");
            self.notifier.send(&text, false);
        } else if bad.len() == n + 1 && !bad[0] && bad[1..].iter().all(|b| *b) {
            self.notifier
                .send(&format!("Источник {source} снова работает."), true);
        }
        Ok(())
    }
}
