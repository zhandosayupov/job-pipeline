//! `run collect` (`services/collect.py: Collector`): store new postings, prefilter, dedupe, detect closures, record
//! per-source stats and tell the owner about unhealthy sources. One failing source never stops the others.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};

use jobpipe_core::clock::{Clock, iso};
use jobpipe_core::config::{Config, Engine, SourceCfg};
use jobpipe_core::control;
use jobpipe_core::db::tx;
use jobpipe_core::events::{create, drop_data, transition};
use jobpipe_core::http::Http;
use jobpipe_core::notifier::Notifier;
use jobpipe_core::pyjson::dumps;
use jobpipe_core::pystr::{head, squeeze};
use jobpipe_core::queue::{NewTask, enqueue};
use jobpipe_core::states::Entity;
use jobpipe_core::{Result, log};
use rusqlite::{Connection, OptionalExtension, params, types::Value as Sql};
use serde_json::{Map, Value, json};

use crate::deeplink::Links;
use crate::html::html_to_text;
use crate::posting::{Posting, kind_rank};
use crate::prefilter::Prefilter;
use crate::protected::Pool;
use crate::source::{Ctx, Outcome, UnitError, py_str, text, truthy};
use crate::text::{clip, fingerprint, norm_company};
use crate::{aggregators, ats, careers, community, russian};

type Fetch = fn(&mut Ctx) -> Result<()>;
const SOURCES: [(&str, Fetch); 15] = [
    ("greenhouse", ats::greenhouse),
    ("ashby", ats::ashby),
    ("lever", ats::lever),
    ("workable", ats::workable),
    ("himalayas", aggregators::himalayas),
    ("jobicy", aggregators::jobicy),
    ("wwr", aggregators::wwr),
    ("arbeitnow", aggregators::arbeitnow),
    ("amazon", aggregators::amazon),
    ("hn", community::hacker_news),
    ("telegram", community::telegram),
    ("careers", careers::careers),
    ("workday", careers::workday),
    ("habr", russian::habr),
    ("hh", russian::hh),
];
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

pub struct Collector<'a> {
    conn: &'a Connection,
    clock: &'a dyn Clock,
    cfg: &'a Config,
    http: &'a Http<'a>,
    notifier: &'a dyn Notifier,
    prefilter: Prefilter,
    pool: Pool,
    links: RefCell<Links>,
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
            prefilter: Prefilter::new(&cfg.filters, &cfg.policy.work_authorized_countries)?,
            pool: Pool::new(&cfg.protected, today)?,
            links: RefCell::default(),
        })
    }

    /// Collects the named sources, or without names the enabled ones that are set to `engine: rust`; in the order of
    /// sources.yaml either way. Empty when the kill switch is on.
    pub fn run(&self, only: &[&str]) -> Result<Vec<SourceResult>> {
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
        for (name, cfg) in &self.cfg.sources.sources.0 {
            let mine = cfg.enabled && cfg.engine == Engine::Rust;
            if !(only.contains(&name.as_str()) || only.is_empty() && mine) {
                continue;
            }
            if control::is_paused(self.conn)? {
                return Ok(false);
            }
            results.push(self.source(name, cfg)?);
        }
        Ok(true)
    }

    /// Postings found elsewhere (job-alert e-mails) go through the same prefilter and dedupe.
    pub fn ingest_postings(&self, source: &str, postings: Vec<Posting>) -> Result<SourceResult> {
        let started = iso(self.clock.now());
        let mut res = SourceResult {
            source: source.into(),
            status: "ok".into(),
            fetched: postings.len(),
            ..SourceResult::default()
        };
        for p in postings {
            self.ingest(p, &mut res)?;
        }
        self.record_run(&res, &started)?;
        Ok(res)
    }

    fn source(&self, name: &str, cfg: &SourceCfg) -> Result<SourceResult> {
        let started = iso(self.clock.now());
        let mut res = SourceResult {
            source: name.into(),
            status: "ok".into(),
            ..SourceResult::default()
        };
        let Some((_, fetch)) = SOURCES.iter().find(|(n, _)| *n == name) else {
            res.status = "error".into();
            res.errors.push(format!("unknown source '{name}'"));
            self.record_run(&res, &started)?;
            return Ok(res);
        };
        if cfg.params.get("via").is_some_and(|v| v == "worker") {
            self.queue_web_scan(name, &cfg.params, &mut res)?;
            self.record_run(&res, &started)?;
            return Ok(res);
        }
        let old_cursors = self.cursors(name)?;
        let companies = self.cfg.companies.companies.iter();
        let mut ctx = Ctx {
            http: self.http,
            params: &cfg.params,
            companies: companies.filter(|c| c.ats == name && c.enabled).collect(),
            cursors: old_cursors.clone(),
            known: &|unit| self.known_ids(unit),
            sink: &mut |known, new| self.store(known, new, &mut res),
            out: Outcome::default(),
        };
        let done = fetch(&mut ctx);
        let (mut out, cursors) = (ctx.out, ctx.cursors);
        if let Err(e) = done {
            // a database error stops this source, not the run; nothing may be closed after it
            out = Outcome {
                errors: vec![e.to_string()],
                ..Outcome::default()
            };
        }
        res.status = out.status().into();
        res.fetched = out.fetched;
        res.errors = out.blocked;
        res.errors.append(&mut out.errors);
        for (unit, present) in out.complete {
            res.closed += self.close_missing(&unit, &present)?;
        }
        if cursors != old_cursors {
            self.save_cursors(name, &cursors)?;
        }
        self.record_run(&res, &started)?;
        self.health(name)?;
        let data = json!({"source": res.source, "status": res.status, "fetched": res.fetched, "new": res.new,
                          "kept": res.kept, "dropped": res.dropped, "closed": res.closed,
                          "protected": res.protected, "errors": res.errors});
        log::info("collect", "source done", data);
        Ok(res)
    }

    /// Postings found elsewhere (job-alert e-mails) go through the same prefilter and dedupe.
    pub fn ingest_postings(&self, source: &str, postings: Vec<Posting>) -> Result<SourceResult> {
        let started = iso(self.clock.now());
        let mut res = SourceResult {
            source: source.into(),
            status: "ok".into(),
            fetched: postings.len(),
            ..SourceResult::default()
        };
        for p in postings {
            self.ingest(p, &mut res)?;
        }
        self.record_run(&res, &started)?;
        Ok(res)
    }

    /// Search pages the laptop worker read: `{"url", "html"}`, or `{"url", "error"}` for one it could not read.
    pub fn ingest_web_scan(&self, source: &str, pages: &[Value]) -> Result<SourceResult> {
        let (mut postings, mut errors) = (Vec::new(), Vec::new());
        for page in pages {
            let shown = page.get("url").map_or_else(|| "None".into(), py_str);
            let read = match text(page, "error") {
                Some(e) => Err(e),
                None if source != "hh" => Err(format!("'{source}'")),
                None => {
                    let (html, url) = (text(page, "html"), text(page, "url"));
                    russian::parse_hh_search(&html.unwrap_or_default(), &url.unwrap_or_default())
                        .map_err(UnitError::into_text)
                }
            };
            match read {
                Ok(found) => postings.extend(found),
                Err(e) => errors.push(head(&format!("{shown}: {e}"), 300).to_owned()),
            }
        }
        let some = !postings.is_empty();
        let mut res = if some {
            self.ingest_postings(source, postings)?
        } else {
            SourceResult {
                source: source.into(),
                status: "ok".into(),
                ..SourceResult::default()
            }
        };
        if !errors.is_empty() {
            let refused = errors
                .iter()
                .any(|e| e.contains("captcha") || e.contains("login"));
            res.status = match (some, refused) {
                (true, _) => "partial",
                (false, true) => "blocked",
                (false, false) => "error",
            }
            .into();
            res.errors.append(&mut errors);
            self.record_run(&res, &iso(self.clock.now()))?;
            self.health(source)?;
        }
        Ok(res)
    }

    /// The jobs of one unit: the known ones only get `last_seen`, the new ones are stored one by one.
    fn store(&self, mut seen: Vec<String>, new: Vec<Posting>, res: &mut SourceResult) -> Result<()> {
        let ids: Vec<String> = new.iter().map(Posting::id).collect();
        let known = self.in_database(&ids)?;
        seen.extend(ids.into_iter().filter(|id| known.contains(id)));
        self.seen(&seen)?;
        for p in new {
            if !known.contains(&p.id()) {
                self.ingest(p, res)?;
            }
        }
        Ok(())
    }

    fn in_database(&self, ids: &[String]) -> Result<HashSet<String>> {
        let mut q = self.conn.prepare_cached("SELECT id FROM jobs WHERE id = ?")?;
        let mut out = HashSet::new();
        for id in ids {
            out.extend(q.query_row([id], |r| r.get::<_, String>(0)).optional()?);
        }
        Ok(out)
    }

    /// A board whose API refuses the VM (hh: 403) is read by the laptop worker in its logged-in browser: queue the
    /// search pages once per hour. The pages come back through the worker API ([`Collector::ingest_web_scan`]).
    fn queue_web_scan(&self, name: &str, params: &Map<String, Value>, res: &mut SourceResult) -> Result<()> {
        if name != "hh" {
            res.status = "error".into();
            res.errors.push(format!("{name}: no worker scan for this source"));
            return Ok(());
        }
        let urls = russian::hh_search_urls(params)?;
        // an older scan still waiting is the same search: the new one replaces it
        tx(self.conn, |c| {
            Ok(c.execute(
                "UPDATE tasks SET status = 'dead', last_error = 'superseded by a newer scan', updated_at = ? \
                 WHERE type = 'scan.web' AND status = 'pending' AND json_extract(payload_json, '$.source') = ?",
                [&iso(self.clock.now()), name],
            )?)
        })?;
        let hour = self.clock.now().strftime("%Y-%m-%dT%H").to_string();
        if params.get("read_chats").is_none_or(truthy) {
            self.queue_once(
                "hh.chats",
                &json!({"platform": "hh"}),
                &format!("hh.chats:{hour}"),
            )?;
        }
        let payload = json!({"source": name, "platform": name, "urls": urls});
        self.queue_once("scan.web", &payload, &format!("scan.web:{name}:{hour}"))
    }

    /// A task for the laptop worker, tried once: the next run queues a fresh one.
    fn queue_once(&self, kind: &str, payload: &Value, key: &str) -> Result<()> {
        let task = NewTask {
            kind,
            payload,
            key: Some(key),
            delay_s: 0.0,
            max_attempts: 1,
        };
        enqueue(self.conn, self.clock, &task)?;
        Ok(())
    }

    fn cursors(&self, source: &str) -> Result<BTreeMap<String, String>> {
        let mut q = self
            .conn
            .prepare("SELECT key, value FROM source_cursors WHERE source = ?")?;
        let rows = q.query_map([source], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn save_cursors(&self, source: &str, cursors: &BTreeMap<String, String>) -> Result<()> {
        tx(self.conn, |c| {
            for (key, value) in cursors {
                c.execute(
                    "INSERT INTO source_cursors(source, key, value) VALUES (?, ?, ?) \
                     ON CONFLICT(source, key) DO UPDATE SET value = excluded.value",
                    [source, key, value],
                )?;
            }
            Ok(())
        })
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
    fn seen(&self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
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
            return self.seen(std::slice::from_ref(&id)); // listed twice on one board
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
        if self.deep_link(&mut p)? {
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

    /// Puts the employer's own application page on an aggregator's job. True when that page is a job already collected:
    /// this one is dropped.
    fn deep_link(&self, p: &mut Posting) -> Result<bool> {
        let cfg = self.cfg.sources.sources.get(&p.source);
        if cfg
            .and_then(|c| c.params.get("deep_link"))
            .is_some_and(|v| !truthy(v))
        {
            return Ok(false);
        }
        let mut links = self.links.borrow_mut();
        let url = match p.source.as_str() {
            "arbeitnow" => links.employer_link(self.http, &p.url),
            "hn" => p
                .extra
                .get("apply_url")
                .and_then(Value::as_str)
                .map(str::to_owned),
            "himalayas" | "jobicy" => links.find(self.http, &p.company, &p.title, &p.description, &p.url),
            _ => None,
        };
        let Some(url) = url else { return Ok(false) };
        let id = p.id();
        let other: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM jobs WHERE url = ? AND id != ?",
                [&url, &id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(other) = other {
            self.drop_job(&id, "prefiltered", "duplicate", None, Some(&other))?;
            return Ok(true);
        }
        tx(self.conn, |c| {
            Ok(c.execute(
                "UPDATE jobs SET url = ?, data_json = json_set(data_json, '$.listing_url', ?) WHERE id = ?",
                [&url, &p.url, &id],
            )?)
        })?;
        p.url = url;
        Ok(false)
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
