//! Telegram cards for shortlisted jobs and applications, and what their buttons do (`services/cards.py`).
//!
//! Callback data stays under Telegram's 64 bytes by using the rowid: `j:<action>:<rowid>` for a job card, `t:`/`tp:` in
//! the /todo and /protected queues, `u:` to take a tap back, `r:` for a rating and `a:` for an application.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use jobpipe_collect::source::{py_str, truthy};
use jobpipe_collect::text::norm_company;
use jobpipe_core::clock::{Clock, iso, local};
use jobpipe_core::config::Config;
use jobpipe_core::events::{Event, create, record, transition};
use jobpipe_core::notifier::{Buttons, Notifier};
use jobpipe_core::pystr::head;
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result};
use rusqlite::{Connection, OptionalExtension, Params, Row, params};
use serde_json::{Value, json};

use crate::app_data::{self, AppData};
use crate::limits::{company_key, platform_of, sent_rows, slots_left};
use crate::protect;

fn button(label: impl Into<String>, data: String) -> (String, String) {
    (label.into(), data)
}

/// What the cards show of a job. The description stays in the database.
#[derive(Debug, Clone)]
pub struct Job {
    pub rowid: i64,
    pub id: String,
    pub state: String,
    pub protected: bool,
    pub source: Option<String>,
    pub company: Option<String>,
    pub title: Option<String>,
    pub url: Option<String>,
    pub location: Option<String>,
    pub country: Option<String>,
    /// `Null` when it is not labeled.
    pub label: Value,
    card_sent: bool,
}

const JOB: &str = "SELECT j.rowid, j.id, j.state, j.protected, j.source, j.company, j.title, j.url, j.location, \
                   j.country, json_extract(j.data_json, '$.label'), json_extract(j.data_json, '$.card_sent') FROM jobs j";
const SCORE: &str = "CAST(COALESCE(json_extract(j.data_json, '$.label.score'), 0) AS INTEGER)";

impl Job {
    fn from_row(r: &Row) -> rusqlite::Result<Self> {
        let label: Option<String> = r.get(10)?;
        Ok(Self {
            rowid: r.get(0)?,
            id: r.get(1)?,
            state: r.get(2)?,
            protected: r.get(3)?,
            source: r.get(4)?,
            company: r.get(5)?,
            title: r.get(6)?,
            url: r.get(7)?,
            location: r.get(8)?,
            country: r.get(9)?,
            label: label
                .and_then(|l| serde_json::from_str(&l).ok())
                .unwrap_or_default(),
            card_sent: r.get::<_, Option<bool>>(11)?.unwrap_or(false),
        })
    }

    fn select(conn: &Connection, rest: &str, args: impl Params) -> Result<Vec<Self>> {
        let mut q = conn.prepare(&format!("{JOB} {rest}"))?;
        let rows = q.query_map(args, Self::from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn by_rowid(conn: &Connection, rowid: i64) -> Result<Option<Self>> {
        Ok(Self::select(conn, "WHERE j.rowid = ?", [rowid])?.pop())
    }

    pub fn score(&self) -> i64 {
        self.label["score"].as_i64().unwrap_or(0)
    }

    /// `Acme — C++ Engineer`
    pub fn heading(&self) -> String {
        let shown = |v: &Option<String>| v.clone().unwrap_or_else(|| "None".into());
        format!("{} — {}", shown(&self.company), shown(&self.title))
    }

    fn platform(&self) -> Option<&'static str> {
        platform_of(self.url.as_deref().unwrap_or(""), self.source.as_deref())
    }

    fn shield(&self) -> &'static str {
        if self.protected { "🛡 " } else { "" }
    }
}

pub fn card_text(job: &Job) -> String {
    let label = &job.label;
    let word = |key: &str| label[key].as_str().unwrap_or("");
    let track = match word("track") {
        "hft" => "HFT",
        "cpp" => "C++",
        "local" => "KZ",
        "other" => "другое",
        t @ ("bigtech" | "infra" | "backend") => t,
        _ => "",
    };
    let visa = match word("visa") {
        "explicit" => "виза ✓",
        "relocation_only" => "релокация",
        "no" => "без визы",
        "unknown" => "виза ?",
        _ => "",
    };
    let remote = match word("remote_scope") {
        "kz" => "remote из KZ ✓",
        "worldwide" => "remote worldwide",
        "emea" => "remote EMEA",
        "listed" => "remote (страны списком)",
        "n/a" => "офис",
        _ => "",
    };
    let place = [&job.location, &job.country]
        .into_iter()
        .flatten()
        .find(|p| !p.is_empty());
    let about = [place.map_or("", |p| p), track, visa, remote];
    let about: Vec<&str> = about.into_iter().filter(|x| !x.is_empty()).collect();
    let points = |key: &str| py_str(&label["breakdown"][key]);
    let mut lines = vec![
        format!("{}{}", job.shield(), job.heading()),
        about.join(" · "),
        format!(
            "Оценка {}/100 (уровень {}, стек {}, легальность {}, деньги {}, свежесть {}) · {}",
            py_str(&label["score"]),
            points("level"),
            points("stack"),
            points("legal"),
            points("comp"),
            points("fresh"),
            py_str(&label["action"]),
        ),
    ];
    if truthy(&label["reason"]) {
        lines.push(py_str(&label["reason"]));
    }
    for (key, title) in [("visa_evidence", "Виза"), ("remote_evidence", "Remote")] {
        if truthy(&label[key]) {
            lines.push(format!("{title}: «{}»", py_str(&label[key])));
        }
    }
    lines.push(job.url.clone().unwrap_or_default());
    lines.join("\n")
}

/// Protecting a company is a command only, never a button.
pub fn card_buttons(rowid: i64, protected: bool) -> Buttons {
    let first = if protected {
        button("🛠 Подготовить черновик", format!("j:draft:{rowid}"))
    } else {
        button("✅ В работу", format!("j:go:{rowid}"))
    };
    vec![
        vec![first],
        vec![button("⏭ Пропустить", format!("j:skip:{rowid}"))],
    ]
}

/// Cards for protected jobs and those scoring at least `min_score`: each job once, best first, at most `max_cards` in
/// one run. The rest stay on the shortlist.
pub fn send_cards(
    conn: &Connection,
    notifier: &dyn Notifier,
    job_ids: &[String],
    min_score: i64,
    max_cards: usize,
) -> Result<usize> {
    let mut jobs = Vec::new();
    for id in job_ids {
        let job = Job::select(conn, "WHERE j.id = ? AND j.state = 'shortlisted'", [id])?.pop();
        jobs.extend(job.filter(|j| !j.card_sent && (j.protected || j.score() >= min_score)));
    }
    jobs.sort_by_key(|j| std::cmp::Reverse((j.score(), j.protected)));
    let mut sent = 0;
    for job in jobs.iter().take(max_cards) {
        if notifier.send_card(&card_text(job), false, &card_buttons(job.rowid, job.protected)) {
            conn.execute(
                "UPDATE jobs SET data_json = json_set(data_json, '$.card_sent', json('true')) WHERE id = ?",
                [&job.id],
            )?;
            sent += 1;
        }
    }
    if jobs.len() > max_cards {
        let more = jobs.len() - max_cards;
        notifier.send(
            &format!("…и ещё {more} вакансий в шортлисте без карточки: /shortlist"),
            true,
        );
    }
    Ok(sent)
}

fn today(clock: &dyn Clock, cfg: &Config) -> Result<jiff::civil::Date> {
    Ok(local(clock.now(), &cfg.settings.timezone)?.date())
}

/// «В работу», «Черновик», «Пропустить», or protecting the company. Returns what the owner is told.
pub fn handle_job_action(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    action: &str,
    rowid: i64,
) -> Result<String> {
    let Some(job) = Job::by_rowid(conn, rowid)? else {
        return Ok("Вакансия не найдена (возможно, удалена очисткой).".into());
    };
    let title = job.heading();
    match action {
        "go" | "draft" => take(conn, clock, &job, action == "draft"),
        "skip" if job.state != "shortlisted" => Ok(format!("{title}: уже {}.", job.state)),
        "skip" => {
            let from = Some("shortlisted");
            transition(conn, clock, Entity::Job, &job.id, "skipped", from, "owner", None)?;
            Ok(format!("⏭ {title}: пропущена."))
        }
        "prot" => {
            let company = job.company.as_deref().unwrap_or("");
            if company.trim().is_empty() {
                // an entry without a name would protect nothing
                return Ok("У вакансии не указана компания. Добавь её сам: /protect <компания>.".into());
            }
            let dir = cfg.home.join("config");
            let added = protect::protect(&dir, conn, clock, today(clock, cfg)?, company)?;
            let how = if added {
                "добавлена в protected"
            } else {
                "уже в protected"
            };
            Ok(format!("🛡 {company}: {how}."))
        }
        _ => Ok("Неизвестное действие.".into()),
    }
}

/// Makes the application draft; tailoring takes it from there.
fn take(conn: &Connection, clock: &dyn Clock, job: &Job, manual: bool) -> Result<String> {
    let title = job.heading();
    if !matches!(job.state.as_str(), "shortlisted" | "labeled") {
        return Ok(format!(
            "{title}: сейчас в состоянии {}, в работу не беру.",
            job.state
        ));
    }
    if job.protected && !manual {
        return Ok("Это protected-компания: только черновик вручную.".into());
    }
    let company = norm_company(job.company.as_deref().unwrap_or(""));
    let company = if company.is_empty() { "unknown" } else { &company };
    let mut key = format!("apply:{company}:{}", job.id);
    let mut app_id = format!("app:{}", job.id);
    let old: i64 = conn.query_row(
        "SELECT count(*) FROM applications WHERE job_id = ? AND state = 'withdrawn'",
        [&job.id],
        |r| r.get(0),
    )?;
    if old > 0 {
        // taken back with «Вернуть» before: a new attempt
        key += &format!(":r{old}");
        app_id += &format!(":r{old}");
    }
    let sql = "SELECT 1 FROM applications WHERE idempotency_key = ?";
    if conn.query_row(sql, [&key], |_| Ok(())).optional()?.is_some() {
        return Ok(format!("{title}: заявка уже создана."));
    }
    // «В работу» is the owner's one decision: CV and letter need no second approval. They still pass the truth gate,
    // and the submit still goes through decide_apply().
    let data = if manual {
        json!({"manual": true})
    } else {
        json!({"manual": false, "approved_cv": true})
    };
    let columns = [("job_id", job.id.clone().into()), ("idempotency_key", key.into())];
    create(
        conn,
        clock,
        Entity::Application,
        &app_id,
        "owner",
        &columns,
        &data,
    )?;
    Ok(if manual {
        format!("🛠 {title}: черновик готовлю, подашь сам.")
    } else {
        format!("✅ {title}: в работе — CV, письмо и подача без тебя.")
    })
}

// --- /todo and /protected: one decision at a time, in one message ----------------------------------------------

/// Shortlisted jobs without an application that wait for the owner, best first. /todo holds the unprotected ones from
/// `label.todo_min_score` up to what goes by itself (`policy.auto_approve_min_score`); /protected the others. A company
/// whose application limit is used up is not offered until its cooldown ends.
///
/// `NOT IN`, not `NOT EXISTS`: applications has no index on job_id, so EXISTS reads the whole table for every job.
pub fn todo_rows(conn: &Connection, clock: &dyn Clock, cfg: &Config, protected: bool) -> Result<Vec<Job>> {
    let policy = &cfg.policy;
    let least = if protected {
        cfg.settings.label.protected_min_score
    } else {
        cfg.settings.label.todo_min_score
    };
    let rest = format!(
        "WHERE j.state = 'shortlisted' AND j.protected = ? AND {SCORE} >= ? \
         AND j.id NOT IN (SELECT job_id FROM applications WHERE state != 'withdrawn') \
         ORDER BY COALESCE(json_extract(j.data_json, '$.later_at'), '') ASC, {SCORE} DESC, j.rowid"
    );
    let mut jobs = Job::select(conn, &rest, params![protected, least])?;
    let (sent, now) = (sent_rows(conn)?, clock.now());
    let mut full: HashMap<String, bool> = HashMap::new();
    jobs.retain(|job| {
        let company = company_key(job.company.as_deref());
        let full = full.entry(company).or_insert_with_key(|company| {
            slots_left(&sent, now, policy, Some(company), "").is_some_and(|left| left <= 0)
        });
        let good = policy.auto_approve_min_score.is_some_and(|s| job.score() >= s);
        let goes_alone = good && !job.protected && may_apply(cfg, job);
        !*full && !goes_alone
    });
    Ok(jobs)
}

/// jobpipe applies on the job's platform.
fn may_apply(cfg: &Config, job: &Job) -> bool {
    let platform = job.platform();
    platform.is_some_and(|p| cfg.policy.apply_platforms.iter().any(|x| x == p))
}

/// The next decision. `note` is the result of the tap before, `undo` its (action, rowid) for «Вернуть».
pub fn todo_card(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    note: &str,
    undo: Option<(&str, i64)>,
    protected: bool,
) -> Result<(String, Buttons)> {
    let jobs = todo_rows(conn, clock, cfg, protected)?;
    let undo = undo.map(|(action, rowid)| vec![button("↩️ Вернуть", format!("u:{action}:{rowid}"))]);
    let note = if note.is_empty() {
        String::new()
    } else {
        format!("{note}\n\n")
    };
    let Some(job) = jobs.first() else {
        let done = if protected {
            "✅ Protected-вакансий в очереди нет."
        } else {
            "✅ Решать нечего: все вакансии разобраны."
        };
        return Ok((format!("{note}{done}"), undo.into_iter().collect()));
    };
    let (t, heading) = if protected {
        ("tp", "🛡 Protected ждут решения")
    } else {
        ("t", "🗂 Ждут решения")
    };
    let (label, action) = if job.protected {
        ("🛠 Черновик", "draft")
    } else {
        ("✅ В работу", "go")
    };
    let id = job.rowid;
    let mut buttons = vec![
        vec![
            button(label, format!("{t}:{action}:{id}")),
            button("⏭ Пропустить", format!("{t}:skip:{id}")),
        ],
        vec![button("➡️ Позже", format!("{t}:later:{id}"))],
    ];
    buttons.extend(undo);
    let text = format!("{note}{heading}: {}\n\n{}", jobs.len(), card_text(job));
    Ok((text, buttons))
}

/// «Позже»: the job goes to the end of the queue and stays shortlisted.
pub fn todo_later(conn: &Connection, clock: &dyn Clock, rowid: i64) -> Result<()> {
    let id: Option<String> = conn
        .query_row(
            "UPDATE jobs SET data_json = json_set(data_json, '$.later_at', ?) WHERE rowid = ? RETURNING id",
            params![iso(clock.now()), rowid],
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = id else { return Ok(()) };
    let event = Event {
        entity: "job",
        entity_id: &id,
        kind: "later",
        actor: "owner",
        ..Event::default()
    };
    record(conn, clock, &event)?;
    Ok(())
}

/// Forgets every «Позже» of a queue: it starts again from the highest score, as /protected does on each call.
pub fn todo_restart(conn: &Connection, protected: bool) -> Result<()> {
    conn.execute(
        "UPDATE jobs SET data_json = json_remove(data_json, '$.later_at') WHERE state = 'shortlisted' \
         AND protected = ? AND json_extract(data_json, '$.later_at') IS NOT NULL",
        [protected],
    )?;
    Ok(())
}

/// «Вернуть»: takes the last tap back while nothing has gone out.
pub fn undo_job_action(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    action: &str,
    rowid: i64,
) -> Result<String> {
    let Some(job) = Job::by_rowid(conn, rowid)? else {
        return Ok("Вакансия не найдена.".into());
    };
    let title = job.heading();
    Ok(match action {
        "skip" if job.state != "skipped" => format!("{title}: уже {}.", job.state),
        "skip" => {
            let from = Some("skipped");
            transition(
                conn,
                clock,
                Entity::Job,
                &job.id,
                "shortlisted",
                from,
                "owner",
                None,
            )?;
            format!("↩️ {title}: снова ждёт решения.")
        }
        "go" | "draft" => {
            let app: Option<(String, String)> = conn
                .query_row(
                    "SELECT id, state FROM applications WHERE job_id = ? AND state != 'withdrawn' \
                     ORDER BY created_at DESC LIMIT 1",
                    [&job.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((id, state)) = app else {
                return Ok(format!("{title}: заявки нет."));
            };
            if !matches!(state.as_str(), "draft" | "tailoring" | "ready") {
                return Ok(format!(
                    "{title}: заявка уже у воркера ({state}), вернуть нельзя."
                ));
            }
            withdraw(conn, clock, &id, Some(&state))?;
            format!("↩️ {title}: заявка отозвана, вакансия снова ждёт решения.")
        }
        "prot" => {
            let company = job.company.as_deref().unwrap_or("");
            let dir = cfg.home.join("config");
            protect::unprotect(&dir, conn, clock, today(clock, cfg)?, company)?;
            format!("↩️ {company}: убрана из protected.")
        }
        "later" => {
            conn.execute(
                "UPDATE jobs SET data_json = json_remove(data_json, '$.later_at') WHERE rowid = ? \
                 AND json_extract(data_json, '$.later_at') IS NOT NULL",
                [rowid],
            )?;
            format!("↩️ {title}: снова первая в очереди.")
        }
        _ => "Нечего возвращать.".into(),
    })
}

fn withdraw(conn: &Connection, clock: &dyn Clock, app_id: &str, from: Option<&str>) -> Result<()> {
    let app = Entity::Application;
    transition(conn, clock, app, app_id, "withdrawn", from, "owner", None)?;
    Ok(())
}

/// One message after a labeling run instead of a card per job. None when nothing was shortlisted.
pub fn label_summary(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    shortlisted: &[String],
) -> Result<Option<(String, Buttons)>> {
    if shortlisted.is_empty() {
        return Ok(None);
    }
    let waiting = todo_rows(conn, clock, cfg, false)?;
    let new: HashSet<&str> = shortlisted.iter().map(String::as_str).collect();
    let (all, queue) = (new.len(), waiting.len());
    let undecided = waiting.iter().filter(|j| new.contains(j.id.as_str())).count();
    let text = match cfg.policy.auto_approve_min_score {
        Some(score) => format!(
            "🔎 Новых в шортлисте: {all}\n• берёт в работу сам (≥{score}): {}\n\
             • ждут твоего решения: {undecided} (всего в очереди {queue})",
            all - undecided
        ),
        None => format!("🔎 Новых в шортлисте: {all} · в очереди решений {queue}"),
    };
    let mut buttons = Buttons::new();
    if queue > 0 {
        buttons.push(vec![button(format!("🗂 Разобрать ({queue})"), "t:next:0".into())]);
    }
    Ok(Some((text, buttons)))
}

fn app_event(
    conn: &Connection,
    clock: &dyn Clock,
    id: &str,
    kind: &str,
    by: &str,
    data: Value,
) -> Result<()> {
    let event = Event {
        entity: "application",
        entity_id: id,
        kind,
        actor: by,
        data: Some(&data),
        ..Event::default()
    };
    record(conn, clock, &event)?;
    Ok(())
}

/// `policy.auto_approve_min_score`: takes high-scoring shortlisted jobs into work and approves their CVs, as the
/// owner's tap would. Never a protected company, and only on platforms jobpipe applies on. `make` false: only approve.
/// Returns (applications created, ready applications approved).
pub fn auto_approve(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    make: bool,
) -> Result<(usize, usize)> {
    let Some(threshold) = cfg.policy.auto_approve_min_score else {
        return Ok((0, 0));
    };
    const LABELED: &str = "CAST(json_extract(j.data_json, '$.label.score') AS INTEGER)";
    let mut created = 0;
    let rest = format!(
        "WHERE j.state = 'shortlisted' AND j.protected = 0 AND {LABELED} >= ? \
         AND j.id NOT IN (SELECT job_id FROM applications) ORDER BY {LABELED} DESC"
    );
    let jobs = if make {
        Job::select(conn, &rest, [threshold])?
    } else {
        Vec::new()
    };
    // Compared here: SQLite's lower() leaves Cyrillic alone.
    let mut busy: HashSet<String> = HashSet::new();
    if !jobs.is_empty() {
        let mut q = conn.prepare(
            "SELECT DISTINCT j.company FROM applications a JOIN jobs j ON j.id = a.job_id \
             WHERE a.state NOT IN ('withdrawn', 'rejected')",
        )?;
        for company in q.query_map([], |r| r.get::<_, Option<String>>(0))? {
            busy.insert(company_key(company?.as_deref()));
        }
    }
    for job in jobs.iter().filter(|j| may_apply(cfg, j)) {
        if created >= cfg.policy.auto_approve_per_run {
            break;
        }
        // One automatic application per company at a time, the best job first: five to one employer in a day look like
        // spam. The owner can still tap more.
        let company = company_key(job.company.as_deref());
        if busy.contains(&company) || !take(conn, clock, job, false)?.starts_with('✅') {
            continue;
        }
        busy.insert(company);
        let app_id = format!("app:{}", job.id);
        let mut data = app_data::load(conn, &app_id)?;
        data.set_auto_approved(true);
        app_data::save(conn, &app_id, &data)?;
        let why = json!({"score": job.label["score"], "threshold": threshold});
        app_event(conn, clock, &app_id, "auto_selected", "policy", why)?;
        created += 1;
    }
    let mut q = conn.prepare(&format!(
        "SELECT a.id, a.data_json FROM applications a JOIN jobs j ON j.id = a.job_id WHERE a.state = 'ready' \
         AND j.protected = 0 AND {LABELED} >= ?"
    ))?;
    let ready = q
        .query_map([threshold], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
    let mut approved = 0;
    for (id, raw) in ready {
        let mut data = AppData::from_json(&raw)?;
        if data.approved_cv() || data.manual() || !data.blocked().is_empty() {
            continue;
        }
        data.set_approved_cv(true);
        data.set_auto_approved(true);
        app_data::save(conn, &id, &data)?;
        let what = json!({"what": "cv_letter", "threshold": threshold});
        app_event(conn, clock, &id, "approved", "policy", what)?;
        approved += 1;
    }
    Ok((created, approved))
}

// --- rating labels: does the owner agree with 30 random ones? --------------------------------------------------

pub const RATING_SAMPLE: usize = 30;

/// A random labeled job to rate; `rnd` is in [0, 1). None when the sample is full or nothing is left.
pub fn next_rating_card(conn: &Connection, rnd: f64) -> Result<Option<(String, Buttons)>> {
    let done: i64 = conn.query_row(
        "SELECT COUNT(DISTINCT entity_id) FROM events WHERE entity = 'job' AND kind = 'rated'",
        [],
        |r| r.get(0),
    )?;
    if done >= RATING_SAMPLE as i64 {
        return Ok(None); // more votes would shift the percentage
    }
    let rowids: Vec<i64> = conn
        .prepare(
            "SELECT rowid FROM jobs WHERE state IN ('labeled', 'shortlisted', 'skipped') \
             AND json_extract(data_json, '$.label') IS NOT NULL \
             AND id NOT IN (SELECT entity_id FROM events WHERE entity = 'job' AND kind = 'rated')",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let Some(rowid) = rowids.get((rnd * rowids.len() as f64) as usize) else {
        return Ok(None);
    };
    let Some(job) = Job::by_rowid(conn, *rowid)? else {
        return Ok(None);
    };
    let text = format!(
        "Оценка разметки {}/30. Согласен с решением «{}»?\n\n{}",
        done + 1,
        job.state,
        card_text(&job)
    );
    let buttons = vec![vec![
        button("👍 Согласен", format!("r:up:{rowid}")),
        button("👎 Нет", format!("r:down:{rowid}")),
    ]];
    Ok(Some((text, buttons)))
}

pub fn record_rating(conn: &Connection, clock: &dyn Clock, rowid: i64, vote: &str) -> Result<String> {
    let sql = "SELECT id FROM jobs WHERE rowid = ?";
    let id: Option<String> = conn.query_row(sql, [rowid], |r| r.get(0)).optional()?;
    let Some(id) = id else {
        return Ok("Вакансия не найдена.".into());
    };
    let event = Event {
        entity: "job",
        entity_id: &id,
        kind: "rated",
        actor: "owner",
        data: Some(&json!({"vote": vote})),
        ..Event::default()
    };
    record(conn, clock, &event)?;
    let (up, total) = agreement(conn)?;
    let percent = (100.0 * up as f64 / total as f64).round_ties_even();
    Ok(format!("Записал. Согласие: {up}/{total} ({percent}%)."))
}

/// Votes for the labels, and all votes.
pub fn agreement(conn: &Connection) -> Result<(i64, i64)> {
    Ok(conn.query_row(
        "SELECT COUNT(CASE WHEN json_extract(data_json, '$.vote') = 'up' THEN 1 END), COUNT(*) FROM events \
         WHERE entity = 'job' AND kind = 'rated'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

// --- application approval cards --------------------------------------------------------------------------------

/// `Path.read_text()`, which turns every line end into `\n`.
pub(crate) fn read(path: &str) -> Result<String> {
    let text = std::fs::read_to_string(path).map_err(|e| Error::Invalid(format!("{path}: {e}")))?;
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// The items of a list as text; anything else is an empty list.
fn texts(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().map(py_str).collect()
}

fn application_text(conn: &Connection, app_id: &str) -> Result<(String, AppData)> {
    let data = app_data::load(conn, app_id)?;
    let of = "WHERE j.id = (SELECT job_id FROM applications WHERE id = ?)";
    let job = Job::select(conn, of, [app_id])?;
    let job = job.first().ok_or_else(|| Error::NotFound(app_id.to_owned()))?;
    let plan: Value = match data.artifact("plan").filter(|p| Path::new(p).exists()) {
        Some(path) => {
            serde_json::from_str(&read(path)?).map_err(|e| Error::Invalid(format!("{path}: {e}")))?
        }
        None => Value::Null,
    };
    let letter = match data.artifact("letter").map(Path::new) {
        None => String::new(),
        Some(path) if path.is_file() => read(&path.to_string_lossy())?,
        Some(path) => {
            let name = path.file_name().unwrap_or_default();
            format!("(файла письма нет: {})", name.to_string_lossy())
        }
    };
    let mut lines = vec![
        format!("{}Заявка: {}", job.shield(), job.heading()),
        job.url.clone().unwrap_or_default(),
        String::new(),
    ];
    if truthy(&plan["summary"]) {
        lines.extend([format!("Summary: {}", py_str(&plan["summary"])), String::new()]);
    }
    let diff = texts(&plan["diff"]);
    if !diff.is_empty() {
        lines.push("Отличия от канонического CV:".into());
        lines.extend(diff.iter().take(12).map(|d| format!("  {}", head(d, 150))));
        if diff.len() > 12 {
            lines.push(format!("  …ещё {}", diff.len() - 12));
        }
        lines.push(String::new());
    }
    let gaps = texts(&plan["plan"]["gaps"]);
    if !gaps.is_empty() {
        lines.push(format!("Пробелы: {}", gaps[..gaps.len().min(5)].join("; ")));
    }
    if !letter.is_empty() {
        lines.extend([String::new(), "Письмо:".into(), letter]);
    }
    lines.extend(data.notes().iter().take(5).map(|n| format!("ℹ️ {n}")));
    Ok((lines.join("\n"), data))
}

/// What the owner approves: the summary, what differs from the canonical CV, the gaps, the letter and the notes.
pub fn application_card_text(conn: &Connection, app_id: &str) -> Result<String> {
    Ok(application_text(conn, app_id)?.0)
}

/// The CV as a file, then the card with Approve.
pub fn send_application_card(conn: &Connection, notifier: &dyn Notifier, app_id: &str) -> Result<bool> {
    let (text, data) = application_text(conn, app_id)?;
    let sql = "SELECT rowid FROM applications WHERE id = ?";
    let rowid: i64 = conn.query_row(sql, [app_id], |r| r.get(0))?;
    if let Some(pdf) = data.artifact("pdf") {
        notifier.send_file(pdf, "CV (PDF)");
    } else if let Some(tex) = data.artifact("tex") {
        notifier.send_file(tex, "CV (LaTeX: tectonic не установлен)");
    }
    let buttons = vec![
        vec![
            button("✅ Одобрить", format!("a:ok:{rowid}")),
            button("🔁 Переделать", format!("a:redo:{rowid}")),
        ],
        vec![button("🗑 Отменить", format!("a:cancel:{rowid}"))],
    ];
    Ok(notifier.send_card(&text, false, &buttons))
}

pub fn handle_app_action(conn: &Connection, clock: &dyn Clock, action: &str, rowid: i64) -> Result<String> {
    let app: Option<(String, String, String)> = conn
        .query_row(
            "SELECT id, state, data_json FROM applications WHERE rowid = ?",
            [rowid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((id, state, raw)) = app else {
        return Ok("Заявка не найдена.".into());
    };
    let mut data = AppData::from_json(&raw)?;
    Ok(match action {
        "ok" if state != "ready" => format!("Заявка в состоянии {state}: одобрять нечего."),
        "ok" => {
            data.set_approved_cv(true);
            app_data::save(conn, &id, &data)?;
            app_event(
                conn,
                clock,
                &id,
                "approved",
                "owner",
                json!({"what": "cv_letter"}),
            )?;
            "✅ CV и письмо одобрены. Подача — S4 (по политике автономии).".into()
        }
        "redo" => {
            data.clear(&["approved_cv"]);
            data.set_blocked(Vec::new());
            app_data::save(conn, &id, &data)?;
            if state == "ready" {
                let app = Entity::Application;
                transition(conn, clock, app, &id, "tailoring", Some("ready"), "owner", None)?;
                transition(conn, clock, app, &id, "draft", Some("tailoring"), "owner", None)?;
            } else if state != "draft" {
                return Ok(format!("Заявка в состоянии {state}: переделать нельзя."));
            }
            "🔁 Переделаю при следующем запуске тейлоринга (раз в час) или командой `jobpipe run tailor`."
                .into()
        }
        "cancel" if matches!(state.as_str(), "withdrawn" | "rejected" | "offer") => {
            format!("Заявка уже {state}.")
        }
        "cancel" => {
            withdraw(conn, clock, &id, None)?;
            "🗑 Заявка отменена.".into()
        }
        _ => "Неизвестное действие.".into(),
    })
}
