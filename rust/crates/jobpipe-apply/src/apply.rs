//! Applying, the VM side of the browser worker (`services/apply.py`, ADR 0007, 0016).
//!
//! ```text
//! ready (+ approved CV) --schedule--> filling --fill result--> decide_apply():
//!     submit   -> the side-effect key is reserved -> submitting --submit result--> applied | submit_unknown | apply_failed
//!     ask      -> awaiting_approval --Approve--> submitting
//!     dry_run  -> awaiting_approval with a report --OK--> ready
//!     defer    -> ready (the cap is reached, or paused)
//!     block    -> withdrawn (already applied, or the truth gate)
//! ```
//!
//! The worker never decides: it scans, fills what is resolved here, and clicks only when told. Every submit reserves its
//! key in `side_effects` first, so it happens at most once (ADR 0014). What goes wrong is in [`crate::setbacks`], the
//! owner's side in [`crate::pending`].

use std::collections::{BTreeSet, HashMap, HashSet};

use jobpipe_collect::source::{py_str, truthy};
use jobpipe_collect::text::norm_company;
use jobpipe_core::clock::{Clock, iso, local, shift};
use jobpipe_core::config::{Config, Level};
use jobpipe_core::control::{SideEffects, get_flag, is_dry_run, is_paused, set_flag};
use jobpipe_core::events::transition;
use jobpipe_core::http::hostname;
use jobpipe_core::notifier::{Buttons, Notifier};
use jobpipe_core::pystr::head;
use jobpipe_core::queue::{self, NewTask, Queue};
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result};
use jobpipe_services::failures::{STUCK_H, place, stuck_sites};
use jobpipe_services::lax;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::app_data::{self, AppData};
use crate::cards::read;
use crate::forms::{Application, FormField, Resolution, resolve};
use crate::kb::Kb;
use crate::limits::{
    applied_today, cap_allows, captcha_name, form_url, host_paused, platform_of, policy_level,
    side_effect_key,
};
use crate::pending::approval_text;
use crate::policy::{ApplyFacts, Decision, Route, decide_apply};
use crate::questions;
use crate::setbacks::{gone_or_login, heal_lost_fills, heal_lost_submits, retry_unknown, worker_broken};

pub const FILL: &str = "apply.fill";
pub const SUBMIT: &str = "apply.submit";
/// The queue task and the platform of an application sent by e-mail (`services/email_apply.py`, ADR 0047).
pub const EMAIL: &str = "apply.email";
pub const PLATFORM: &str = "email";

const CAPTCHA_RETRIES: i64 = 3;
const CAPTCHA_RETRY_MIN: i64 = 30;
const NOTICE_H: i64 = 24;
const MORE_IN_DIGEST: &str = "\nОстальные такие же за сутки придут в дайджесте.";

// --- what the worker reports -----------------------------------------------------------------------------------

/// What a fill and a submit can both run into.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub error: Option<String>,
    /// A challenge stopped it: the owner was away or did not pass it in time.
    pub captcha: bool,
    /// Which check was met, also when the owner passed it.
    pub captcha_kind: Option<String>,
    /// The posting is closed, expired or 404.
    pub gone: bool,
    /// The site wants the owner signed in.
    pub login: bool,
    /// The site refuses us (403, 429, a spam filter).
    pub blocked: bool,
    /// The worker could not run its browser.
    pub infra: bool,
    /// A path on the VM.
    pub screenshot: Option<String>,
}

impl Report {
    pub(crate) fn why(&self) -> &str {
        self.error.as_deref().unwrap_or("")
    }

    pub(crate) fn shot(&self) -> Option<&str> {
        self.screenshot.as_deref().filter(|s| !s.is_empty())
    }

    /// ` (hCaptcha)`, or nothing when the worker could not tell.
    fn captcha_label(&self) -> String {
        match captcha_name(self.captcha_kind.as_deref()) {
            "" => String::new(),
            name => format!(" ({name})"),
        }
    }

    /// Event data with the kind of captcha met, if any.
    fn with_captcha_kind(&self, mut data: Value) -> Value {
        if let Some(kind) = self.captcha_kind.as_deref().filter(|k| !k.is_empty()) {
            data["captcha_kind"] = kind.into();
        }
        data
    }
}

impl lax::Answer for Report {
    fn read(f: &mut lax::Fields) -> Self {
        Self {
            error: f.maybe_string("error"),
            captcha: f.boolean_or("captcha", false),
            captcha_kind: f.maybe_string("captcha_kind"),
            gone: f.boolean_or("gone", false),
            login: f.boolean_or("login", false),
            blocked: f.boolean_or("blocked", false),
            infra: f.boolean_or("infra", false),
            screenshot: f.maybe_string("screenshot"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(try_from = "Map<String, Value>")]
pub struct FillResult {
    pub ok: bool,
    pub report: Report,
}

impl lax::Answer for FillResult {
    fn read(f: &mut lax::Fields) -> Self {
        Self {
            ok: f.boolean("ok"),
            report: Report::read(f),
        }
    }
}

impl TryFrom<Map<String, Value>> for FillResult {
    type Error = String;

    fn try_from(object: Map<String, Value>) -> std::result::Result<Self, String> {
        lax::read(&object)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(try_from = "Map<String, Value>")]
pub struct SubmitResult {
    /// The submit button was pressed.
    pub clicked: bool,
    /// A confirmation was seen afterwards.
    pub confirmed: bool,
    /// The form differs from the approved one.
    pub changed: bool,
    pub new_fields: Vec<FormField>,
    pub report: Report,
}

impl lax::Answer for SubmitResult {
    fn read(f: &mut lax::Fields) -> Self {
        Self {
            clicked: f.boolean_or("clicked", false),
            confirmed: f.boolean_or("confirmed", false),
            changed: f.boolean_or("changed", false),
            new_fields: Vec::new(),
            report: Report::read(f),
        }
    }
}

impl TryFrom<Map<String, Value>> for SubmitResult {
    type Error = String;

    fn try_from(object: Map<String, Value>) -> std::result::Result<Self, String> {
        let mut result: Self = lax::read(&object)?;
        if let Some(fields) = object.get("new_fields") {
            result.new_fields = Deserialize::deserialize(fields).map_err(|e| format!("new_fields: {e}"))?;
        }
        Ok(result)
    }
}

// --- shared by the three modules -------------------------------------------------------------------------------

/// The job of an application.
pub(crate) struct Job {
    pub id: String,
    pub state: String,
    pub protected: bool,
    pub source: Option<String>,
    pub company: Option<String>,
    pub title: Option<String>,
    pub url: String,
    pub country: Option<String>,
    pub data: Value,
}

impl Job {
    pub fn of(conn: &Connection, app_id: &str) -> Result<Self> {
        let mut q = conn.prepare_cached(
            "SELECT j.id, j.state, j.protected, j.source, j.company, j.title, j.url, j.country, j.data_json \
             FROM jobs j JOIN applications a ON a.job_id = j.id WHERE a.id = ?",
        )?;
        let row = q.query_row([app_id], |r| {
            let job = Self {
                id: r.get(0)?,
                state: r.get(1)?,
                protected: r.get(2)?,
                source: r.get(3)?,
                company: r.get(4)?,
                title: r.get(5)?,
                url: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                country: r.get(7)?,
                data: Value::Null,
            };
            Ok((job, r.get::<_, String>(8)?))
        });
        let (mut job, raw) = row
            .optional()?
            .ok_or_else(|| Error::NotFound(app_id.to_owned()))?;
        if !raw.is_empty() {
            let bad = |e| Error::Invalid(format!("data of job {}: {e}", job.id));
            job.data = serde_json::from_str(&raw).map_err(bad)?;
        }
        Ok(job)
    }

    /// `Acme — C++ Engineer`
    pub fn heading(&self) -> String {
        heading(self.company.as_deref(), self.title.as_deref())
    }

    pub fn host(&self) -> Option<String> {
        hostname(&self.url)
    }

    pub fn platform(&self) -> Option<&'static str> {
        platform_of(&self.url, self.source.as_deref())
    }

    pub fn form_url(&self) -> String {
        form_url(&self.id, self.source.as_deref(), &self.url)
    }
}

pub(crate) fn heading(company: Option<&str>, title: Option<&str>) -> String {
    format!("{} — {}", company.unwrap_or("None"), title.unwrap_or("None"))
}

pub(crate) fn rowid(conn: &Connection, app_id: &str) -> Result<i64> {
    let sql = "SELECT rowid FROM applications WHERE id = ?";
    Ok(conn.query_row(sql, [app_id], |r| r.get(0))?)
}

pub(crate) fn side_effects<'a>(conn: &'a Connection, clock: &'a dyn Clock) -> SideEffects<'a> {
    SideEffects {
        conn,
        clock,
        run_id: None,
    }
}

/// Moves an application from the first state to the second; `Null` is no data.
pub(crate) fn step(
    conn: &Connection,
    clock: &dyn Clock,
    app_id: &str,
    [from, to]: [&str; 2],
    actor: &str,
    data: &Value,
) -> Result<()> {
    let data = Some(data).filter(|d| !d.is_null());
    transition(
        conn,
        clock,
        Entity::Application,
        app_id,
        to,
        Some(from),
        actor,
        data,
    )?;
    Ok(())
}

pub(crate) fn ago(clock: &dyn Clock, hours: i64) -> String {
    iso(shift(clock.now(), hours as f64 * -3600.0))
}

pub(crate) fn in_minutes(clock: &dyn Clock, minutes: i64) -> String {
    iso(shift(clock.now(), minutes as f64 * 60.0))
}

/// A condition of a whole site is one fact, not one message per application (ADR 0038). True when the owner has not
/// heard of it for so many hours; the flag then says that he does now.
pub(crate) fn due(conn: &Connection, clock: &dyn Clock, flag: &str, hours: i64) -> Result<bool> {
    if get_flag(conn, flag)?.is_some_and(|last| last >= ago(clock, hours)) {
        return Ok(false);
    }
    set_flag(conn, clock, flag, &iso(clock.now()), "apply")?;
    Ok(true)
}

/// The screenshot, if any, then the message.
pub(crate) fn send(notifier: &dyn Notifier, text: &str, shot: Option<&str>, buttons: &Buttons) {
    if let Some(path) = shot {
        notifier.send_file(path, "Скриншот формы");
    }
    notifier.send_card(text, false, buttons);
}

pub(crate) fn enqueue(
    queue: &Queue,
    kind: &str,
    payload: &Value,
    key: &str,
    max_attempts: i64,
) -> Result<()> {
    let task = NewTask {
        kind,
        payload,
        key: Some(key),
        delay_s: 0.0,
        max_attempts,
    };
    queue::enqueue(queue.conn, queue.clock, &task)?;
    Ok(())
}

/// The unanswered questions of a form that hold it.
pub(crate) fn required(form: &Value) -> Vec<&Value> {
    let open = form["unanswered"].as_array().into_iter().flatten();
    open.filter(|f| truthy(&f["required"])).collect()
}

/// Every unanswered question of a form.
pub(crate) fn unanswered(form: &Value) -> &[Value] {
    form["unanswered"].as_array().map_or(&[], Vec::as_slice)
}

fn decided(d: &Decision) -> Value {
    json!({"route": d.route, "reasons": d.reasons})
}

/// The decision of a form whose questions went to the queue: `refill_answerable` looks for these words.
pub(crate) fn waits_for_answers(n: usize) -> Value {
    json!({"route": Route::Ask, "reasons": [format!("{n} question(s) without an answer in the KB")]})
}

fn approve_buttons(rowid: i64) -> Buttons {
    vec![vec![
        ("🚀 Отправить".into(), format!("s:ok:{rowid}")),
        ("✋ Не отправлять".into(), format!("s:no:{rowid}")),
    ]]
}

// --- 1. schedule -----------------------------------------------------------------------------------------------

/// The sites where everything failed the same way.
struct Sites {
    /// They wait: how many failed, and why.
    stuck: HashMap<String, (usize, &'static str)>,
    /// These and the ones whose wait is over: one application is the test, the rest go after its result.
    unproven: HashSet<String>,
    /// Where an application is on its way now.
    testing: HashSet<String>,
}

impl Sites {
    fn read(conn: &Connection, clock: &dyn Clock, after: Option<i64>) -> Result<Self> {
        let unproven: HashSet<String> = stuck_sites(conn, clock, after, true)?.into_keys().collect();
        let mut testing = HashSet::new();
        if !unproven.is_empty() {
            let mut q = conn.prepare(
                "SELECT a.data_json, j.url FROM applications a JOIN jobs j ON j.id = a.job_id \
                 WHERE a.state IN ('filling', 'submitting')",
            )?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let (data, url): (String, Option<String>) = (r.get(0)?, r.get(1)?);
                testing.insert(place(
                    AppData::from_json(&data)?.platform(),
                    url.as_deref().unwrap_or(""),
                ));
            }
        }
        Ok(Self {
            stuck: stuck_sites(conn, clock, after, false)?,
            unproven,
            testing,
        })
    }
}

/// Sends ready (and approved) applications to the worker, `limit` at most, and returns their ids. Every ready one is
/// looked at: the first ones may all be capped or deferred.
pub fn schedule(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    queue: &Queue,
    notifier: &dyn Notifier,
    limit: usize,
) -> Result<Vec<String>> {
    if is_paused(conn)? {
        return Ok(Vec::new());
    }
    heal_lost_fills(conn, clock)?;
    heal_lost_submits(conn, clock, cfg, notifier)?;
    let mut sites = Sites::read(conn, clock, cfg.policy.pause_site_after_failures)?;
    let ready = conn
        .prepare("SELECT id, data_json FROM applications WHERE state = 'ready' ORDER BY updated_at")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
    let mut sent = Vec::new();
    for (app_id, raw) in ready {
        if sent.len() >= limit {
            break;
        }
        let data = AppData::from_json(&raw)?;
        if may_start(conn, clock, cfg, &app_id, &data)?
            && start(conn, cfg, queue, notifier, &mut sites, &app_id, data)?
        {
            sent.push(app_id);
        }
    }
    Ok(sent)
}

/// Whether it is the turn of a ready application at all, wherever it goes.
fn may_start(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    app_id: &str,
    data: &AppData,
) -> Result<bool> {
    if cfg.policy.require_cv_approval && !data.approved_cv() {
        return Ok(false);
    }
    if data
        .deferred_until()
        .is_some_and(|t| t > iso(clock.now()).as_str())
    {
        return Ok(false);
    }
    // one dry-run report per application until the dry run is switched off
    if data.dry_run_done() && is_dry_run(conn, data.platform().unwrap_or(""))? {
        return Ok(false);
    }
    if data.artifact("pdf").is_none() && !data.manual() {
        // forms reject a .tex: back to draft, the next tailor run renders the PDF
        let why = json!({"reason": "no PDF CV"});
        step(conn, clock, app_id, ["ready", "tailoring"], "apply", &why)?;
        step(conn, clock, app_id, ["tailoring", "draft"], "apply", &Value::Null)?;
        return Ok(false);
    }
    cap_allows(conn, clock, &cfg.policy, app_id)
}

/// Sends one application where it goes. False when nothing may go there, or a person has to.
fn start(
    conn: &Connection,
    cfg: &Config,
    queue: &Queue,
    notifier: &dyn Notifier,
    sites: &mut Sites,
    app_id: &str,
    mut data: AppData,
) -> Result<bool> {
    let clock = queue.clock;
    let job = Job::of(conn, app_id)?;
    let target = address_of(&job.url, &job.data);
    let platform = if target.is_some() {
        Some(PLATFORM)
    } else {
        job.platform()
    };
    if host_paused(conn, clock, &job.host().unwrap_or_default())? {
        return Ok(false);
    }
    let site = place(platform, &job.url);
    if let Some((n, cause)) = sites.stuck.get(&site) {
        stuck_note(conn, clock, notifier, &site, *n, cause)?;
        return Ok(false);
    }
    if sites.unproven.contains(&site) && sites.testing.contains(&site) {
        return Ok(false);
    }
    if target.is_none() && telegram_only(&job.url, &job.data) {
        // the worker would only find that out three days in a row
        data.set_platform(platform);
        data.set_owner_manual(true);
        app_data::save(conn, app_id, &data)?;
        let why = json!({"error": "no apply link: a Telegram post without a form"});
        step(conn, clock, app_id, ["ready", "filling"], "apply", &Value::Null)?;
        step(conn, clock, app_id, ["filling", "apply_failed"], "apply", &why)?;
        return Ok(false);
    }
    let Some(platform) = platform.filter(|p| cfg.policy.apply_platforms.iter().any(|x| x == p)) else {
        if !data.manual_notified() {
            let text = format!(
                "Подай вручную: {}\n{}\n(платформа {}: автоподачи нет). CV и письмо в карточке выше.",
                job.heading(),
                job.url,
                platform.unwrap_or("неизвестна")
            );
            notifier.send(&text, false);
            data.set_manual_notified(true);
            app_data::save(conn, app_id, &data)?;
        }
        return Ok(false);
    };
    data.set_platform(Some(platform));
    data.set_attempt(data.attempt() + 1);
    app_data::save(conn, app_id, &data)?;
    step(conn, clock, app_id, ["ready", "filling"], "apply", &Value::Null)?;
    if let Some(target) = target {
        // no form to fill: decided here, sent by the VM's queue
        decide_email(conn, cfg, queue, notifier, app_id, &job, &target)?;
        return Ok(true);
    }
    // The fill task of an earlier attempt may still wait. Left alive, it is filled long after this one, and its stale
    // result trips on_fill_result.
    let key = format!("fill:{app_id}:{}", data.attempt());
    conn.execute(
        "UPDATE tasks SET status = 'dead', last_error = 'superseded by a newer fill attempt', lease_owner = NULL, \
         lease_until = NULL, updated_at = ? WHERE type = ? AND status IN ('pending', 'running') \
         AND json_extract(payload_json, '$.app_id') = ? AND idempotency_key != ?",
        params![iso(clock.now()), FILL, app_id, key],
    )?;
    let payload = json!({"app_id": app_id, "platform": platform, "url": job.form_url()});
    enqueue(queue, FILL, &payload, &key, 2)?;
    sites.testing.insert(site);
    Ok(true)
}

/// (address, plain) when a job is applied to by e-mail. Not plain: the post asks for more than a CV.
pub fn address_of(url: &str, data: &Value) -> Option<(String, bool)> {
    let extra = &data["extra"];
    let address = Some(&extra["apply_email"]).filter(|a| truthy(a))?;
    url.contains("news.ycombinator.com/item")
        .then(|| (py_str(address), truthy(&extra["email_plain"])))
}

/// A job known only from a Telegram post that links to nothing outside Telegram: there is no form to fill. A post
/// collected before the links were kept goes to the worker.
pub fn telegram_only(url: &str, data: &Value) -> bool {
    let host = hostname(url).unwrap_or_default();
    let on = |domain| {
        host.strip_suffix(domain)
            .is_some_and(|s| s.is_empty() || s.ends_with('.'))
    };
    (on("t.me") || on("telegram.me")) && data["extra"]["links"] == json!([])
}

fn stuck_note(
    conn: &Connection,
    clock: &dyn Clock,
    notifier: &dyn Notifier,
    site: &str,
    n: usize,
    cause: &str,
) -> Result<()> {
    if due(conn, clock, &format!("stuck.noted.{site}"), STUCK_H)? {
        let text = format!(
            "⏸ {site}: {n} заявок подряд не прошли по одной причине ({cause}). Новые туда не отправляю {STUCK_H} ч \
             после последней неудачи, потом попробую снова."
        );
        notifier.send(&text, true);
    }
    Ok(())
}

fn decide_email(
    conn: &Connection,
    cfg: &Config,
    queue: &Queue,
    notifier: &dyn Notifier,
    app_id: &str,
    job: &Job,
    (address, plain): &(String, bool),
) -> Result<()> {
    let clock = queue.clock;
    let mut d = decide_apply(&cfg.policy, &facts_for(conn, clock, cfg, app_id)?);
    if d.route == Route::Submit && !plain {
        d = Decision {
            route: Route::Ask,
            reasons: vec!["the post asks for more than a CV".into()],
        };
    }
    let mut data = app_data::load(conn, app_id)?;
    data.set_form(json!({}));
    data.set_decision(decided(&d));
    app_data::save(conn, app_id, &data)?;
    match d.route {
        Route::Submit => {
            start_submit(conn, queue, app_id, "filling")?;
        }
        Route::Ask => {
            let to = ["filling", "awaiting_approval"];
            step(conn, clock, app_id, to, "apply", &json!({"reasons": d.reasons}))?;
            let text = format!(
                "✉️ Заявка письмом на {address}: {}\n{}\nПочему нужен ты: {}. «Отправить» шлёт CV и письмо как есть.",
                job.heading(),
                job.url,
                d.reasons.join("; ")
            );
            notifier.send_card(&text, false, &approve_buttons(rowid(conn, app_id)?));
        }
        Route::Block => {
            let why = json!({"blocked": d.reasons});
            step(conn, clock, app_id, ["filling", "withdrawn"], "apply", &why)?;
        }
        Route::Defer | Route::DryRun => {
            data.set_deferred_until(Some(&in_minutes(clock, 12 * 60)));
            app_data::save(conn, app_id, &data)?;
            let why = json!({"deferred": d.reasons});
            step(conn, clock, app_id, ["filling", "ready"], "apply", &why)?;
            if d.route == Route::DryRun && due(conn, clock, "email.dry_noted", NOTICE_H)? {
                let text = format!(
                    "✉️ Есть отклики письмом (первый на {address}), но для почты включён dry run: ничего не отправлено. \
                     Включить отправку: /dryrun email off"
                );
                notifier.send(&text, false);
            }
        }
    }
    Ok(())
}

// --- 2. the scanned form ---------------------------------------------------------------------------------------

/// Answers the fields the worker scanned and keeps the outcome with the application.
pub fn resolve_for(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    kb: &Kb,
    app_id: &str,
    fields: &[FormField],
) -> Result<Resolution> {
    let job = Job::of(conn, app_id)?;
    let mut data = app_data::load(conn, app_id)?;
    let letter = data.artifact("letter").map(read).transpose()?;
    let cv = data.artifact("pdf").map(|_| format!("artifact:{app_id}:pdf"));
    let about = Application {
        job_country: job.country.as_deref(),
        lang: job.data["lang"].as_str().unwrap_or("en"),
        cv_path: cv.as_deref(),
        letter: letter.as_deref(),
        posting_salary: job.data["salary"].as_str(),
    };
    let today = local(clock.now(), &cfg.settings.timezone)?.date();
    let res = resolve(fields, kb, &cfg.policy, &about, today)?;
    let labels: Map<String, Value> = fields
        .iter()
        .map(|f| (f.key.clone(), f.label.as_str().into()))
        .collect();
    data.set_form(json!({
        "manifest": res.manifest(),
        "hash": res.manifest_hash(),
        "unanswered": res.unanswered,
        "topics_asked": res.topics_asked,
        "topics_preapproved": res.topics_preapproved,
        "labels": labels,
        "required_total": fields.iter().filter(|f| f.required).count(),
    }));
    app_data::save(conn, app_id, &data)?;
    Ok(res)
}

// --- 3. fill result -> decision --------------------------------------------------------------------------------

/// Another application to the same company went out.
fn similar(conn: &Connection, app_id: &str, job: &Job) -> Result<bool> {
    let name = |company: Option<&str>| norm_company(company.unwrap_or(""));
    let ours = name(job.company.as_deref());
    let mut q = conn.prepare(
        "SELECT j.company FROM applications a JOIN jobs j ON j.id = a.job_id WHERE a.id != ? AND a.state IN \
         ('submitting', 'applied', 'submit_unknown', 'replied', 'screening', 'interview', 'offer')",
    )?;
    let others = q
        .query_map([app_id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<Option<String>>>>()?;
    Ok(others.iter().any(|c| name(c.as_deref()) == ours))
}

/// Everything `decide_apply` looks at.
pub fn facts_for(conn: &Connection, clock: &dyn Clock, cfg: &Config, app_id: &str) -> Result<ApplyFacts> {
    let data = app_data::load(conn, app_id)?;
    let job = Job::of(conn, app_id)?;
    let form = data.form();
    let platform = data.platform().unwrap_or("");
    let status = side_effects(conn, clock).status(&side_effect_key(conn, app_id)?)?;
    let topics = |key: &str| -> BTreeSet<String> {
        let list = form[key].as_array().into_iter().flatten();
        list.filter_map(Value::as_str).map(str::to_owned).collect()
    };
    Ok(ApplyFacts {
        platform: platform.to_owned(),
        protected: job.protected || data.manual(),
        dry_run: is_dry_run(conn, platform)?,
        paused: is_paused(conn)?,
        already_applied: matches!(status.as_deref(), Some("done" | "unknown" | "planned")),
        truth_ok: data.blocked().is_empty(),
        // an optional question left empty is sent as it is
        unanswered_questions: required(form).len(),
        similar_role_warning: similar(conn, app_id, &job)?,
        applied_today: applied_today(conn, clock, cfg, platform)?,
        topics_asked: topics("topics_asked"),
        topics_preapproved: topics("topics_preapproved"),
        job_country: job.country,
        posting_salary_known: truthy(&job.data["salary"]),
    })
}

fn add_screenshot(conn: &Connection, app_id: &str, data: &mut AppData, shot: Option<&str>) -> Result<()> {
    let Some(shot) = shot else { return Ok(()) };
    let mut shots: Vec<String> = data.screenshots().into_iter().map(str::to_owned).collect();
    shots.push(shot.to_owned());
    data.set_screenshots(shots);
    app_data::save(conn, app_id, data)
}

/// The worker filled the form, or could not. Returns the decision when there was one to make.
pub fn on_fill_result(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    queue: &Queue,
    notifier: &dyn Notifier,
    app_id: &str,
    r: &FillResult,
) -> Result<Option<Route>> {
    let job = Job::of(conn, app_id)?;
    let mut data = app_data::load(conn, app_id)?;
    add_screenshot(conn, app_id, &mut data, r.report.shot())?;
    if !r.ok {
        not_filled(conn, clock, notifier, app_id, &job, data, &r.report)?;
        return Ok(None);
    }
    if !cap_allows(conn, clock, &cfg.policy, app_id)? {
        // filled while the company's slots ran out: it waits, nothing goes out
        let why = json!({"deferred": ["company application limit"]});
        step(conn, clock, app_id, ["filling", "ready"], "apply", &why)?;
        return Ok(None);
    }
    let d = decide_apply(&cfg.policy, &facts_for(conn, clock, cfg, app_id)?);
    let mut data = app_data::load(conn, app_id)?;
    // New questions go to the LLM batch of the next apply run first (ADR 0032); the owner hears only of what it could
    // not answer.
    let company = job.company.as_deref();
    questions::record(conn, clock, app_id, company, unanswered(data.form()))?;
    data.set_decision(decided(&d));
    app_data::save(conn, app_id, &data)?;
    let shot = r.report.shot();
    let text = || approval_text(&job.heading(), &job.url, &data, &d.reasons);
    match d.route {
        Route::Submit => {
            start_submit(conn, queue, app_id, "filling")?;
        }
        Route::Ask => {
            let to = ["filling", "awaiting_approval"];
            step(conn, clock, app_id, to, "apply", &json!({"reasons": d.reasons}))?;
            let quiet = !cfg.policy.approval_cards && policy_level(&cfg.policy) == Level::L2;
            // when quiet, an answer in /questions refills it and it goes out alone
            if !quiet || job.protected {
                send(notifier, &text(), shot, &approve_buttons(rowid(conn, app_id)?));
            }
        }
        Route::DryRun => {
            let to = ["filling", "awaiting_approval"];
            step(conn, clock, app_id, to, "apply", &json!({"dry_run": true}))?;
            let text = format!("🧪 DRY RUN — форма заполнена, но НЕ отправлена:\n{}", text());
            let seen = ("👌 Понятно".into(), format!("s:dry:{}", rowid(conn, app_id)?));
            send(notifier, &text, shot, &vec![vec![seen]]);
        }
        Route::Defer => {
            // a pause just waits for /resume; the daily cap waits 12 hours
            if !is_paused(conn)? {
                data.set_deferred_until(Some(&in_minutes(clock, 12 * 60)));
                app_data::save(conn, app_id, &data)?;
            }
            let why = json!({"deferred": d.reasons});
            step(conn, clock, app_id, ["filling", "ready"], "apply", &why)?;
        }
        Route::Block => {
            let why = json!({"blocked": d.reasons});
            step(conn, clock, app_id, ["filling", "withdrawn"], "apply", &why)?;
            let text = format!(
                "⛔ Подача остановлена: {}\n{}",
                job.heading(),
                d.reasons.join("\n")
            );
            notifier.send(&text, false);
        }
    }
    Ok(Some(d.route))
}

fn not_filled(
    conn: &Connection,
    clock: &dyn Clock,
    notifier: &dyn Notifier,
    app_id: &str,
    job: &Job,
    mut data: AppData,
    r: &Report,
) -> Result<()> {
    if r.infra {
        return worker_broken(conn, clock, notifier, app_id, r.why(), "filling");
    }
    if r.gone || r.login || r.blocked {
        return gone_or_login(conn, clock, notifier, app_id, job, r, "filling");
    }
    if r.captcha && data.captcha_retries() < CAPTCHA_RETRIES {
        // The worker moves on to other sites and this one is tried again: a fresh page often has no challenge.
        data.set_captcha_retries(data.captcha_retries() + 1);
        data.set_deferred_until(Some(&in_minutes(clock, CAPTCHA_RETRY_MIN)));
        app_data::save(conn, app_id, &data)?;
        let why = r.with_captcha_kind(json!({"deferred": ["captcha not solved"], "captcha": true}));
        return step(conn, clock, app_id, ["filling", "ready"], "worker", &why);
    }
    let why = r.with_captcha_kind(json!({"error": head(r.why(), 300), "captcha": r.captcha}));
    step(conn, clock, app_id, ["filling", "apply_failed"], "worker", &why)?;
    // A failure is not a message (ADR 0038): the owner hears at once only of what he can pass, the rest is in the
    // daily summary and /pending.
    if r.captcha {
        let what = format!("🧩 Капча/проверка{}", r.captcha_label());
        captcha_notice(conn, clock, notifier, job, &data, r, &what)?;
    }
    Ok(())
}

/// Once a day per site: the platform, or the host for the generic applier.
fn captcha_notice(
    conn: &Connection,
    clock: &dyn Clock,
    notifier: &dyn Notifier,
    job: &Job,
    data: &AppData,
    r: &Report,
    what: &str,
) -> Result<()> {
    let platform = data
        .platform()
        .filter(|p| !p.is_empty())
        .or_else(|| job.platform());
    let site = match platform {
        Some(p) if p != "generic" => p.to_owned(),
        _ => job.host().unwrap_or_else(|| "site".into()),
    };
    if due(conn, clock, &format!("captcha.noted.{site}"), NOTICE_H)? {
        let text = format!(
            "{what}: {}\n{}\n{}{MORE_IN_DIGEST}",
            job.heading(),
            r.why(),
            job.url
        );
        send(notifier, &text, r.shot(), &Buttons::new());
    }
    Ok(())
}

// --- 4. submit -------------------------------------------------------------------------------------------------

/// Reserves the key, then hands the submit out. False when the key is taken: never submit twice.
pub(crate) fn start_submit(conn: &Connection, queue: &Queue, app_id: &str, from: &str) -> Result<bool> {
    let clock = queue.clock;
    let key = side_effect_key(conn, app_id)?;
    let sql = "SELECT state FROM applications WHERE id = ?";
    let state: String = conn.query_row(sql, [app_id], |r| r.get(0))?;
    if state != from {
        // a late result: nothing is reserved for a submit that will not be
        return Err(Error::StaleState(format!(
            "application {app_id} is {state}, expected {from}"
        )));
    }
    if !side_effects(conn, clock).plan(&key, "submit", &json!({"app_id": app_id}))? {
        return Ok(false);
    }
    let mut data = app_data::load(conn, app_id)?;
    data.set_submit_attempt(data.submit_attempt() + 1); // a returned form may be approved again
    app_data::save(conn, app_id, &data)?;
    step(conn, clock, app_id, [from, "submitting"], "apply", &Value::Null)?;
    let task = format!("submit:{app_id}:{}", data.submit_attempt());
    if data.platform() == Some(PLATFORM) {
        enqueue(queue, EMAIL, &json!({"app_id": app_id}), &task, 1)?;
        return Ok(true);
    }
    let job = Job::of(conn, app_id)?;
    let payload = json!({
        "app_id": app_id,
        "platform": data.platform(),
        "url": job.form_url(),
        "title": job.title,
        "manifest_hash": data.form()["hash"],
    });
    enqueue(queue, SUBMIT, &payload, &task, 1)?;
    Ok(true)
}

/// Nothing went out: the reservation is dropped. None to drop (a duplicate result, or already reset) is fine.
pub(crate) fn forget_reservation(se: &SideEffects, key: &str) -> Result<()> {
    settle(se, key, "reset", "apply")
}

/// [`SideEffects::resolve`] for a key that may not exist.
pub(crate) fn settle(se: &SideEffects, key: &str, outcome: &str, actor: &str) -> Result<()> {
    match se.resolve(key, outcome, actor) {
        Err(Error::NotFound(_)) => Ok(()),
        done => done,
    }
}

/// What came of a submit: `applied`, `unknown` (the owner checks), `retry`, `failed`, `refill`, `changed`, `infra`,
/// `gone`, `blocked` or `login`. Only before the click is the reservation dropped.
pub fn on_submit_result(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    kb: Option<&Kb>,
    notifier: &dyn Notifier,
    app_id: &str,
    r: &SubmitResult,
) -> Result<&'static str> {
    let job = Job::of(conn, app_id)?;
    let key = side_effect_key(conn, app_id)?;
    let se = side_effects(conn, clock);
    let mut data = app_data::load(conn, app_id)?;
    let report = &r.report;
    add_screenshot(conn, app_id, &mut data, report.shot())?;
    if !r.clicked {
        forget_reservation(&se, &key)?;
        if r.changed {
            if let Some(kb) = kb.filter(|_| !r.new_fields.is_empty()) {
                resolve_for(conn, clock, cfg, kb, app_id, &r.new_fields)?;
            }
            return form_changed(conn, clock, notifier, app_id, &job, report);
        }
        if report.infra {
            worker_broken(conn, clock, notifier, app_id, report.why(), "submitting")?;
            return Ok("infra");
        }
        if report.gone || report.login || report.blocked {
            gone_or_login(conn, clock, notifier, app_id, &job, report, "submitting")?;
            return Ok(match report {
                Report { gone: true, .. } => "gone",
                Report { blocked: true, .. } => "blocked",
                _ => "login",
            });
        }
        let mut why = json!({"error": head(report.why(), 300)});
        if report.captcha {
            why["captcha"] = true.into();
        }
        let why = report.with_captcha_kind(why);
        step(
            conn,
            clock,
            app_id,
            ["submitting", "apply_failed"],
            "worker",
            &why,
        )?;
        if report.captcha {
            let what = format!("🧩 Капча{}, ничего не ушло", report.captcha_label());
            captcha_notice(conn, clock, notifier, &job, &data, report, &what)?;
        }
        return Ok("failed");
    }
    let (title, url) = (job.heading(), &job.url);
    if r.confirmed {
        se.mark(&key, "done")?;
        let met = report.with_captcha_kind(Value::Null);
        step(conn, clock, app_id, ["submitting", "applied"], "worker", &met)?;
        let text = format!("✅ Отправлено: {title}\n{url}");
        send(notifier, &text, report.shot(), &Buttons::new());
        return Ok("applied");
    }
    se.mark(&key, "unknown")?;
    let why = json!({"error": head(report.why(), 300)});
    step(
        conn,
        clock,
        app_id,
        ["submitting", "submit_unknown"],
        "worker",
        &why,
    )?;
    if retry_unknown(conn, clock, cfg, app_id, "no confirmation after the click")? {
        return Ok("retry");
    }
    let text = format!(
        "❓ Нажал «отправить», но подтверждения не видно: {title}\n{url}\n\
         Проверь на сайте и реши: jobpipe effects resolve {key} done|failed"
    );
    send(notifier, &text, report.shot(), &Buttons::new());
    Ok("unknown")
}

/// The form is not the approved one, and nothing was clicked.
fn form_changed(
    conn: &Connection,
    clock: &dyn Clock,
    notifier: &dyn Notifier,
    app_id: &str,
    job: &Job,
    r: &Report,
) -> Result<&'static str> {
    let mut data = app_data::load(conn, app_id)?;
    let automatic = data.decision()["route"] == Route::Submit.as_str(); // not the owner's Approve
    let refill = automatic && data.changed_refills() < 1;
    if refill {
        // The answers moved on since the fill: filled again once, quietly, through decide_apply() like the first time.
        data.set_changed_refills(data.changed_refills() + 1);
        data.clear(&["form", "decision"]);
        app_data::save(conn, app_id, &data)?;
    }
    let (back, why) = (
        ["submitting", "awaiting_approval"],
        json!({"reason": "form changed"}),
    );
    step(conn, clock, app_id, back, "worker", &why)?;
    if refill {
        let why = json!({"refill": "form changed"});
        step(conn, clock, app_id, ["awaiting_approval", "ready"], "apply", &why)?;
        return Ok("refill");
    }
    let n = required(data.form()).len();
    if n > 0 {
        // New required questions go to the question queue, not to a card the owner cannot act on. Once they are
        // answered, refill_answerable() sends the application back to be filled.
        let company = job.company.as_deref();
        questions::record(conn, clock, app_id, company, unanswered(data.form()))?;
        data.set_decision(waits_for_answers(n));
        app_data::save(conn, app_id, &data)?;
        return Ok("changed");
    }
    let text = format!(
        "🔄 Форма изменилась с момента заполнения, проверь заново:\n{}",
        approval_text(&job.heading(), &job.url, &data, &[])
    );
    send(notifier, &text, r.shot(), &approve_buttons(rowid(conn, app_id)?));
    Ok("changed")
}
