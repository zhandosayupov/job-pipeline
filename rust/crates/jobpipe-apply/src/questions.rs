//! Form questions the knowledge base could not answer (`services/questions.py`, ADR 0030, 0032). Each is asked once,
//! however many applications wait on it, and the owner's words are kept verbatim in `kb/answers.yaml` under a pattern
//! made from the question. Salary and optional fields are not asked here.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock;

use jiff::civil::Date;
use jobpipe_core::clock::{Clock, iso, local, shift};
use jobpipe_core::config::Config;
use jobpipe_core::control::{get_flag, set_flag};
use jobpipe_core::events::transition;
use jobpipe_core::notifier::Buttons;
use jobpipe_core::pyjson::{dumps, dumps_ascii};
use jobpipe_core::pystr::{head, int, is_digits, split, splitlines, squeeze, strip};
use jobpipe_core::pyyaml;
use jobpipe_core::queue::Queue;
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result};
use jobpipe_services::lax::{Answer, Fields};
use jobpipe_services::llm::{LlmError, Router};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::app_data::{self, AppData};
use crate::derive::{Question, WORKED_AT, derive};
use crate::forms::{
    Application, FormField, Kind, pick_many, pick_option, resolve, start_date_from, topic_of,
};
use crate::kb::{self, Kb};
use crate::truth::{Context, TruthGate, casefold};
use crate::{Rx, rx, rx_case};

/// The question whose answer the owner types next.
pub const TEXT_FLAG: &str = "questions.awaiting_text";
const NUDGE_FLAG: &str = "questions.nudged_at";
const NUDGE_S: f64 = 2.0 * 3600.0;
/// A question the LLM works on comes back to the owner's queue after this long.
const LLM_BUSY_S: f64 = 10.0 * 60.0;
/// A choice list up to this long is answered by its buttons.
const MAX_BUTTONS: usize = 12;
/// A list of checkboxes up to this long is ticked with buttons.
const MAX_MULTI: usize = 40;

/// Work the owner has to do, not a fact to state. "Assignment" alone is not one: "inventory, assignment, refresh,
/// disposal" of devices was taken for a test task.
static WORK_ITEM: Rx = LazyLock::new(|| {
    rx(concat!(
        r"exercise|take[- ]?home|(?:coding|technical|home) (?:assignment|challenge|test)|",
        r"(?:complete|submit)\w* (?:the|this|an?|your) assignment|test task|code sample|",
        r"тестов\w* задани",
    ))
});
/// The LLM saying it does not know: never saved as the owner's answer.
static NO_FACT: Rx = LazyLock::new(|| {
    rx(concat!(
        r"provided facts|the facts (?:do not|don't)|",
        r"(?:cannot|can't|unable to) (?:provide|answer|determine)|",
        r"\b(?:is|are) not (?:mentioned|specified|stated|provided)\b|",
        r"no information (?:about|on|regarding)|not (?:mentioned|specified|stated) in the",
    ))
});

/// Whether a form's question asks for a test task or a code sample.
pub fn is_work_item(label: &str) -> bool {
    WORK_ITEM.is_match(label)
}

/// The owner's local date.
pub(crate) fn today(clock: &dyn Clock, cfg: &Config) -> Result<Date> {
    Ok(local(clock.now(), &cfg.settings.timezone)?.date())
}

/// `re.escape`, byte for byte: both versions look a question up by the pattern the other one stored.
fn py_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for c in s.chars() {
        if "()[]{}?*+-|^$\\.&~# \t\n\r\x0b\x0c".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A regex for this question: any white space between its words, the company's name generalised.
pub fn pattern_for(label: &str, company: Option<&str>) -> String {
    let spaced = |s: &str| py_escape(s).replace(r"\ ", r"\s+");
    let text = strip(&squeeze(&label.replace('*', " "))).to_lowercase();
    let mut rx = spaced(&text);
    // "worked at Snowflake?" is about Snowflake only
    if let Some(company) = company.filter(|c| !c.is_empty() && !WORKED_AT.is_match(&text)) {
        let name = spaced(&squeeze(company).to_lowercase());
        if !name.is_empty() {
            rx = rx.replace(&name, ".+");
        }
    }
    format!("^{rx}$")
}

fn list(raw: &str) -> Result<Vec<String>> {
    serde_json::from_str(if raw.is_empty() { "[]" } else { raw })
        .map_err(|e| Error::Invalid(format!("a question's list: {e}")))
}

/// A row of `questions`.
struct Asked {
    id: i64,
    pattern: String,
    label: String,
    kind: String,
    options: Vec<String>,
    state: String,
    answer: Option<String>,
    apps: Vec<String>,
    llm_fails: i64,
}

impl Asked {
    fn select(conn: &Connection, rest: &str, params: impl rusqlite::Params) -> Result<Vec<Self>> {
        let mut q = conn.prepare(&format!(
            "SELECT id, pattern, label, kind, state, answer, llm_fails, options_json, app_ids_json FROM questions {rest}"
        ))?;
        let rows = q.query_map(params, |r| {
            let row = Self {
                id: r.get(0)?,
                pattern: r.get(1)?,
                label: r.get(2)?,
                kind: r.get(3)?,
                state: r.get(4)?,
                answer: r.get(5)?,
                llm_fails: r.get(6)?,
                options: Vec::new(),
                apps: Vec::new(),
            };
            Ok((row, r.get::<_, String>(7)?, r.get::<_, String>(8)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (mut row, options, apps) = row?;
            (row.options, row.apps) = (list(&options)?, list(&apps)?);
            out.push(row);
        }
        Ok(out)
    }

    fn get(conn: &Connection, qid: i64) -> Result<Option<Self>> {
        Ok(Self::select(conn, "WHERE id = ?", [qid])?.pop())
    }

    /// The company and the source of the job whose application asked first.
    fn job(&self, conn: &Connection) -> Result<(String, String)> {
        let Some(app) = self.apps.first() else {
            return Ok(Default::default());
        };
        let sql = "SELECT COALESCE(j.company, ''), COALESCE(j.source, '') FROM jobs j \
                   JOIN applications a ON a.job_id = j.id WHERE a.id = ?";
        let job = conn.query_row(sql, [app], |r| Ok((r.get(0)?, r.get(1)?)));
        Ok(job.optional()?.unwrap_or_default())
    }
}

/// Stores the required unanswered questions of one application. Returns the ids of those to answer now: new ones, and
/// old ones asked again.
pub fn record(
    conn: &Connection,
    clock: &dyn Clock,
    app_id: &str,
    company: Option<&str>,
    unanswered: &[Value],
) -> Result<Vec<i64>> {
    let mut new = Vec::new();
    for f in unanswered {
        let said = |name: &str| f[name].as_str().filter(|s| !s.is_empty());
        // files are the CV and the letter; a test task is reported with the application
        if f["required"] != true || said("kind") == Some("file") || is_work_item(said("label").unwrap_or(""))
        {
            continue;
        }
        let label = f["label"]
            .as_str()
            .ok_or_else(|| Error::Invalid("a form question without a label".into()))?;
        if topic_of(label) == Some("compensation") {
            continue;
        }
        let kind = said("kind").unwrap_or("text");
        let options = match &f["options"] {
            Value::Null => "[]".to_owned(),
            options => dumps(options),
        };
        let pattern = pattern_for(label, company);
        let Some(old) = Asked::select(conn, "WHERE pattern = ?", [&pattern])?.pop() else {
            conn.execute(
                "INSERT INTO questions(pattern, label, kind, options_json, app_ids_json, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?)",
                params![
                    pattern,
                    squeeze(label),
                    kind,
                    options,
                    dumps_ascii(&[app_id]),
                    iso(clock.now())
                ],
            )?;
            new.push(conn.last_insert_rowid());
            continue;
        };
        match old.state.as_str() {
            // Skipped, yet a form still needs it to be sent: back to the owner.
            "skipped" => {
                conn.execute("UPDATE questions SET state = 'open' WHERE id = ?", [old.id])?;
                new.push(old.id);
            }
            // Answered, yet this form still has it open: the saved answer fits none of its options. Asked again with
            // these; the new answer wins over the old one.
            "answered" => {
                conn.execute(
                    "UPDATE questions SET state = 'open', kind = ?, options_json = ?, llm_fails = 0, \
                     auto_tried_at = NULL, llm_queued_at = NULL WHERE id = ?",
                    params![kind, options, old.id],
                )?;
                new.push(old.id);
            }
            _ => {}
        }
        if !old.apps.iter().any(|a| a == app_id) {
            let apps: Vec<&str> = old.apps.iter().map(String::as_str).chain([app_id]).collect();
            conn.execute(
                "UPDATE questions SET app_ids_json = ? WHERE id = ?",
                params![dumps_ascii(&apps), old.id],
            )?;
        }
    }
    Ok(new)
}

/// New questions while others still wait: a reminder at most every 2 hours. True also notes that it was sent.
pub fn nudge_due(conn: &Connection, clock: &dyn Clock) -> Result<bool> {
    let now = clock.now();
    let last = get_flag(conn, NUDGE_FLAG)?.unwrap_or_default();
    if last > iso(shift(now, -NUDGE_S)) {
        return Ok(false);
    }
    set_flag(conn, clock, NUDGE_FLAG, &iso(now), "questions")?;
    Ok(true)
}

/// Open questions in queue order. With a clock, those the LLM works on in the background are left out.
pub fn open_ids(conn: &Connection, clock: Option<&dyn Clock>) -> Result<Vec<i64>> {
    let cutoff = clock.map_or("9999".to_owned(), |c| iso(shift(c.now(), -LLM_BUSY_S)));
    let mut q = conn.prepare(
        "SELECT id FROM questions WHERE state = 'open' AND (llm_queued_at IS NULL OR llm_queued_at < ?) \
         ORDER BY created_at, id",
    )?;
    let ids = q.query_map([cutoff], |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// Open questions the batch pass has not tried.
pub fn untried(conn: &Connection) -> Result<i64> {
    let sql = "SELECT COUNT(*) FROM questions WHERE state = 'open' AND auto_tried_at IS NULL";
    Ok(conn.query_row(sql, [], |r| r.get(0))?)
}

fn close(conn: &Connection, clock: &dyn Clock, qid: i64, answer: &str) -> Result<()> {
    conn.execute(
        "UPDATE questions SET state = 'answered', answer = ?, answered_at = ? WHERE id = ?",
        params![answer, iso(clock.now()), qid],
    )?;
    Ok(())
}

/// Closes the open questions the knowledge base answers by now, and has their applications filled again: the owner is
/// never asked twice.
pub fn sweep(conn: &Connection, clock: &dyn Clock, cfg: &Config, kb: &Kb) -> Result<usize> {
    let today = today(clock, cfg)?;
    let mut closed = 0;
    for q in Asked::select(conn, "WHERE state = 'open'", [])? {
        let kind = Kind::deserialize(&Value::from(q.kind.as_str())).unwrap_or_default();
        let field = FormField {
            key: "#q".into(),
            label: q.label,
            kind: match kind {
                Kind::Email | Kind::Tel | Kind::Url | Kind::File => Kind::Text,
                kind => kind,
            },
            required: true,
            options: q.options,
        };
        let app = Application {
            lang: "en",
            ..Application::default()
        };
        let found = resolve(&[field], kb, &cfg.policy, &app, today)?;
        if let Some(a) = found.answers.first() {
            close(conn, clock, q.id, &a.value)?;
            refill(conn, clock, &q.apps)?;
            closed += 1;
        }
    }
    Ok(closed)
}

fn button(text: impl Into<String>, data: String) -> (String, String) {
    (text.into(), data)
}

/// The first open question as one message the owner answers in place; it then becomes the next question. `note` stands
/// above it.
pub fn next_card(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    note: &str,
) -> Result<(String, Buttons)> {
    let ids = open_ids(conn, Some(clock))?;
    let above = if note.is_empty() {
        String::new()
    } else {
        format!("{note}\n\n")
    };
    let first = ids.first().map(|id| Asked::get(conn, *id)).transpose()?;
    let Some(q) = first.flatten() else {
        let text = format!("{above}✅ Вопросов нет: на всё, что спрашивали формы, ответ есть.");
        return Ok((text, Buttons::new()));
    };
    let id = q.id;
    let mut text = format!(
        "{above}❓ Вопрос 1 из {} — отвечаешь один раз, дальше подставлю сам\n\n{}\n\nЖдут ответа заявок: {}",
        ids.len(),
        q.label,
        q.apps.len()
    );
    let mut buttons = Buttons::new();
    let options = q.options.iter().enumerate();
    if !q.options.is_empty() && q.kind == "checkboxes" && q.options.len() <= MAX_MULTI {
        let chosen: HashSet<i64> = selection(conn, id)?.into_iter().collect();
        let cells: Vec<_> = options
            .map(|(i, o)| {
                let mark = if chosen.contains(&(i as i64)) {
                    "✅"
                } else {
                    "⬜"
                };
                button(format!("{mark} {}", head(o, 28)), format!("q:m:{id}:{i}"))
            })
            .collect();
        buttons.extend(cells.chunks(2).map(<[_]>::to_vec));
        buttons.push(vec![button(
            format!("💾 Готово ({})", chosen.len()),
            format!("q:md:{id}"),
        )]);
        text.push_str("\n\nМожно выбрать несколько: отметь и нажми «Готово».");
    } else if q.options.len() <= MAX_BUTTONS {
        buttons.extend(options.map(|(i, o)| vec![button(head(o, 60), format!("q:a:{id}:{i}"))]));
    }
    if matches!(q.kind.as_str(), "text" | "textarea") && q.llm_fails < cfg.policy.question_llm_max_fails {
        buttons.push(vec![button(
            "🤖 Пусть ответит LLM (из базы знаний)",
            format!("q:l:{id}"),
        )]);
    }
    buttons.push(vec![
        button("✍️ Текстом", format!("q:t:{id}")),
        button("➡️ Позже", format!("q:n:{id}")),
        button("🚫 Не отвечать", format!("q:x:{id}")),
    ]);
    Ok((text, buttons))
}

fn selection_flag(qid: i64) -> String {
    format!("question.sel.{qid}")
}

/// The ticked options of a question with several answers.
pub fn selection(conn: &Connection, qid: i64) -> Result<Vec<i64>> {
    let raw = get_flag(conn, &selection_flag(qid))?.unwrap_or_default();
    Ok(raw.split(',').filter_map(int).collect())
}

pub fn toggle(conn: &Connection, clock: &dyn Clock, qid: i64, idx: i64) -> Result<()> {
    let mut sel = selection(conn, qid)?;
    if sel.contains(&idx) {
        sel.retain(|i| *i != idx);
    } else {
        sel.push(idx);
    }
    sel.sort_unstable();
    let sel: Vec<String> = sel.iter().map(i64::to_string).collect();
    set_flag(conn, clock, &selection_flag(qid), &sel.join(","), "owner")
}

/// «Готово»: the ticked options are the answer.
pub fn answer_selection(conn: &Connection, clock: &dyn Clock, cfg: &Config, qid: i64) -> Result<String> {
    let options = Asked::get(conn, qid)?.map(|q| q.options).unwrap_or_default();
    let picked: Vec<&str> = selection(conn, qid)?
        .into_iter()
        .filter_map(|i| options.get(usize::try_from(i).ok()?))
        .map(String::as_str)
        .collect();
    if picked.is_empty() {
        return Ok("Ничего не отмечено.".into());
    }
    set_flag(conn, clock, &selection_flag(qid), "", "owner")?;
    answer(conn, clock, cfg, qid, &picked.join("; "), true)
}

/// «Позже»: to the end of the queue.
pub fn later(conn: &Connection, clock: &dyn Clock, qid: i64) -> Result<()> {
    conn.execute(
        "UPDATE questions SET created_at = ? WHERE id = ?",
        params![iso(clock.now()), qid],
    )?;
    Ok(())
}

// --- kb/answers.yaml: the owner's file, edited as text to keep its comments ------------------------------------

fn answers_path(cfg: &Config) -> PathBuf {
    cfg.home.join("kb").join("answers.yaml")
}

struct AnswersFile {
    path: PathBuf,
    backup: PathBuf,
}

impl AnswersFile {
    fn of(cfg: &Config) -> Self {
        let path = answers_path(cfg);
        let backup = path.with_extension("yaml.bak");
        Self { path, backup }
    }

    fn failed(&self, e: &std::io::Error) -> Error {
        Error::Config(format!("{}: {e}", self.path.display()))
    }

    fn read(&self) -> Result<String> {
        let text = std::fs::read_to_string(&self.path).map_err(|e| self.failed(&e))?;
        Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
    }

    fn copy(&self, from: &PathBuf, to: &PathBuf) -> Result<()> {
        std::fs::copy(from, to).map(drop).map_err(|e| self.failed(&e))
    }

    fn write(&self, text: &str) -> Result<()> {
        std::fs::write(&self.path, text).map_err(|e| self.failed(&e))
    }

    fn check(&self, cfg: &Config) -> Result<()> {
        kb::load(&cfg.home.join("kb")).map(drop)
    }
}

/// Appends to `kb/answers.yaml` as Python does, or puts the file back when it no longer loads.
pub fn save_answer(cfg: &Config, pattern: &str, label: &str, answer: &str) -> Result<()> {
    let file = AnswersFile::of(cfg);
    let mut text = if file.path.exists() {
        file.copy(&file.path, &file.backup)?;
        file.read()?
    } else {
        "answers:\n".to_owned()
    };
    if !text.starts_with("answers:") && !text.contains("\nanswers:") {
        text.push_str("\nanswers:\n");
    }
    let item = format!(
        "- topic: form\n  question_patterns:\n  -{}\n  answer:{}\n  # asked as: {}\n",
        pyyaml::scalar(pattern, "  -".len()),
        pyyaml::scalar(answer, "  answer:".len()),
        head(label, 150)
    );
    let mut out = format!("{}\n", text.trim_end_matches('\n'));
    for line in splitlines(&item) {
        out.push_str(&format!("  {line}\n"));
    }
    let saved = file.write(&out).and_then(|()| file.check(cfg));
    if saved.is_err() && file.backup.exists() {
        file.copy(&file.backup, &file.path)?;
    }
    saved
}

/// Drops the item saved under `pattern`, keeping the rest of the file and its comments. False: there was none.
pub fn remove_answer(cfg: &Config, pattern: &str) -> Result<bool> {
    let file = AnswersFile::of(cfg);
    if !file.path.exists() {
        return Ok(false);
    }
    let text = file.read()?;
    let starts = text.match_indices("  - ").map(|(i, _)| i);
    let mut starts: Vec<usize> = starts.filter(|i| *i == 0 || text[..*i].ends_with('\n')).collect();
    starts.push(text.len());
    let saved_here = |item: &str| {
        let item = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(item).unwrap_or_default();
        let patterns = item.get(0).and_then(|i| i.get("question_patterns")).cloned();
        let patterns = patterns.unwrap_or_default();
        patterns
            .as_sequence()
            .is_some_and(|p| p.iter().any(|p| p.as_str() == Some(pattern)))
    };
    let Some(item) = starts.windows(2).find(|w| saved_here(&text[w[0]..w[1]])) else {
        return Ok(false);
    };
    file.copy(&file.path, &file.backup)?;
    file.write(&format!("{}{}", &text[..item[0]], &text[item[1]..]))?;
    file.check(cfg)?; // still loads, or this fails before anything else changes
    Ok(true)
}

// --- the owner's answer ------------------------------------------------------------------------------------------

/// Saves an answer for this question and every later one like it, and has the waiting applications filled again.
/// `by_owner` false: from a rule or an LLM, so it must not cancel a text the owner is typing.
pub fn answer(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    qid: i64,
    value: &str,
    by_owner: bool,
) -> Result<String> {
    static DIGIT: Rx = LazyLock::new(|| rx_case(r"\d"));
    let Some(q) = Asked::get(conn, qid)? else {
        return Ok("Вопрос не найден.".into());
    };
    if q.state == "answered" {
        return Ok(format!("Уже отвечено: {}", q.answer.as_deref().unwrap_or("None")));
    }
    let mut value = strip(value).to_owned();
    if value.is_empty() {
        return Ok("Пустой ответ не сохраняю.".into());
    }
    if !by_owner && NO_FACT.is_match(&value) {
        conn.execute(
            "UPDATE questions SET llm_fails = llm_fails + 1, auto_tried_at = ? WHERE id = ?",
            params![iso(clock.now()), qid],
        )?;
        return Ok("LLM не знает ответа: вопрос остаётся тебе.".into());
    }
    if q.kind == "number" && !DIGIT.is_match(&value) {
        return Ok("В это поле нужно число цифрами.".into());
    }
    if q.kind == "date" && start_date_from(&value, today(clock, cfg)?).is_none() {
        // saved as it is, the form would refuse it and the question would come back
        return Ok(
            "Не понял дату. Напиши, например: завтра, через 2 недели или 25.01.2027 (не в прошлом).".into(),
        );
    }
    let choice = ["select", "radio", "combobox", "buttons", "checkboxes"].contains(&q.kind.as_str());
    if choice && !q.options.is_empty() {
        // an answer that fits no option would be asked again and again
        let parts: Vec<&str> = if q.kind == "checkboxes" {
            value.split(';').map(strip).filter(|p| !p.is_empty()).collect()
        } else {
            vec![&value]
        };
        let picked: Option<Vec<String>> = parts.iter().map(|p| pick_option(&q.options, p)).collect();
        let Some(picked) = picked else {
            let options = q.options.join("; ");
            return Ok(format!(
                "Такого варианта в форме нет. Выбери из: {}",
                head(&options, 900)
            ));
        };
        value = picked.join("; ");
        if value.is_empty() {
            return Ok("Пустой ответ не сохраняю.".into()); // only separators: nothing was chosen
        }
    }
    save_answer(cfg, &q.pattern, &q.label, &value)?;
    close(conn, clock, qid, &value)?;
    if by_owner {
        set_flag(conn, clock, TEXT_FLAG, "", "owner")?;
    }
    let refilled = refill(conn, clock, &q.apps)?;
    Ok(format!(
        "✅ Запомнил: «{}». Заявок отправлено на перезаполнение: {refilled}.",
        head(&value, 80)
    ))
}

/// «Не отвечать».
pub fn skip(conn: &Connection, clock: &dyn Clock, qid: i64) -> Result<String> {
    conn.execute("UPDATE questions SET state = 'skipped' WHERE id = ?", [qid])?;
    set_flag(conn, clock, TEXT_FLAG, "", "owner")?;
    Ok("Ок, на этот вопрос не отвечаю: такие заявки останутся у тебя на решение.".into())
}

/// «Текстом»: the owner's next message is the answer.
pub fn ask_text(conn: &Connection, clock: &dyn Clock, qid: i64) -> Result<String> {
    let Some(q) = Asked::get(conn, qid)? else {
        return Ok("Вопрос не найден.".into());
    };
    set_flag(conn, clock, TEXT_FLAG, &qid.to_string(), "owner")?;
    Ok(format!(
        "Напиши ответ следующим сообщением (или «отмена»):\n\n{}",
        q.label
    ))
}

/// The question the owner's next message answers.
pub fn awaiting_text(conn: &Connection) -> Result<Option<i64>> {
    let flag = get_flag(conn, TEXT_FLAG)?;
    Ok(flag.filter(|v| is_digits(v)).and_then(|v| int(&v)))
}

/// Applications parked for the owner go back to `ready`: the next apply run fills them again, now with the answer.
pub fn refill(conn: &Connection, clock: &dyn Clock, app_ids: &[String]) -> Result<usize> {
    const PARKED: &str = "awaiting_approval";
    let mut n = 0;
    for id in app_ids {
        let sql = "SELECT data_json FROM applications WHERE id = ? AND state = ?";
        let raw: Option<String> = conn.query_row(sql, [id, PARKED], |r| r.get(0)).optional()?;
        let Some(raw) = raw else { continue };
        let mut data = AppData::from_json(&raw)?;
        data.clear(&["dry_run_done", "form", "decision"]);
        app_data::save(conn, id, &data)?;
        let why = json!({"refill": "question answered"});
        transition(
            conn,
            clock,
            Entity::Application,
            id,
            "ready",
            Some(PARKED),
            "owner",
            Some(&why),
        )?;
        n += 1;
    }
    Ok(n)
}

/// «↩️ Отменить ответ»: the answer leaves `kb/answers.yaml` and the question is asked again, first in the queue.
/// Applications already sent with it cannot be taken back.
pub fn undo(conn: &Connection, clock: &dyn Clock, cfg: &Config, qid: i64) -> Result<String> {
    let Some(q) = Asked::get(conn, qid)?.filter(|q| q.state == "answered") else {
        return Ok("Отменять нечего.".into());
    };
    let removed = remove_answer(cfg, &q.pattern)?;
    // marked as tried: the batch pass must not answer it again
    conn.execute(
        "UPDATE questions SET state = 'open', answer = NULL, answered_at = NULL, auto_tried_at = ?, \
         created_at = '0000' WHERE id = ?",
        params![iso(clock.now()), qid],
    )?;
    let sent: i64 = conn.query_row(
        "SELECT count(*) FROM applications WHERE state IN ('submitting','applied','submit_unknown','replied') \
         AND id IN (SELECT value FROM json_each(?))",
        [dumps(&q.apps)],
        |r| r.get(0),
    )?;
    let absent = if removed {
        ""
    } else {
        " (в answers.yaml его не было)"
    };
    let mut text = format!(
        "↩️ Ответ «{}» отменён{absent}. Вопрос снова в очереди.",
        head(q.answer.as_deref().unwrap_or(""), 60)
    );
    if sent > 0 {
        text.push_str(&format!(" Уже отправлено с ним заявок: {sent} — их не вернуть."));
    }
    Ok(text)
}

// --- one question to the LLM -------------------------------------------------------------------------------------

/// «Yes», «3 years»: nothing in them can be checked against the facts.
const MIN_ANSWER_WORDS: usize = 4;

struct FormAnswer(String);

impl Answer for FormAnswer {
    fn read(f: &mut Fields) -> Self {
        Self(f.string("answer"))
    }
}

/// An answer written from the KB facts only. It is saved when the truth gate finds every claim backed; otherwise the
/// question stays open. `raise_unavailable`: a provider failure is an error, for the queue to try again.
#[allow(clippy::too_many_arguments)] // those of the Python function
pub fn llm_answer(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    qid: i64,
    router: &Router,
    kb: &Kb,
    raise_unavailable: bool,
) -> std::result::Result<String, LlmError> {
    #[derive(Serialize)]
    struct Told<'a> {
        wordings: Vec<&'a str>,
        tech: &'a [String],
    }
    let Some(q) = Asked::get(conn, qid)? else {
        return Ok("Вопрос не найден.".into());
    };
    let (company, _) = q.job(conn)?;
    let told = |f: &'_ kb::Fact| -> String {
        dumps(&Told {
            wordings: f.wordings().collect(),
            tech: &f.tech,
        })
    };
    let facts: Vec<String> = kb.facts.iter().map(told).collect();
    let facts = format!("[{}]", facts.join(", "));
    let variables = [
        ("question", q.label.as_str()),
        ("company", &company),
        ("language", "English"),
        ("facts", &facts),
    ];
    let text = match router.complete_as::<FormAnswer>("form_answer", &variables, true) {
        Ok(done) => squeeze(&done.data.0),
        Err(e @ LlmError::Unavailable { .. }) if !raise_unavailable => {
            let why = e.to_string();
            return Ok(format!(
                "LLM сейчас недоступен ({}). Ответь текстом или нажми позже.",
                head(&why, 80)
            ));
        }
        Err(e) => return Err(e),
    };
    if split(&text).count() < MIN_ANSWER_WORDS {
        return Ok(format!(
            "LLM дал ответ «{}», проверить его по базе знаний нечем — не сохраняю. Ответь сам.",
            head(&text, 60)
        ));
    }
    let report = gate(kb, &company, today(clock, cfg)?)?.check(&text);
    if !report.ok() {
        let bad: Vec<&str> = report.unmatched().map(|c| c.text.as_str()).collect();
        return Ok(format!(
            "LLM написал то, чего нет в базе знаний ({}) — не сохраняю. Ответь текстом.",
            head(&bad.join(", "), 200)
        ));
    }
    Ok(answer(conn, clock, cfg, qid, &text, false)?)
}

fn gate(kb: &Kb, company: &str, today: Date) -> Result<TruthGate> {
    let about = Context {
        allowed: &[company],
        job_text: "",
    };
    TruthGate::new(kb, about, today)
}

/// «🤖 LLM» tap: to the background queue and to the end of the owner's, so the message shows the next question at once.
pub fn queue_llm(conn: &Connection, clock: &dyn Clock, qid: i64) -> Result<String> {
    let now = iso(clock.now());
    conn.execute(
        "UPDATE questions SET llm_queued_at = ?, created_at = ? WHERE id = ? AND state = 'open'",
        params![now, now, qid],
    )?;
    Ok("🤖 Отдал LLM, отвечу в фоне. Не получится — вопрос тихо вернётся в очередь.".into())
}

pub const QUESTION_LLM: &str = "question.llm";

/// The task of that tap: it survives a restart of the bot, and a provider failure is tried again with backoff.
pub fn queue_llm_task(conn: &Connection, queue: &Queue, qid: i64) -> Result<()> {
    let sql = "SELECT llm_fails FROM questions WHERE id = ?";
    let fails: Option<i64> = conn.query_row(sql, [qid], |r| r.get(0)).optional()?;
    let key = format!("{QUESTION_LLM}:{qid}:{}", fails.unwrap_or(0));
    queue.enqueue(QUESTION_LLM, &json!({"qid": qid}), Some(&key), 0.0)?;
    Ok(())
}

/// The handler of that task. An answer the truth gate refuses is counted, not tried again: the same facts give the same
/// answer. A provider failure is an error, which the queue retries.
pub fn run_llm_task(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    qid: i64,
    router: &Router,
    kb: &Kb,
) -> std::result::Result<String, LlmError> {
    let note = llm_answer(conn, clock, cfg, qid, router, kb, true)?;
    conn.execute(
        "UPDATE questions SET llm_queued_at = NULL, llm_fails = llm_fails + ? WHERE id = ?",
        params![i64::from(!note.starts_with('✅')), qid],
    )?;
    Ok(note)
}

// --- the batch pass (ADR 0032): the LLM first, the owner only for what it cannot answer --------------------------

/// Questions per LLM call.
const BATCH: usize = 10;
/// Questions per run, unless the caller says otherwise.
pub const AUTO_LIMIT: usize = BATCH * 2;
/// The saved answers and facts closest to the batch's questions: the prompt has to fit a small model's quota.
const SAVED_PER_BATCH: usize = 25;
const FACTS_PER_BATCH: usize = 15;
/// Saved answers on these topics hold no claim about experience: the owner's own words may answer the same question
/// asked in other words, typed into a text field.
const OWN_WORDS_TOPICS: [&str; 5] = [
    "notice_period",
    "start_date",
    "relocation",
    "reason_for_leaving",
    "references",
];
static FILLER: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    split(
        "a an the and or of to in on at for with from by as is are be been was were do does did have \
         has had will would can could should you your we our us i my me it its this that these those any please if \
         not",
    )
    .collect()
});

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub tried: usize,
    pub answered: usize,
    pub for_owner: usize,
    /// Why the LLM did not answer; the questions left are tried in the next run.
    pub error: Option<String>,
    pub by_rule: usize,
}

struct Item {
    id: i64,
    source: String,
    saved: Option<i64>,
    answer: Option<String>,
    evidence: Vec<String>,
}

impl Answer for Item {
    fn read(f: &mut Fields) -> Self {
        Self {
            id: f.int("id"),
            source: f.string_or("source", "unknown"),
            saved: f.maybe_int("saved"),
            answer: f.maybe_string("answer"),
            evidence: f.strings("evidence"),
        }
    }
}

struct Batch(Vec<Item>);

impl Answer for Batch {
    fn read(f: &mut Fields) -> Self {
        Self(f.list("items", false))
    }
}

/// A saved answer: its topic, the questions it came from, the owner's words.
struct Saved<'a> {
    topic: &'a str,
    asked: String,
    answer: &'a str,
}

/// A saved pattern as the question it came from: `^have\s+you...$` is "have you ...".
fn readable(pattern: &str) -> String {
    let text = pattern
        .trim_matches(['^', '$'])
        .replace(r"\s+", " ")
        .replace(".+", "<company>");
    let (mut out, mut chars) = (String::new(), text.chars().peekable());
    while let Some(c) = chars.next() {
        match chars.peek() {
            Some(next) if c == '\\' && *next != '\n' => out.extend(chars.next()),
            _ => out.push(c),
        }
    }
    out
}

fn saved_answers(kb: &Kb) -> Vec<Saved<'_>> {
    let saved = |a: &'_ kb::Answer| {
        let asked: Vec<String> = a.question_patterns.iter().take(3).map(|p| readable(p)).collect();
        asked.join(" | ")
    };
    kb.answers
        .iter()
        .map(|a| Saved {
            topic: &a.topic,
            asked: saved(a),
            answer: &a.answer,
        })
        .collect()
}

/// The indexes of the `k` texts sharing the most words with any of the questions, in their order.
fn closest(texts: &[String], labels: &[&str], k: usize) -> Vec<usize> {
    static WORD: Rx = LazyLock::new(|| rx_case(r"[\w+#]{3,}"));
    let words = |s: &str| -> HashSet<String> {
        let low = s.to_lowercase();
        WORD.find_iter(&low).map(|(a, b)| low[a..b].to_owned()).collect()
    };
    let asked: Vec<HashSet<String>> = labels.iter().map(|l| words(l)).collect();
    let score = |text: &String| {
        let mine = words(text);
        asked
            .iter()
            .map(|w| mine.intersection(w).count())
            .max()
            .unwrap_or(0)
    };
    let mut ranked: Vec<(usize, usize)> = texts.iter().map(score).enumerate().collect();
    ranked.sort_by_key(|(i, score)| (std::cmp::Reverse(*score), *i));
    let mut near: Vec<usize> = ranked.into_iter().take(k).map(|(i, _)| i).collect();
    near.sort_unstable();
    near
}

/// The words that carry a question's meaning.
fn words(text: &str) -> HashSet<String> {
    static WORD: Rx = LazyLock::new(|| rx_case(r"[\w+#]+"));
    let low = casefold(text);
    WORD.find_iter(&low)
        .map(|(a, b)| &low[a..b])
        .filter(|w| !FILLER.contains(w))
        .map(|w| w.trim_end_matches('s').to_owned())
        .collect()
}

/// The new question asks what the saved one asked: nearly all of its words, and every name it mentions. The LLM's own
/// matching took "years as a Solutions Engineer" for general experience.
fn same_question(label: &str, asked: &str, company: &str) -> bool {
    static NAME: Rx = LazyLock::new(|| rx_case(r"(?!^)(?<![.?!] )\b[A-Z][\w+#]*"));
    let (company, label) = (words(company), strip(label));
    let mine: HashSet<String> = words(label).difference(&company).cloned().collect();
    let names: Vec<String> = NAME
        .find_iter(label)
        .map(|(a, b)| casefold(&label[a..b]).trim_end_matches('s').to_owned())
        .filter(|n| !FILLER.contains(n.as_str()) && !company.contains(n))
        .collect();
    !mine.is_empty()
        && asked.split(" | ").map(words).any(|theirs| {
            mine.intersection(&theirs).count() as f64 >= 0.8 * mine.len() as f64
                && names.iter().all(|n| theirs.contains(n))
        })
}

/// The answer to save, or None: the owner is asked. The LLM never picks an option on its own, because nothing can check
/// a "Yes" against the facts (ADR 0044). It may repeat the owner's saved answer to the same question, or write text that
/// cites facts and passes the truth gate.
fn accept(
    q: &Asked,
    item: &Item,
    saved: &[Saved],
    kb: &Kb,
    company: &str,
    today: Date,
) -> Result<Option<String>> {
    const CHOICES: [&str; 6] = ["select", "radio", "checkbox", "checkboxes", "combobox", "buttons"];
    let topic = topic_of(&q.label);
    let choice = CHOICES.contains(&q.kind.as_str()) && !q.options.is_empty();
    let number = q.kind == "number";
    let old = item.saved.and_then(|i| saved.get(usize::try_from(i).ok()?));
    if let Some(old) = old.filter(|_| item.source == "saved") {
        if matches!(topic, Some("visa" | "citizenship")) {
            return Ok(None); // derived by rule from the job's country (ADR 0016)
        }
        let own_words = OWN_WORDS_TOPICS.contains(&old.topic)
            && (topic == Some(old.topic) || topic.is_none() && !choice && !number);
        if !own_words && !same_question(&q.label, &old.asked, company) {
            return Ok(None);
        }
        let value = match q.kind.as_str() {
            _ if !choice => Some(old.answer.to_owned()),
            "checkboxes" => pick_many(&q.options, old.answer),
            _ => pick_option(&q.options, old.answer),
        };
        return Ok(value.filter(|v| !v.is_empty()));
    }
    let text = squeeze(item.answer.as_deref().unwrap_or(""));
    let cited = item.evidence.iter().any(|e| kb.fact(e).is_some());
    if item.source != "facts" || topic.is_some() || choice || number || !cited {
        return Ok(None); // no fact named: a guess, not an answer
    }
    let backed = split(&text).count() >= MIN_ANSWER_WORDS && gate(kb, company, today)?.check(&text).ok();
    Ok(backed.then_some(text))
}

fn numbered(lines: Vec<String>) -> String {
    if lines.is_empty() {
        "(none)".into()
    } else {
        lines.join("\n")
    }
}

/// Open questions the batch pass has not tried yet, `BATCH` per LLM call: each is matched to a saved answer of the
/// owner's or answered from the facts. What passes is saved like the owner's own answer; the rest waits for the owner.
/// After a failed call, or without a router, the questions stay untried for the next run.
pub fn auto_answer(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    router: Option<&Router>,
    kb: &Kb,
    limit: usize,
) -> Result<Outcome> {
    #[derive(Serialize)]
    struct Told<'a> {
        id: i64,
        question: &'a str,
        kind: &'a str,
        #[serde(skip_serializing_if = "<[String]>::is_empty")]
        options: &'a [String],
    }
    let today = today(clock, cfg)?;
    let by_rule = answer_by_rule(conn, clock, cfg, kb, today)?;
    let mut out = Outcome {
        by_rule,
        answered: by_rule,
        ..Outcome::default()
    };
    let Some(router) = router else {
        return Ok(out);
    };
    let rest = "WHERE state = 'open' AND auto_tried_at IS NULL ORDER BY created_at, id LIMIT ?";
    let rows = Asked::select(conn, rest, [limit as i64])?;
    let saved = saved_answers(kb);
    let saved_words: Vec<String> = saved.iter().map(|s| format!("{} {}", s.topic, s.asked)).collect();
    let fact_words = |f: &kb::Fact| {
        let all: Vec<&str> = std::iter::once(&f.statement)
            .chain(&f.tech)
            .chain(&f.tags)
            .map(String::as_str)
            .collect();
        all.join(" ")
    };
    let fact_words: Vec<String> = kb.facts.iter().map(fact_words).collect();
    for chunk in rows.chunks(BATCH) {
        let labels: Vec<&str> = chunk.iter().map(|q| q.label.as_str()).collect();
        let near_facts = closest(&fact_words, &labels, FACTS_PER_BATCH).into_iter();
        let facts = near_facts.map(|i| format!("{}: {}", kb.facts[i].id, kb.facts[i].statement));
        let near = closest(&saved_words, &labels, SAVED_PER_BATCH).into_iter();
        let near = near.map(|i| {
            let s = &saved[i];
            format!(
                "{i}: [{}] {} -> {}",
                s.topic,
                head(&s.asked, 120),
                head(s.answer, 150)
            )
        });
        let told = |q: &'_ Asked| -> String {
            dumps(&Told {
                id: q.id,
                question: &q.label,
                kind: &q.kind,
                options: &q.options,
            })
        };
        let asked: Vec<String> = chunk.iter().map(told).collect();
        let variables = [
            ("saved", numbered(near.collect())),
            ("facts", numbered(facts.collect())),
            ("questions", format!("[{}]", asked.join(", "))),
        ];
        let variables = variables.each_ref().map(|(k, v)| (*k, v.as_str()));
        let items = match router.complete_as::<Batch>("form_answer_batch", &variables, true) {
            Ok(done) => done.data.0,
            Err(LlmError::Other(e)) => return Err(e),
            Err(e) => {
                out.error = Some(head(&e.to_string(), 200).to_owned());
                break;
            }
        };
        let items: HashMap<i64, Item> = items.into_iter().map(|i| (i.id, i)).collect();
        for q in chunk {
            out.tried += 1;
            let (company, _) = q.job(conn)?;
            let got = match items.get(&q.id) {
                Some(item) => accept(q, item, &saved, kb, &company, today)?,
                None => None,
            };
            if let Some(value) = got {
                answer(conn, clock, cfg, q.id, &value, false)?;
                out.answered += 1;
            } else {
                out.for_owner += 1;
            }
            conn.execute(
                "UPDATE questions SET auto_tried_at = ? WHERE id = ?",
                params![iso(clock.now()), q.id],
            )?;
        }
    }
    Ok(out)
}

/// Open questions settled by rule (ADR 0033), tried or not: no LLM call.
fn answer_by_rule(conn: &Connection, clock: &dyn Clock, cfg: &Config, kb: &Kb, today: Date) -> Result<usize> {
    let mut n = 0;
    for q in Asked::select(conn, "WHERE state = 'open' ORDER BY id", [])? {
        let (company, source) = q.job(conn)?;
        let question = Question {
            label: &q.label,
            kind: &q.kind,
            options: &q.options,
            company: &company,
            source: &source,
        };
        let found = derive(&question, kb, &cfg.policy, today)?;
        if let Some(value) = found.filter(|v| !v.is_empty()) {
            answer(conn, clock, cfg, q.id, &value, false)?;
            n += 1;
        }
    }
    Ok(n)
}
