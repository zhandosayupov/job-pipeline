//! `run label` (`services/label.py`, spec §7): LLM labeling in batches, then the shortlist.
//!
//! The model's output is checked before it is trusted: points are clamped to the rubric, freshness is computed here,
//! and every evidence quote must stand in the posting, else the claim becomes "unknown" (unknown stays null).

use std::sync::LazyLock;
use std::time::Duration;

use jiff::Timestamp;
use jobpipe_core::clock::{Clock, day_start, iso, local, parse_iso};
use jobpipe_core::config::{Config, LabelCfg};
use jobpipe_core::events::transition;
use jobpipe_core::notifier::Notifier;
use jobpipe_core::pyjson::dumps;
use jobpipe_core::pystr::{PyRegex, head, split, squeeze, strip};
use jobpipe_core::states::Entity;
use jobpipe_core::{Result, control, log};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::lax::{Answer, Fields};
use crate::llm::{INVALID_OUTPUT, LlmError, Router};

const BUDGET_FLAG: &str = "label.budget_notified";
/// `unknown = 8` in prompts/label.
const LEGAL_UNKNOWN: i64 = 8;
/// A job the model leaves out of its answer this many times is dropped.
const MAX_MISSES: i64 = 3;
const RATE_WAIT: Duration = Duration::from_secs(61);
/// About 20 minutes of waiting in a run (the unit allows 30).
const MAX_RATE_WAITS: u32 = 20;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Breakdown {
    pub level: i64,
    pub stack: i64,
    pub legal: i64,
    pub comp: i64,
}

impl Answer for Breakdown {
    fn read(f: &mut Fields) -> Self {
        Self {
            level: f.int_or("level", 0),
            stack: f.int_or("stack", 0),
            legal: f.int_or("legal", 0),
            comp: f.int_or("comp", 0),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobLabel {
    pub id: String,
    pub breakdown: Breakdown,
    pub track: &'static str,
    pub level: &'static str,
    pub visa: &'static str,
    pub visa_evidence: Option<String>,
    pub remote_scope: &'static str,
    pub remote_evidence: Option<String>,
    pub resume_variant: &'static str,
    pub action: &'static str,
    pub reason: String,
}

impl Answer for JobLabel {
    fn read(f: &mut Fields) -> Self {
        const TRACKS: [&str; 7] = ["hft", "bigtech", "infra", "cpp", "backend", "local", "other"];
        const LEVELS: [&str; 5] = ["junior", "mid", "senior", "staff", "unknown"];
        const VISAS: [&str; 4] = ["explicit", "relocation_only", "no", "unknown"];
        const SCOPES: [&str; 6] = ["kz", "worldwide", "emea", "listed", "unknown", "n/a"];
        Self {
            id: f.string("id"),
            breakdown: f.object("breakdown").unwrap_or_default(),
            track: f.word("track", &TRACKS, "other"),
            level: f.word("level", &LEVELS, "unknown"),
            visa: f.word("visa", &VISAS, "unknown"),
            visa_evidence: f.maybe_string("visa_evidence"),
            remote_scope: f.word("remote_scope", &SCOPES, "unknown"),
            remote_evidence: f.maybe_string("remote_evidence"),
            resume_variant: f.word("resume_variant", &["hft", "backend", "generic", "ru"], "generic"),
            action: f.word("action", &["apply_now", "maybe", "skip"], "maybe"),
            reason: head(&f.string_or("reason", ""), 400).to_owned(),
        }
    }
}

pub struct LabelBatch(pub Vec<JobLabel>);

impl Answer for LabelBatch {
    fn read(f: &mut Fields) -> Self {
        Self(f.list("labels", true))
    }
}

/// Freshness (0-10) is computed, not asked; an unknown date is worth 2.
pub fn fresh_points(posted_at: Option<&str>, now: Timestamp) -> i64 {
    let Some(posted) = posted_at.and_then(|p| parse_iso(p).ok()) else {
        return 2;
    };
    let days = now.duration_since(posted).as_secs_f64() / 86400.0;
    [(3.0, 10), (7.0, 7), (14.0, 4), (30.0, 2)]
        .into_iter()
        .find(|(limit, _)| days <= *limit)
        .map_or(0, |(_, points)| points)
}

fn norm(s: &str) -> String {
    static OTHER: LazyLock<PyRegex> =
        LazyLock::new(|| PyRegex::new(r"[^\w%€$£₸+#.,-]+", false).expect("a valid pattern"));
    squeeze(&OTHER.replace(&s.to_lowercase(), " "))
}

/// A quote counts only when it really is in the posting (white space and punctuation do not matter).
pub fn evidence_ok(quote: Option<&str>, normal_text: &str) -> bool {
    let q = norm(quote.unwrap_or(""));
    !q.is_empty() && split(&q).count() <= 25 && normal_text.contains(&q)
}

/// The most `legal` points the rubric allows for these checked claims.
fn legal_cap(visa: &str, remote_scope: &str) -> i64 {
    let visa = match visa {
        "explicit" => Some(25),
        "relocation_only" => Some(15),
        "no" => Some(0),
        _ => None,
    };
    let remote = match remote_scope {
        "kz" => Some(24),
        "worldwide" => Some(22),
        "listed" => Some(18),
        "emea" => Some(12),
        "n/a" => Some(10),
        _ => None,
    };
    visa.max(remote).unwrap_or(LEGAL_UNKNOWN)
}

/// Clamps, recomputes and checks a label. The result is stored in `jobs.data_json['label']`.
pub fn verify(label: &JobLabel, text: &str, posted_at: Option<&str>, now: Timestamp) -> Map<String, Value> {
    let text = norm(text);
    let (mut visa, mut scope, mut unverified) = (label.visa, label.remote_scope, Vec::new());
    let visa_quote = label
        .visa_evidence
        .as_ref()
        .filter(|q| evidence_ok(Some(q), &text));
    if visa_quote.is_none() && visa != "unknown" {
        visa = "unknown"; // every claim needs a quote, not only the strong ones
        unverified.push("visa");
    }
    let remote_quote = label
        .remote_evidence
        .as_ref()
        .filter(|q| evidence_ok(Some(q), &text));
    if remote_quote.is_none() && !matches!(scope, "unknown" | "n/a") {
        scope = "unknown";
        unverified.push("remote_scope");
    }
    let b = &label.breakdown;
    let (level, stack, comp) = (b.level.clamp(0, 25), b.stack.clamp(0, 25), b.comp.clamp(0, 15));
    // the legal points come from the two claims, so they are worth at most what the surviving ones are
    let legal = b.legal.clamp(0, 25).min(legal_cap(visa, scope));
    let fresh = fresh_points(posted_at, now);
    let mut out = json!({
        "id": label.id, "track": label.track, "level": label.level, "visa": visa, "visa_evidence": visa_quote,
        "remote_scope": scope, "remote_evidence": remote_quote, "resume_variant": label.resume_variant,
        "action": label.action, "reason": label.reason, "score": level + stack + legal + comp + fresh,
        "breakdown": {"level": level, "stack": stack, "legal": legal, "comp": comp, "fresh": fresh},
    });
    if !unverified.is_empty() {
        out["unverified"] = json!(unverified);
    }
    match out {
        Value::Object(o) => o,
        _ => unreachable!("an object literal"),
    }
}

/// The first hard gate a checked label fails. Kept in the label, so /shortlist can tell a gated job from a low score.
pub fn gate(checked: &Map<String, Value>, cfg: &LabelCfg) -> Option<String> {
    let word = |k: &str| checked.get(k).and_then(Value::as_str).unwrap_or_default();
    if let Some(tracks) = &cfg.senior_tracks
        && matches!(word("level"), "senior" | "staff")
        && !tracks.iter().any(|t| t == word("track"))
    {
        return Some(format!("level:{}", word("level")));
    }
    let legal = checked["breakdown"]["legal"].as_i64().unwrap_or(0);
    cfg.min_legal
        .filter(|min| legal < *min)
        .map(|_| format!("legal:{legal}"))
}

#[derive(Debug, Default, PartialEq)]
pub struct LabelResult {
    pub labeled: usize,
    pub shortlisted: usize,
    pub skipped: usize,
    pub protected: usize,
    pub failed_batches: usize,
    pub budget_stop: bool,
}

struct Job {
    id: String,
    company: Option<String>,
    title: Option<String>,
    location: Option<String>,
    country: Option<String>,
    posted_at: Option<String>,
    protected: bool,
    data: Map<String, Value>,
}

fn object(raw: &str) -> Map<String, Value> {
    serde_json::from_str(raw).unwrap_or_default()
}

/// The ids of the jobs to label, most promising first. The descriptions stay in the database.
fn queue(conn: &Connection, limit: usize) -> Result<Vec<String>> {
    let mut q = conn.prepare(
        "SELECT id, title, kind, posted_at, protected, json_extract(data_json, '$.visa'), \
         json_extract(data_json, '$.remote') FROM jobs WHERE state = 'prefiltered'",
    )?;
    let mut rows = q
        .query_map([], |r| {
            let text = |i: usize| -> rusqlite::Result<String> {
                Ok(r.get::<_, Option<String>>(i)?.unwrap_or_default())
            };
            let protected: bool = r.get(4)?;
            let mut rank = if protected { 3 } else { 0 };
            rank += match text(5)?.as_str() {
                "explicit" => 3,
                "relocation_only" => 2,
                _ => 0,
            };
            rank += if text(6)? == "remote" { 2 } else { 0 };
            rank += if text(1)?.to_lowercase().contains("c++") {
                2
            } else {
                0
            };
            rank += i32::from(text(2)? == "ats");
            Ok(((rank, text(3)?), text(0)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    rows.truncate(limit);
    Ok(rows.into_iter().map(|(_, id)| id).collect())
}

fn load(conn: &Connection, id: &str) -> Result<Option<Job>> {
    Ok(conn
        .prepare_cached(
            "SELECT id, company, title, location, country, posted_at, protected, data_json FROM jobs \
             WHERE id = ? AND state = 'prefiltered'",
        )?
        .query_row([id], |r| {
            Ok(Job {
                id: r.get(0)?,
                company: r.get(1)?,
                title: r.get(2)?,
                location: r.get(3)?,
                country: r.get(4)?,
                posted_at: r.get(5)?,
                protected: r.get(6)?,
                data: object(&r.get::<_, String>(7)?),
            })
        })
        .optional()?)
}

fn labels_today(conn: &Connection, clock: &dyn Clock, tz: &str) -> Result<i64> {
    let start = iso(day_start(clock.now(), tz)?);
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM events WHERE entity = 'job' AND kind = 'transition' AND to_state = 'labeled' \
         AND ts >= ?",
        [start],
        |r| r.get(0),
    )?)
}

/// Every target was only over its quota of the minute: worth waiting for.
fn rate_limited_only(e: &LlmError) -> bool {
    let LlmError::Unavailable { attempts, .. } = e else {
        return false;
    };
    let busy = |a: &String| a.contains("rpm quota") || a.contains("tpm quota");
    !attempts.is_empty() && attempts.iter().all(busy)
}

enum Found {
    Label(Box<JobLabel>),
    /// The model answered and left this job out.
    Missing,
    NotAsked,
}

/// The label of each job, by its short id.
fn find(jobs: usize, labels: &[JobLabel]) -> Vec<Found> {
    let of = |n: usize| labels.iter().find(|l| strip(&l.id) == format!("j{n}")).cloned();
    (1..=jobs)
        .map(|n| of(n).map_or(Found::Missing, |l| Found::Label(Box::new(l))))
        .collect()
}

pub struct Labeler<'a> {
    pub conn: &'a Connection,
    pub clock: &'a dyn Clock,
    pub cfg: &'a Config,
    pub router: &'a Router<'a>,
    pub notifier: &'a dyn Notifier,
    pub sleep: fn(Duration),
}

impl Labeler<'_> {
    pub fn run(&self, limit: Option<usize>) -> Result<LabelResult> {
        let (conn, clock, lc) = (self.conn, self.clock, &self.cfg.settings.label);
        let mut res = LabelResult::default();
        if control::is_paused(conn)? {
            return Ok(res);
        }
        let tz = &self.cfg.settings.timezone;
        let left = lc.daily_max_jobs - labels_today(conn, clock, tz)?;
        if left <= 0 {
            res.budget_stop = true;
            let today = local(clock.now(), tz)?.date().to_string();
            if control::get_flag(conn, BUDGET_FLAG)?.as_deref() != Some(today.as_str()) {
                let max = lc.daily_max_jobs;
                self.notifier.send(
                    &format!("Разметка остановлена до завтра: дневной лимит {max} вакансий исчерпан."),
                    true,
                );
                control::set_flag(conn, clock, BUDGET_FLAG, &today, "label")?;
            }
            return Ok(res);
        }
        let limit = limit.filter(|n| *n > 0).unwrap_or(lc.max_jobs_per_run);
        let ids = queue(conn, limit.min(usize::try_from(left).unwrap_or(0)))?;
        let (mut waits, now) = (0, clock.now());
        for ids in ids.chunks(lc.batch_size) {
            if control::is_paused(conn)? {
                break;
            }
            let jobs = ids.iter().map(|id| load(conn, id));
            let batch: Vec<Job> = jobs.filter_map(Result::transpose).collect::<Result<_>>()?;
            if batch.is_empty() {
                continue; // closed or labeled by someone else meanwhile
            }
            let mut labels = self.ask_or_split(&batch);
            if labels.as_ref().is_err_and(rate_limited_only) && waits < MAX_RATE_WAITS {
                waits += 1;
                (self.sleep)(RATE_WAIT);
                labels = self.ask_or_split(&batch);
            }
            let labels = match labels {
                Ok(labels) => labels,
                Err(LlmError::Other(e)) => return Err(e),
                Err(e) => {
                    res.failed_batches += 1;
                    log::warning(
                        "label",
                        "label batch failed",
                        json!({"error": head(&e.to_string(), 300)}),
                    );
                    continue;
                }
            };
            for (n, job) in batch.into_iter().enumerate() {
                match &labels[n] {
                    Found::Label(label) => self.store(job, label, now, &mut res)?,
                    Found::Missing => self.miss(job)?,
                    Found::NotAsked => {}
                }
            }
        }
        Ok(res)
    }

    /// What became of each job of the batch. A long answer gets cut, so each half is then labeled on its own instead of
    /// losing the whole batch. Of a half that failed too nobody answered: that is no miss of its jobs.
    fn ask_or_split(&self, batch: &[Job]) -> std::result::Result<Vec<Found>, LlmError> {
        let error = match self.ask(batch) {
            Ok(labels) => return Ok(find(batch.len(), &labels)),
            Err(e) => e,
        };
        let cut = matches!(&error, LlmError::Unavailable { attempts, .. }
            if attempts.iter().any(|a| a.ends_with(INVALID_OUTPUT)));
        if batch.len() < 2 || !cut {
            return Err(error);
        }
        let (left, right) = batch.split_at(batch.len() / 2);
        let (mut out, mut answered) = (Vec::new(), false);
        for part in [left, right] {
            match self.ask(part) {
                Ok(labels) => {
                    answered = true;
                    out.extend(find(part.len(), &labels));
                }
                Err(LlmError::Other(e)) => return Err(LlmError::Other(e)),
                Err(e) => {
                    log::warning(
                        "label",
                        "label half-batch failed",
                        json!({"error": head(&e.to_string(), 300)}),
                    );
                    out.extend(part.iter().map(|_| Found::NotAsked));
                }
            }
        }
        if answered { Ok(out) } else { Err(error) }
    }

    /// One call for a batch. Short ids (j1..jN) keep the prompt small and stop the model from inventing ids.
    fn ask(&self, batch: &[Job]) -> std::result::Result<Vec<JobLabel>, LlmError> {
        #[derive(Serialize)]
        struct Item<'a> {
            id: String,
            title: &'a Option<String>,
            company: &'a Option<String>,
            location: &'a Option<String>,
            country: &'a Option<String>,
            remote: Option<&'a Value>,
            salary: Option<&'a Value>,
            posted: &'a str,
            text: &'a str,
            years: Option<&'a Value>,
        }
        let items: Vec<Item> = batch
            .iter()
            .enumerate()
            .map(|(n, j)| Item {
                id: format!("j{}", n + 1),
                title: &j.title,
                company: &j.company,
                location: &j.location,
                country: &j.country,
                remote: j.data.get("remote_text"),
                salary: j.data.get("salary"),
                posted: head(j.posted_at.as_deref().unwrap_or(""), 10),
                text: j.data.get("excerpt").and_then(Value::as_str).unwrap_or(""),
                years: j.data.get("req_years"),
            })
            .collect();
        let variables = [
            ("profile", self.cfg.settings.label.profile.as_str()),
            (
                "work_authorized",
                &self.cfg.policy.work_authorized_countries.join(", "),
            ),
            ("jobs", &dumps(&items)),
        ];
        Ok(self
            .router
            .complete_as::<LabelBatch>("label", &variables, false)?
            .data
            .0)
    }

    fn save(&self, job: &Job) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET data_json = ? WHERE id = ?",
            params![dumps(&job.data), job.id],
        )?;
        Ok(())
    }

    fn to(&self, job: &Job, state: &str, from: &str, data: Option<&Value>) -> Result<()> {
        transition(
            self.conn,
            self.clock,
            Entity::Job,
            &job.id,
            state,
            Some(from),
            "label",
            data,
        )?;
        Ok(())
    }

    /// The model left this job out: it is tried again, but not for ever (each try costs tokens).
    fn miss(&self, mut job: Job) -> Result<()> {
        let misses = job.data.get("label_misses").and_then(Value::as_i64).unwrap_or(0) + 1;
        job.data.insert("label_misses".into(), misses.into());
        self.save(&job)?;
        if misses >= MAX_MISSES {
            let why = json!({"rule": "label_missing", "misses": misses});
            self.to(&job, "dropped", "prefiltered", Some(&why))?;
            self.conn.execute(
                "UPDATE jobs SET drop_rule = 'label_missing' WHERE id = ?",
                [&job.id],
            )?;
        }
        Ok(())
    }

    fn store(&self, mut job: Job, label: &JobLabel, now: Timestamp, res: &mut LabelResult) -> Result<()> {
        let lc = &self.cfg.settings.label;
        let said = |k: &str| job.data.get(k).and_then(Value::as_str);
        let parts = [
            job.title.as_deref(),
            job.location.as_deref(),
            said("remote_text"),
            said("description"),
        ];
        let text = parts
            .into_iter()
            .flatten()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let mut checked = verify(label, &text, job.posted_at.as_deref(), now);
        let failed = gate(&checked, lc);
        if let Some(gate) = &failed {
            checked.insert("gate".into(), gate.clone().into());
        }
        let score = checked["score"].as_i64().unwrap_or(0);
        let data = json!({"score": score, "action": label.action});
        job.data.insert("label".into(), Value::Object(checked));
        self.save(&job)?;
        self.to(&job, "labeled", "prefiltered", Some(&data))?;
        res.labeled += 1;
        let fits = score >= lc.shortlist_threshold && label.action != "skip" && failed.is_none();
        if job.protected || fits {
            self.to(&job, "shortlisted", "labeled", None)?;
            res.shortlisted += 1;
            res.protected += usize::from(job.protected);
        } else {
            self.to(&job, "skipped", "labeled", None)?;
            res.skipped += 1;
        }
        Ok(())
    }
}
