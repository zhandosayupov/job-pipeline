//! What waits for the owner, and what his taps do (`services/apply.py`): the approval text, /pending, and the questions
//! whose answers send an application on its way again.

use jobpipe_collect::source::{py_str, truthy};
use jobpipe_core::Result;
use jobpipe_core::clock::{Clock, iso, local};
use jobpipe_core::config::Config;
use jobpipe_core::control::is_paused;
use jobpipe_core::events::{Event, record};
use jobpipe_core::notifier::{Buttons, Notifier};
use jobpipe_core::pystr::head;
use jobpipe_core::queue::Queue;
use jobpipe_services::llm::Router;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use crate::app_data::{self, AppData};
use crate::apply::{
    Job, heading, required, settle, side_effects, start_submit, step, unanswered, waits_for_answers,
};
use crate::forms::{Application, FormField, resolve};
use crate::kb::Kb;
use crate::limits::{last_screenshot, pending_rows, side_effect_key};
use crate::questions::{self, Outcome, WORK_ITEM};
use crate::setbacks::last_failure;

const REFILL_PER_RUN: usize = 30;

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}

/// `label; label`, each cut to `n` characters.
fn labels(fields: &[&Value], n: usize) -> String {
    let cut: Vec<&str> = fields.iter().map(|f| head(text(f, "label"), n)).collect();
    cut.join("; ")
}

/// What the owner approves: the reasons, the filled values and the questions left open.
pub(crate) fn approval_text(title: &str, url: &str, data: &AppData, reasons: &[String]) -> String {
    let form = data.form();
    let mut lines = vec![format!("Заявка: {title}"), url.to_owned(), String::new()];
    if !reasons.is_empty() {
        lines.push(format!("Почему нужен ты: {}", reasons.join("; ")));
    }
    lines.push("Заполнено:".into());
    for m in form["manifest"].as_array().into_iter().flatten().take(25) {
        let (key, value) = (text(m, "key"), text(m, "value"));
        let label = form["labels"][key].as_str().unwrap_or(key);
        let value = if value.starts_with("artifact:") {
            "[файл CV]"
        } else {
            head(value, 80)
        };
        lines.push(format!("  • {}: {value}", head(label, 60)));
    }
    let needed = required(form);
    let is_work = |f: &&&Value| WORK_ITEM.is_match(text(f, "label"));
    let work: Vec<&Value> = needed.iter().filter(is_work).copied().collect();
    if !work.is_empty() {
        let what = labels(&work, 80);
        lines.push(format!("🧩 Нужно тестовое задание (сделай и подай сам): {what}"));
    }
    if !needed.is_empty() {
        lines.push("❗ Обязательные без ответа (без них не отправится):".into());
        lines.extend(
            needed
                .iter()
                .map(|f| format!("  • {}", head(text(f, "label"), 90))),
        );
    }
    let open = unanswered(form).iter();
    let optional: Vec<&Value> = open.filter(|f| !truthy(&f["required"])).collect();
    if !optional.is_empty() {
        lines.push(format!("Необязательные без ответа: {}", labels(&optional, 60)));
    }
    lines.join("\n")
}

/// The buttons under a form: `ok` submits it, `no` drops it, `dry` takes note of a dry run.
pub fn owner_decision(
    conn: &Connection,
    clock: &dyn Clock,
    queue: &Queue,
    action: &str,
    rowid: i64,
) -> Result<String> {
    let app: Option<(String, String)> = conn
        .query_row(
            "SELECT id, state FROM applications WHERE rowid = ?",
            [rowid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((id, state)) = app else {
        return Ok("Заявка не найдена.".into());
    };
    if state != "awaiting_approval" {
        return Ok(format!("Заявка в состоянии {state}: решение уже принято."));
    }
    Ok(match action {
        "ok" => return approve(conn, clock, queue, &id),
        "dry" => {
            let mut data = app_data::load(conn, &id)?;
            data.set_dry_run_done(true);
            app_data::save(conn, &id, &data)?;
            step(
                conn,
                clock,
                &id,
                ["awaiting_approval", "ready"],
                "owner",
                &Value::Null,
            )?;
            "👌 Ок. Выключи dry run для платформы (/dryrun <платформа> off), чтобы отправлять по-настоящему."
        }
        "no" => {
            let to = ["awaiting_approval", "withdrawn"];
            step(conn, clock, &id, to, "owner", &Value::Null)?;
            "✋ Не отправляю. Заявка отменена."
        }
        _ => "Неизвестное действие.",
    }
    .into())
}

fn approve(conn: &Connection, clock: &dyn Clock, queue: &Queue, id: &str) -> Result<String> {
    if is_paused(conn)? {
        return Ok("Пауза включена: сначала /resume.".into());
    }
    let mut data = app_data::load(conn, id)?;
    let needed = required(data.form());
    if !needed.is_empty() {
        // The click would only bounce back. The questions go to /questions; once they are answered,
        // refill_answerable() fills the form again and it goes out by itself.
        let (n, asked) = (needed.len(), labels(&needed, usize::MAX));
        let company = Job::of(conn, id)?.company;
        questions::record(conn, clock, id, company.as_deref(), unanswered(data.form()))?;
        data.set_decision(waits_for_answers(n));
        app_data::save(conn, id, &data)?;
        return Ok(format!(
            "❓ В форме есть обязательные вопросы без ответа — они в /questions: {}. \
             Ответишь — заявка заполнится заново и уйдёт сама.",
            head(&asked, 300)
        ));
    }
    if !start_submit(conn, queue, id, "awaiting_approval")? {
        return Ok("Эта вакансия уже подавалась (ключ занят): второй раз не отправляю.".into());
    }
    let event = Event {
        entity: "application",
        entity_id: id,
        kind: "approved",
        actor: "owner",
        data: Some(&json!({"what": "submit"})),
        ..Event::default()
    };
    record(conn, clock, &event)?;
    Ok("🚀 Отправка поставлена в очередь воркера.".into())
}

// --- /pending: one message to tap through ----------------------------------------------------------------------

/// The first application that waits for the owner. `note` is the result of the tap before.
pub fn pending_card(conn: &Connection, note: &str) -> Result<(String, Buttons)> {
    let rows = pending_rows(conn)?;
    let before = if note.is_empty() {
        String::new()
    } else {
        format!("{note}\n\n")
    };
    let Some(r) = rows.first() else {
        let text = format!("{before}✅ Заявок, которые ждут тебя, нет.");
        return Ok((text, Buttons::new()));
    };
    let button = |label: &str, action: &str| (label.to_owned(), format!("p:{action}:{}", r.rowid));
    let title = heading(r.company.as_deref(), r.title.as_deref());
    let url = r.url.as_deref().unwrap_or("None");
    let count = format!("{before}📨 Ждут тебя: {}\n\n", rows.len());
    let later = button("➡️ Позже", "later");
    let (body, first, second) = match r.state.as_str() {
        "apply_failed" => {
            let last = last_failure(conn, &r.id)?.unwrap_or_default();
            let last: Value = serde_json::from_str(&last).unwrap_or_default();
            let error = Some(&last["error"]).filter(|e| truthy(e)).map(py_str);
            let error = error.map(|e| format!("Последняя ошибка: {}\n", head(&e, 200)));
            let text = format!(
                "🙋 Три попытки отправить не удались:\n{title}\n{url}\n{}\
                 Подай сам по ссылке или откажись — робот больше не пробует.",
                error.unwrap_or_default()
            );
            let first = vec![button("✅ Подал сам", "mdone"), button("✋ Не подавать", "mskip")];
            (text, first, vec![later])
        }
        "submit_unknown" => {
            let text = format!(
                "❓ Нажал «отправить», но подтверждения не видел:\n{title}\n{url}\n\
                 Посмотри скрин страницы после нажатия, сайт или почту: ушла ли заявка."
            );
            let shot = last_screenshot(&r.data_json)?.map(|_| button("📷 Скрин", "shot"));
            let first = vec![button("✅ Ушла", "done"), button("❌ Не ушла", "fail")];
            (text, first, shot.into_iter().chain([later]).collect())
        }
        _ => {
            let data = AppData::from_json(&r.data_json)?;
            let text = approval_text(&title, url, &data, &reasons(&data));
            let first = vec![button("🚀 Отправить", "ok"), button("✋ Не отправлять", "no")];
            (text, first, vec![later])
        }
    };
    Ok((count + &body, vec![first, second]))
}

fn reasons(data: &AppData) -> Vec<String> {
    let list = data.decision()["reasons"].as_array();
    list.into_iter().flatten().map(py_str).collect()
}

pub fn pending_action(
    conn: &Connection,
    clock: &dyn Clock,
    queue: &Queue,
    action: &str,
    rowid: i64,
) -> Result<String> {
    let app: Option<(String, String)> = conn
        .query_row(
            "SELECT id, state FROM applications WHERE rowid = ?",
            [rowid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((id, state)) = app else {
        return Ok("Заявка не найдена.".into());
    };
    let se = side_effects(conn, clock);
    let settled = |outcome| settle(&se, &side_effect_key(conn, &id)?, outcome, "owner");
    let to = |to, data| step(conn, clock, &id, [state.as_str(), to], "owner", &data);
    Ok(match (action, state.as_str()) {
        ("ok" | "no", _) => return owner_decision(conn, clock, queue, action, rowid),
        ("later", _) => {
            let mut data = app_data::load(conn, &id)?;
            data.set_later_at(Some(&iso(clock.now())));
            app_data::save(conn, &id, &data)?;
            "➡️ В конец очереди.".into()
        }
        ("mdone", "apply_failed") => {
            settled("done")?;
            to("applied", json!({"by": "owner by hand"}))?;
            "✅ Отмечена как поданная тобой.".into()
        }
        ("mskip", "apply_failed") => {
            to(
                "withdrawn",
                json!({"reason": "owner declined after 3 failed tries"}),
            )?;
            "✋ Не подаём. Заявка отменена.".into()
        }
        ("done", "submit_unknown") => {
            settled("done")?;
            to("applied", Value::Null)?;
            "✅ Отмечена как отправленная.".into()
        }
        ("fail", "submit_unknown") => {
            settled("failed")?;
            to("apply_failed", Value::Null)?;
            "❌ Отмечена как не отправленная.".into()
        }
        _ => format!("Заявка уже в состоянии {state}."),
    })
}

// --- questions -------------------------------------------------------------------------------------------------

/// Applications that wait only for answers, and whose every required question the KB answers now, go back to `ready`:
/// the next fill sends them through `decide_apply`. The owner is never asked for what the KB already holds.
pub fn refill_answerable(conn: &Connection, clock: &dyn Clock, cfg: &Config, kb: &Kb) -> Result<usize> {
    let waiting = conn
        .prepare(
            "SELECT id, data_json FROM applications WHERE state = 'awaiting_approval' ORDER BY updated_at",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
    let today = local(clock.now(), &cfg.settings.timezone)?.date();
    let mut n = 0;
    for (app_id, raw) in waiting {
        if n >= REFILL_PER_RUN {
            break;
        }
        let data = AppData::from_json(&raw)?;
        let reasons = reasons(&data);
        if reasons.is_empty() || !reasons.iter().all(|r| r.contains("without an answer")) {
            continue; // sensitive, protected or a dry run: not ours to send
        }
        let needed: Vec<FormField> = required(data.form())
            .into_iter()
            .map(|f| serde_json::from_value(f.clone()))
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| jobpipe_core::Error::Invalid(format!("form of {app_id}: {e}")))?;
        let job = Job::of(conn, &app_id)?;
        let about = Application {
            job_country: job.country.as_deref(),
            lang: "en",
            ..Application::default()
        };
        if resolve(&needed, kb, &cfg.policy, &about, today)?
            .unanswered
            .is_empty()
        {
            n += questions::refill(conn, clock, &[app_id])?;
        }
    }
    Ok(n)
}

/// The batch pass over new form questions (ADR 0032), then one message with the first question left for the owner, if
/// none waited before or the last reminder is old. Returns the outcome and how many applications go back to be filled.
pub fn answer_questions(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    notifier: &dyn Notifier,
    router: Option<&Router>,
    kb: &Kb,
) -> Result<(Outcome, usize)> {
    let waited = questions::open_ids(conn, None)?.len() as i64 - questions::untried(conn)?;
    let swept = questions::sweep(conn, clock, cfg, kb)?; // what the KB answers since it was asked
    let mut out = questions::auto_answer(conn, clock, cfg, router, kb, questions::AUTO_LIMIT)?;
    out.answered += swept;
    let refilled = refill_answerable(conn, clock, cfg, kb)?;
    if out.for_owner > 0 && (waited <= 0 || questions::nudge_due(conn, clock)?) {
        let note = if out.answered > 0 {
            format!("🤖 Ответил сам из базы знаний: {}.", out.answered)
        } else {
            String::new()
        };
        let (text, buttons) = questions::next_card(conn, clock, cfg, &note)?;
        notifier.send_card(&text, false, &buttons);
    }
    Ok((out, refilled))
}
