//! `run tailor` (`services/tailor.py`): a draft application gets its CV and cover letter, then an approval card.
//!
//! The LLM only chooses among the facts of the knowledge base. What it words itself, the summary and the letter, passes
//! the truth gate or is not used: the headline stands in for the summary, and a letter that fails twice blocks the
//! application until the owner decides.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use jobpipe_core::clock::{Clock, iso, shift};
use jobpipe_core::config::Config;
use jobpipe_core::control::is_paused;
use jobpipe_core::events::transition;
use jobpipe_core::notifier::{Buttons, Notifier};
use jobpipe_core::pyjson::dumps;
use jobpipe_core::pystr::{head, repr, split, squeeze, strip};
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result, log};
use jobpipe_services::lax::{Answer, Fields};
use jobpipe_services::llm::{LlmError, Router};
use rusqlite::{Connection, OptionalExtension};
use serde::{Serialize, Serializer};
use serde_json::ser::PrettyFormatter;
use serde_json::{Value, json};

use crate::app_data::{self, AppData};
use crate::cards::{auto_approve, send_application_card};
use crate::kb::{Contribution, Fact, FactKind, Kb, Role, RoleKind};
use crate::limits::{cap_allows, company_cap};
use crate::live::protect_live;
use crate::questions::today;
use crate::render::{CvContent, render_one_page};
use crate::truth::{Context, TruthGate, TruthReport};
use crate::{Rx, rx_case};

const MAX_LETTER_WORDS: usize = 150;
const FALLBACK_BULLETS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanBullet {
    pub fact_id: String,
    /// The index of one of the fact's wordings.
    pub phrasing: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Requirement {
    pub requirement: String,
    pub fact_ids: Vec<String>,
}

/// What the CV shows, as the LLM chose it. The fields stand in the order of the Python model: prompts quote them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TailorPlan {
    pub variant: String,
    pub summary: String,
    pub bullets: Vec<PlanBullet>,
    pub skills_order: Vec<String>,
    pub requirements: Vec<Requirement>,
    pub gaps: Vec<String>,
}

impl Default for TailorPlan {
    fn default() -> Self {
        Self {
            variant: "generic".into(),
            summary: String::new(),
            bullets: Vec::new(),
            skills_order: Vec::new(),
            requirements: Vec::new(),
            gaps: Vec::new(),
        }
    }
}

impl Answer for PlanBullet {
    fn read(f: &mut Fields) -> Self {
        Self {
            fact_id: f.string("fact_id"),
            phrasing: f.int_or("phrasing", 0),
        }
    }
}

impl Answer for Requirement {
    fn read(f: &mut Fields) -> Self {
        Self {
            requirement: f.string("requirement"),
            fact_ids: f.strings("fact_ids"),
        }
    }
}

impl Answer for TailorPlan {
    fn read(f: &mut Fields) -> Self {
        Self {
            variant: f.string_or("variant", "generic"),
            summary: f.string_or("summary", ""),
            bullets: f.list("bullets", false),
            skills_order: f.strings("skills_order"),
            requirements: f.list("requirements", false),
            gaps: f.strings("gaps"),
        }
    }
}

struct Letter(String);

impl Answer for Letter {
    fn read(f: &mut Fields) -> Self {
        Self(f.string("letter"))
    }
}

/// How one application went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TailorResult {
    pub app_id: String,
    pub ok: bool,
    /// The claims of the letter that no fact backs.
    pub blocked: Vec<String>,
    pub notes: Vec<String>,
    /// `tex`, `pdf`, `letter` and `plan`, as far as they were made.
    pub artifacts: HashMap<&'static str, String>,
    /// No letter because of a quota or an outage: tried again in the next run.
    pub llm_unavailable: bool,
}

// --- without an LLM ----------------------------------------------------------------------------------------------

fn words(text: &str) -> HashSet<String> {
    static WORD: Rx = LazyLock::new(|| rx_case("[a-zа-я0-9+#]+"));
    let low = text.to_lowercase();
    let found = WORD.find_iter(&low).map(|(a, b)| &low[a..b]);
    found
        .filter(|w| w.chars().count() > 1)
        .map(str::to_owned)
        .collect()
}

/// The `n` facts whose technologies, tags and words overlap the job most.
pub fn fallback_plan(kb: &Kb, job_text: &str, n: usize) -> TailorPlan {
    let (job, job_words) = (job_text.to_lowercase(), words(job_text));
    let score = |f: &&Fact| {
        let tech = f.tech.iter().filter(|t| job.contains(&t.to_lowercase())).count();
        let tags = f
            .tags
            .iter()
            .filter(|t| job_words.contains(&t.to_lowercase()))
            .count();
        let shared = words(&f.statement).intersection(&job_words).count();
        Reverse((tech * 3 + tags * 2 + shared, f.kind == FactKind::Achievement))
    };
    let mut ranked: Vec<&Fact> = kb.facts.iter().collect();
    ranked.sort_by_key(score);
    let bullet = |f: &Fact| PlanBullet {
        fact_id: f.id.clone(),
        phrasing: 0,
    };
    TailorPlan {
        bullets: ranked.into_iter().take(n).map(bullet).collect(),
        ..TailorPlan::default()
    }
}

/// The plan without facts, wordings and skills that do not exist; a plan left with fewer than three bullets takes those
/// of [`fallback_plan`]. The notes tell the owner what was changed.
pub fn clean_plan(kb: &Kb, mut plan: TailorPlan, job_text: &str) -> (TailorPlan, Vec<String>) {
    let (mut notes, mut bullets) = (Vec::new(), Vec::<PlanBullet>::new());
    for b in plan.bullets {
        let Some(fact) = kb.fact(&b.fact_id) else {
            let id = repr(&b.fact_id);
            notes.push(format!("план ссылался на несуществующий факт {id}: убран"));
            continue;
        };
        if bullets.iter().any(|old| old.fact_id == b.fact_id) {
            continue;
        }
        let exists = usize::try_from(b.phrasing).is_ok_and(|i| i < fact.wordings().count());
        bullets.push(PlanBullet {
            phrasing: if exists { b.phrasing } else { 0 },
            ..b
        });
    }
    bullets.truncate(10);
    if bullets.len() < 3 {
        notes
            .push("план LLM слишком короткий: взят детерминированный план по пересечению с вакансией".into());
        let fallback = fallback_plan(kb, job_text, FALLBACK_BULLETS);
        (plan.variant, bullets) = (fallback.variant, fallback.bullets);
    }
    plan.bullets = bullets;
    let skills = kb.profile.skills.0.iter().flat_map(|(_, items)| items);
    let known: HashSet<String> = skills.map(|s| s.to_lowercase()).collect();
    plan.skills_order.retain(|s| known.contains(&s.to_lowercase()));
    (plan, notes)
}

/// The longest run of lines both have, the earliest of equals, as `difflib.SequenceMatcher` finds it.
fn longest_match(a: &[&str], b: &[&str]) -> (usize, usize, usize) {
    let mut best = (0, 0, 0);
    for i in 0..a.len() {
        for j in 0..b.len() {
            let n = a[i..].iter().zip(&b[j..]).take_while(|(x, y)| x == y).count();
            if n > best.2 {
                best = (i, j, n);
            }
        }
    }
    best
}

fn diff(a: &[&str], b: &[&str], out: &mut Vec<String>) {
    let (i, j, n) = longest_match(a, b);
    if n == 0 {
        out.extend(a.iter().map(|l| format!("-{l}")));
        out.extend(b.iter().map(|l| format!("+{l}")));
        return;
    }
    diff(&a[..i], &b[..j], out);
    diff(&a[i + n..], &b[j + n..], out);
}

/// What the tailored CV shows against the canonical one, which has every fact's statement: "+" reworded or moved, "-"
/// left out.
pub fn cv_diff(kb: &Kb, chosen: &[&str]) -> Vec<String> {
    let canon: Vec<&str> = kb.facts.iter().map(|f| f.statement.as_str()).collect();
    let mut out = Vec::new();
    diff(&canon, chosen, &mut out);
    out.retain(|l| !l.starts_with("+++") && !l.starts_with("---"));
    out
}

// --- what the prompts quote: `json.dumps` of the Python models, in their order ----------------------------------

#[derive(Serialize)]
struct FactTold<'a> {
    id: &'a str,
    role: Option<&'a str>,
    wordings: Vec<&'a str>,
    tech: &'a [String],
    tags: &'a [String],
    contribution: &'static str,
}

impl<'a> FactTold<'a> {
    fn of(f: &'a Fact) -> Self {
        Self {
            id: &f.id,
            role: f.role.as_deref(),
            wordings: f.wordings().collect(),
            tech: &f.tech,
            tags: &f.tags,
            contribution: match f.contribution {
                Contribution::Me => "me",
                Contribution::Team => "team",
                Contribution::Led => "led",
            },
        }
    }
}

/// A fact as the letter's prompt has it.
#[derive(Serialize)]
struct FactInShort<'a> {
    id: &'a str,
    wordings: Vec<&'a str>,
    tech: &'a [String],
}

#[derive(Serialize)]
struct RoleTold<'a> {
    id: &'a str,
    employer: &'a str,
    title: &'a str,
    start: &'a str,
    end: Option<&'a str>,
    location: Option<&'a str>,
    kind: &'static str,
    stack: &'a [String],
    link: Option<&'a str>,
}

impl<'a> RoleTold<'a> {
    fn of(r: &'a Role) -> Self {
        Self {
            id: &r.id,
            employer: &r.employer,
            title: &r.title,
            start: &r.start,
            end: r.end.as_deref(),
            location: r.location.as_deref(),
            kind: match r.kind {
                RoleKind::Job => "job",
                RoleKind::Project => "project",
            },
            stack: &r.stack,
            link: r.link.as_deref(),
        }
    }
}

struct Skills<'a>(&'a [(String, Vec<String>)]);

impl Serialize for Skills<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_map(self.0.iter().map(|(group, items)| (group, items)))
    }
}

// --- one application ---------------------------------------------------------------------------------------------

/// The posting's columns.
#[derive(Debug, Clone, Default)]
pub struct Posting {
    pub title: Option<String>,
    pub company: Option<String>,
    pub location: Option<String>,
    pub data: Value,
}

impl Posting {
    fn load(conn: &Connection, id: &str) -> Result<Option<Self>> {
        let sql = "SELECT title, company, location, data_json FROM jobs WHERE id = ?";
        let row = conn.query_row(sql, [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?))
        });
        let Some((title, company, location, raw)) = row.optional()? else {
            return Ok(None);
        };
        let raw = if raw.is_empty() { "{}" } else { &raw };
        let data = serde_json::from_str(raw).map_err(|e| Error::Invalid(format!("data of job {id}: {e}")))?;
        Ok(Some(Self {
            title,
            company,
            location,
            data,
        }))
    }

    fn text(&self) -> String {
        let parts = [
            self.title.as_deref(),
            self.company.as_deref(),
            self.location.as_deref(),
            self.data["description"].as_str(),
        ];
        let parts: Vec<&str> = parts.into_iter().flatten().filter(|p| !p.is_empty()).collect();
        head(&parts.join("\n"), 4000).to_owned()
    }

    fn name(&self) -> String {
        let or_none = |s: &Option<String>| s.clone().unwrap_or_else(|| "None".into());
        format!("{} — {}", or_none(&self.company), or_none(&self.title))
    }
}

/// None when no provider answered.
fn ask<T: Answer>(
    router: &Router,
    task: &str,
    variables: &[(&str, &str)],
) -> Result<std::result::Result<T, String>> {
    match router.complete_as::<T>(task, variables, true) {
        Ok(done) => Ok(Ok(done.data)),
        Err(LlmError::Other(e)) => Err(e),
        Err(e) => Ok(Err(e.to_string())),
    }
}

fn ask_plan(router: &Router, kb: &Kb, job_text: &str) -> Result<std::result::Result<TailorPlan, String>> {
    let skills = dumps(&Skills(&kb.profile.skills.0));
    let roles = dumps(&kb.roles.iter().map(RoleTold::of).collect::<Vec<_>>());
    let facts = dumps(&kb.facts.iter().map(FactTold::of).collect::<Vec<_>>());
    let variables = [
        ("job", job_text),
        ("headline", &kb.profile.headline),
        ("skills", &skills),
        ("roles", &roles),
        ("facts", &facts),
    ];
    ask(router, "tailor", &variables)
}

/// The letter and what the truth gate says of it, after one retry that names the claims to leave out. None: no provider
/// answered.
fn ask_letter(
    router: &Router,
    kb: &Kb,
    gate: &TruthGate,
    job_text: &str,
    plan: &TailorPlan,
    russian: bool,
) -> Result<Option<(String, TruthReport)>> {
    let named = plan.requirements.iter().flat_map(|r| &r.fact_ids);
    let used: HashSet<&String> = plan.bullets.iter().map(|b| &b.fact_id).chain(named).collect();
    let mut facts: Vec<&Fact> = kb.facts.iter().filter(|f| used.contains(&f.id)).collect();
    if facts.is_empty() {
        facts = kb.facts.iter().collect();
    }
    let short = |f: &&'_ Fact| -> String {
        dumps(&FactInShort {
            id: &f.id,
            wordings: f.wordings().collect(),
            tech: &f.tech,
        })
    };
    let facts = format!("[{}]", facts.iter().map(short).collect::<Vec<_>>().join(", "));
    let matches = dumps(&plan.requirements);
    let mut gaps = plan.gaps.clone();
    let mut retried = false;
    loop {
        let told_gaps = dumps(&gaps);
        let variables = [
            ("job", head(job_text, 2500)),
            ("language", if russian { "Russian" } else { "English" }),
            ("matches", &matches),
            ("gaps", &told_gaps),
            ("facts", &facts),
        ];
        let Ok(Letter(said)) = ask(router, "cover_letter", &variables)? else {
            return Ok(None);
        };
        let mut letter = if russian {
            strip(&said).to_owned()
        } else {
            squeeze(&said)
        };
        let words: Vec<&str> = split(&letter).collect();
        if words.len() > MAX_LETTER_WORDS + 20 {
            let cut = words[..MAX_LETTER_WORDS].join(" ");
            letter = format!("{}.", cut.trim_end_matches([',', ';']));
        }
        let report = gate.check(&letter);
        if report.ok() || retried {
            return Ok(Some((letter, report)));
        }
        let banned = report
            .unmatched()
            .map(|c| format!("DO NOT mention: {} (not in the facts)", c.text));
        gaps.extend(banned);
        retried = true;
    }
}

/// `plan.json`: what the approval card shows, and what the LLM had proposed.
#[derive(Serialize)]
struct PlanFile<'a> {
    plan: &'a TailorPlan,
    summary: &'a str,
    diff: &'a [String],
    notes: &'a [String],
    blocked: &'a [String],
}

impl PlanFile<'_> {
    /// `json.dumps(..., ensure_ascii=False, indent=1)`
    fn text(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut ser = serde_json::Serializer::with_formatter(&mut out, PrettyFormatter::with_indent(b" "));
        self.serialize(&mut ser)
            .map_err(|e| Error::Invalid(format!("plan.json: {e}")))?;
        Ok(out)
    }
}

fn write(dir: &Path, name: &str, text: &[u8]) -> Result<String> {
    let path: PathBuf = dir.join(name);
    std::fs::write(&path, text).map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))?;
    Ok(path.to_string_lossy().into_owned())
}

/// Plans, words and renders the CV and the letter of one application, into `data/artifacts/<application>/`.
pub fn tailor_one(
    clock: &dyn Clock,
    cfg: &Config,
    kb: &Kb,
    router: &Router,
    app_id: &str,
    job: &Posting,
) -> Result<TailorResult> {
    static UNSAFE: Rx = LazyLock::new(|| rx_case(r"[^\w.-]+"));
    let mut res = TailorResult {
        app_id: app_id.to_owned(),
        ..TailorResult::default()
    };
    let (job_text, today) = (job.text(), today(clock, cfg)?);
    let allowed = [
        job.company.as_deref().unwrap_or(""),
        job.title.as_deref().unwrap_or(""),
    ];
    let gate = |job_text| {
        let about = Context {
            allowed: &allowed,
            job_text,
        };
        TruthGate::new(kb, about, today)
    };

    let mut plan = TailorPlan::default(); // of no bullets: they are ranked by overlap with the job
    if cfg.settings.tailor.llm_plan {
        match ask_plan(router, kb, &job_text)? {
            Ok(planned) => plan = planned,
            Err(why) => res.notes.push(format!(
                "LLM недоступен для плана ({}): детерминированный план",
                head(&why, 120)
            )),
        }
    }
    let (plan, notes) = clean_plan(kb, plan, &job_text);
    res.notes.extend(notes);

    let mut summary = strip(&plan.summary);
    if !summary.is_empty() {
        let report = gate("")?.check(summary);
        if !report.ok() {
            let claims: Vec<String> = report
                .unmatched()
                .map(|c| format!("{} «{}»", c.kind, c.text))
                .collect();
            res.notes
                .push(format!("summary заменён заголовком: {}", claims.join(", ")));
            summary = "";
        }
    }
    if summary.is_empty() {
        summary = &kb.profile.headline;
    }

    // The letter may name the posting's own stack and numbers in a sentence about the employer; the CV speaks only of
    // the owner, so it keeps the strict gate.
    let russian = job.data["lang"] == "ru";
    let letter = ask_letter(router, kb, &gate(&job_text)?, &job_text, &plan, russian)?;
    res.llm_unavailable = letter.is_none();
    let letter = letter.and_then(|(letter, report)| {
        res.blocked = report
            .unmatched()
            .map(|c| format!("{}: {}", c.kind, c.text))
            .collect();
        // Python also writes the refused letter to letter.txt. Here text the gate refused reaches no file.
        report.ok().then_some(letter)
    });

    let wording = |b: &PlanBullet| {
        let fact = kb.fact(&b.fact_id)?;
        let text = fact.wordings().nth(usize::try_from(b.phrasing).ok()?)?;
        Some((b.fact_id.clone(), text.to_owned()))
    };
    let content = CvContent {
        summary: summary.to_owned(),
        bullets: plan.bullets.iter().filter_map(wording).collect(),
        skills_order: plan.skills_order.clone(),
    };
    let dir = cfg.data_dir().join("artifacts").join(UNSAFE.replace(app_id, "_"));
    let (tex, pdf) = render_one_page(kb, &content, &dir, "cv")?;
    let mut made = vec![("tex", tex.to_string_lossy().into_owned())];
    made.extend(pdf.map(|p| ("pdf", p.to_string_lossy().into_owned())));
    if let Some(letter) = letter.filter(|l| !l.is_empty()) {
        made.push(("letter", write(&dir, "letter.txt", letter.as_bytes())?));
    }
    let chosen: Vec<&str> = content.bullets.iter().map(|(_, w)| w.as_str()).collect();
    let file = PlanFile {
        plan: &plan,
        summary,
        diff: &cv_diff(kb, &chosen),
        notes: &res.notes,
        blocked: &res.blocked,
    };
    made.push(("plan", write(&dir, "plan.json", &file.text()?)?));
    res.artifacts = made.into_iter().collect();
    res.ok = res.blocked.is_empty();
    Ok(res)
}

// --- the pipeline step -------------------------------------------------------------------------------------------

fn blocked_card(job: &Posting, rowid: i64, blocked: &[String]) -> (String, Buttons) {
    let claims: Vec<String> = blocked.iter().map(|b| format!("• {b}")).collect();
    let text = format!(
        "⛔ Проверка правды остановила письмо для {}.\nУтверждения без факта в базе:\n{}\n\
         Если это правда — добавь факт в kb/facts.yaml и нажми «Переделать»; иначе заявка останется черновиком.",
        job.name(),
        claims.join("\n")
    );
    let button = |text: &str, action| (text.to_owned(), format!("a:{action}:{rowid}"));
    (
        text,
        vec![vec![
            button("🔁 Переделать", "redo"),
            button("🗑 Отменить", "cancel"),
        ]],
    )
}

/// An application this long in `tailoring` belongs to a run that is gone.
const STUCK_S: f64 = 3600.0;

/// A run killed halfway (its systemd limit is 30 minutes) left its application in `tailoring` for good: back to draft.
fn free_stuck(conn: &Connection, clock: &dyn Clock) -> Result<()> {
    let mut q = conn.prepare("SELECT id FROM applications WHERE state = 'tailoring' AND updated_at < ?")?;
    let stuck = q
        .query_map([iso(shift(clock.now(), -STUCK_S))], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    for id in stuck {
        let (entity, why) = (Entity::Application, json!({"retry": "interrupted"}));
        transition(
            conn,
            clock,
            entity,
            &id,
            "draft",
            Some("tailoring"),
            "tailor",
            Some(&why),
        )?;
    }
    Ok(())
}

/// Tailors up to `limit` drafts and sends their approval cards.
pub fn run(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    kb: &Kb,
    router: &Router,
    notifier: &dyn Notifier,
    limit: usize,
) -> Result<Vec<TailorResult>> {
    let mut results = Vec::new();
    if is_paused(conn)? {
        return Ok(results);
    }
    free_stuck(conn, clock)?;
    protect_live(conn, clock, cfg, notifier)?; // before new work: none where a process is going on
    auto_approve(conn, clock, cfg, true)?;
    let mut q = conn.prepare(
        "SELECT rowid, id, job_id, data_json FROM applications WHERE state = 'draft' \
         AND json_array_length(COALESCE(json_extract(data_json, '$.blocked'), '[]')) = 0 \
         ORDER BY created_at LIMIT ?",
    )?;
    let apps = q
        .query_map([limit as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<Vec<(i64, String, String, String)>>>()?;
    for (rowid, id, job_id, raw) in apps {
        let Some(job) = Posting::load(conn, &job_id)? else {
            continue;
        };
        let go = |to: &str, expected: &str, data: Option<Value>| {
            let (entity, data) = (Entity::Application, data.as_ref());
            transition(conn, clock, entity, &id, to, Some(expected), "tailor", data).map(drop)
        };
        let capped = company_cap(&cfg.policy, job.company.as_deref()).is_some();
        if capped && !cap_allows(conn, clock, &cfg.policy, &id)? {
            // no CV or letter for a job the company would refuse
            go(
                "withdrawn",
                "draft",
                Some(json!({"reason": "company application limit"})),
            )?;
            continue;
        }
        go("tailoring", "draft", None)?;
        let done = match tailor_one(clock, cfg, kb, router, &id, &job) {
            Ok(done) => done,
            Err(e) => {
                let why = e.to_string();
                go("draft", "tailoring", Some(json!({"error": head(&why, 300)})))?;
                log::error("tailor", "tailoring failed", json!({"app": id, "error": why}));
                notifier.send(
                    &format!("Тейлоринг {} упал: {}", job.name(), head(&why, 200)),
                    false,
                );
                continue;
            }
        };
        if done.llm_unavailable {
            // quietly back, and no further: the next drafts would meet the same quota
            go("draft", "tailoring", Some(json!({"retry": "llm unavailable"})))?;
            break;
        }
        let mut data = AppData::from_json(&raw)?;
        data.set_artifacts(json!(done.artifacts));
        data.set_notes(done.notes.clone());
        data.set_blocked(done.blocked.clone());
        data.set_tailored_at(Some(&iso(clock.now())));
        app_data::save(conn, &id, &data)?;
        if done.blocked.is_empty() {
            go("ready", "tailoring", None)?;
            auto_approve(conn, clock, cfg, false)?; // threshold approvals, before deciding
            let data = app_data::load(conn, &id)?;
            if data.manual() || !data.approved_cv() {
                send_application_card(conn, notifier, &id)?;
            }
        } else {
            // Not tried again by itself, which would repeat the same question every run: the owner adds the missing
            // facts and presses «Переделать».
            go("draft", "tailoring", Some(json!({"blocked": done.blocked})))?;
            data.set_blocked_notified(true);
            app_data::save(conn, &id, &data)?;
            let (text, buttons) = blocked_card(&job, rowid, &done.blocked);
            notifier.send_card(&text, false, &buttons);
        }
        results.push(done);
    }
    Ok(results)
}
