//! Drafts of replies and what the owner does with them: the card, its buttons, the placeholders, the draft in Gmail.
//! Code never sends a message to a person.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use jobpipe_apply::kb::Kb;
use jobpipe_apply::policy::{Decision, Route, decide_message};
use jobpipe_apply::questions;
use jobpipe_core::clock::{Clock, iso, local, parse_iso};
use jobpipe_core::config::Config;
use jobpipe_core::control::{SideEffects, get_flag, set_flag};
use jobpipe_core::events::transition;
use jobpipe_core::notifier::{Buttons, Notifier};
use jobpipe_core::pystr::{PyRegex, head, squeeze, strip};
use jobpipe_core::queue::{NewTask, Queue, enqueue};
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use super::steps::{Conversation, note, walk};
use super::store::{Stored, strings};
use super::{Connect, Inbox, similar, snippet, title_of};
use crate::calendar::booking_links;
use crate::header::percent_encode;
use crate::mail::{self, Reply, Stamp};
use crate::message::InMessage;
use crate::reply::{self, Draft, Incoming, has_placeholder};
use crate::triage::{Triage, rx};

pub const DRAFT: &str = "inbox.draft";
pub const REPLY: &str = "inbox.reply";
pub const TG_DRAFT: &str = "tg.draft";
/// `<rowid>|<time>` of the draft whose placeholder the owner's next message fills.
pub const FILL_FLAG: &str = "inbox.fill_pending";
const FILL_TTL_S: f64 = 600.0;

static NO_REPLY: LazyLock<PyRegex> =
    LazyLock::new(|| rx(r"no-?reply|do-?not-?reply|notifications?@|mailer-daemon|bounce"));

impl Inbox<'_> {
    pub(super) fn make_draft(&self, kb: &Kb, conv_id: &str, m: &InMessage, t: &Triage) -> Result<()> {
        let (conn, clock, policy) = (self.conn, self.clock, &self.cfg.policy);
        let tz = &self.cfg.settings.timezone;
        let mut conv = Conversation::load(conn, conv_id)?;
        let job = match &conv.application {
            Some(app) => conn
                .query_row(
                    "SELECT j.company, j.title, j.country FROM applications a JOIN jobs j ON j.id = a.job_id \
                     WHERE a.id = ?",
                    [app],
                    |r| Ok::<[Option<String>; 3], _>([r.get(0)?, r.get(1)?, r.get(2)?]),
                )
                .optional()?,
            None => None,
        };
        let [company, job_title, country] = job.unwrap_or_default();
        let now = clock.now();
        let slots = if t.category == "invite" || t.topics.contains("interview_scheduling") {
            let lang = reply::lang_of(&format!("{}\n{}", m.subject, m.text));
            let url = self.cfg.secrets.get("CALENDAR_ICS_URL");
            self.calendar.slot_lines(url, now, tz, country.as_deref(), lang)?
        } else {
            None
        };
        let slots = slots.unwrap_or_default();
        let about = Incoming {
            message: &m.text,
            subject: &m.subject,
            to_name: &m.from_name,
            category: &t.category,
            questions: &t.questions,
            topics: &t.topics,
            company: company.as_deref(),
            job_title: job_title.as_deref(),
            job_country: country.as_deref(),
            slots: &slots,
        };
        let d =
            reply::build(kb, policy, self.router, &about, local(now, tz)?.date()).map_err(super::plain)?;
        let n = conv.data["drafts"].as_i64().unwrap_or(0) + 1;
        let web_only = m.channel == "gmail" && NO_REPLY.is_match(&m.from_addr);
        let unmatched: Vec<String> = d
            .truth
            .unmatched()
            .map(|c| format!("{} «{}»", c.kind, c.text))
            .collect();
        let Draft {
            text,
            placeholders,
            topics,
            ..
        } = &d;
        conv.data["drafts"] = n.into();
        conv.data["draft"] = json!({
            "n": n, "text": text, "lang": d.lang, "ok": d.ok(), "placeholders": placeholders, "keep": d.keep,
            "topics": topics, "generated": d.generated, "notes": d.notes, "category": t.category,
            "reply_to": {"ext_id": m.ext_id, "references": m.references, "addr": m.from_addr, "subject": m.subject,
                         "thread_key": m.thread_key},
            "web_only": web_only, "booking": booking_links(&m.text, &m.links), "slots": slots, "unmatched": unmatched});
        conv.save(conn)?;
        let data = json!({"n": n, "category": t.category, "topics": topics});
        transition(
            conn,
            clock,
            Entity::Conversation,
            conv_id,
            "draft_ready",
            None,
            "inbox",
            Some(&data),
        )?;
        let mut decision = decide_message(policy, "reply", topics);
        if decision.route == Route::Submit {
            let (clean, _) = clean_approvals(conn)?;
            let need = policy.l2_min_clean_approvals;
            if clean < need {
                // L2 is earned: drafts sent unedited first
                decision = Decision {
                    route: Route::Ask,
                    reasons: vec![format!(
                        "L2 for replies needs {need} drafts sent unedited, so far {clean}"
                    )],
                };
            }
        }
        if decision.route == Route::Submit && d.ok() && placeholders.is_empty() && !web_only {
            let said = approve(conn, clock, self.queue, conv_id, "policy")?;
            let title = title_of(conn, conv.application.as_deref(), m)?;
            let text = format!("📥 {title}: черновик ответа кладу в черновики (автономия L2). {said}");
            self.notifier.send(&text, false);
            return Ok(());
        }
        let text = card_text(conn, conv_id, m, t, &decision.reasons)?;
        self.notifier
            .send_card(&text, false, &card_buttons(conn, conv_id)?);
        Ok(())
    }

    /// The `inbox.reply` task: a new draft for the latest inbound message of a triaged conversation. False when there is
    /// nothing to answer any more.
    pub fn redraft(&self, conv_id: &str) -> Result<bool> {
        let kb = self
            .kb
            .ok_or_else(|| Error::Invalid("knowledge base not available".into()))?;
        let conv = Conversation::find(self.conn, conv_id)?;
        if conv.is_none_or(|c| c.state != "triaged") {
            return Ok(false);
        }
        let latest = self
            .conn
            .query_row(
                "SELECT * FROM messages WHERE conversation_id = ? AND direction = 'in' ORDER BY ts DESC LIMIT 1",
                [conv_id],
                Stored::from_row,
            )
            .optional()?;
        let Some(row) = latest else {
            return Ok(false);
        };
        let said = &row.data["triage"];
        let category = row.category.filter(|c| !c.is_empty());
        let t = Triage {
            category: category.unwrap_or_else(|| "info_request".into()),
            by: "stored",
            questions: strings(&said["questions"]),
            topics: strings(&said["topics"]).into_iter().collect::<BTreeSet<_>>(),
            summary: said["summary"].as_str().unwrap_or("").to_owned(),
        };
        self.make_draft(kb, conv_id, &row.message, &t)?;
        Ok(true)
    }
}

/// The draft of a conversation that has one.
fn draft_of(conv: &Conversation) -> Result<&Value> {
    let draft = &conv.data["draft"];
    if draft.is_object() {
        Ok(draft)
    } else {
        Err(Error::NotFound(format!("the draft of {}", conv.id)))
    }
}

fn flag(d: &Value, name: &str) -> bool {
    d[name].as_bool().unwrap_or(false)
}

fn text<'a>(d: &'a Value, name: &str) -> &'a str {
    d[name].as_str().unwrap_or("")
}

/// What a placeholder asks for: `[[ВПИШИ: x]]` -> `x`.
fn asked(hole: &str) -> String {
    let name: String = hole.chars().skip(9).collect();
    let len = name.chars().count();
    head(&name, len.saturating_sub(2)).to_owned()
}

fn first<T: Clone>(items: &[T], n: usize) -> &[T] {
    &items[..items.len().min(n)]
}

fn card_text(
    conn: &Connection,
    conv_id: &str,
    m: &InMessage,
    t: &Triage,
    reasons: &[String],
) -> Result<String> {
    let conv = Conversation::load(conn, conv_id)?;
    let d = draft_of(&conv)?;
    let list = |name: &str| strings(&d[name]);
    let topics = list("topics").join(", ");
    let title = title_of(conn, conv.application.as_deref(), m)?;
    let mut lines = vec![
        format!("✉️ {title}"),
        strip(&format!("От: {} <{}>", m.from_name, m.from_addr)).to_owned(),
        format!("Тема: {}", m.subject),
        match topics.as_str() {
            "" => format!("Категория: {}", t.category),
            topics => format!("Категория: {} · темы: {topics}", t.category),
        },
    ];
    if flag(&conv.data, "link_ambiguous") {
        lines.push("⚠️ Привязка к заявке неоднозначна: проверь, о какой вакансии речь.".into());
    }
    lines.push(String::new());
    if t.questions.is_empty() {
        lines.push(format!("«{}»", snippet(&m.text, 400)));
    } else {
        lines.push("Вопросы:".into());
        lines.extend(
            first(&t.questions, 8)
                .iter()
                .map(|q| format!("• {}", head(q, 200))),
        );
    }
    lines.extend(["", "— Черновик ответа —", text(d, "text"), "—"].map(str::to_owned));
    let holes = list("placeholders");
    if !holes.is_empty() {
        lines.push(format!("✍️ Заполни перед отправкой: {}", holes.join(", ")));
    }
    if !flag(d, "ok") {
        lines.push(format!(
            "⛔ Проверка правды: утверждения без факта в базе — {}. Такой черновик не отправить: «Переделать» или \
             ответь сам.",
            first(&list("unmatched"), 6).join("; ")
        ));
    }
    let booking = list("booking");
    if !booking.is_empty() {
        let links = first(&booking, 3).join(" ");
        lines.push(format!("📅 Ссылка для записи (бронируешь сам): {links}"));
    }
    if !list("slots").is_empty() {
        lines.push("🗓 Окна взяты из твоего календаря (iCal); проверь перед отправкой.".into());
    }
    if flag(d, "web_only") {
        lines.push(
            "ℹ️ Адрес no-reply: ответ — на сайте/в ЛК (ссылки в письме), текст можно скопировать.".into(),
        );
    }
    lines.extend(list("notes").iter().map(|n| format!("ℹ️ {n}")));
    if !reasons.is_empty() {
        lines.push(format!("Почему нужен ты: {}", reasons.join("; ")));
    }
    Ok(lines.join("\n"))
}

/// The buttons under the card of a conversation with a draft.
pub fn card_buttons(conn: &Connection, conv_id: &str) -> Result<Buttons> {
    let conv = Conversation::load(conn, conv_id)?;
    let (d, id) = (draft_of(&conv)?, conv.rowid);
    let button = |label: &str, action: &str| (label.to_owned(), format!("m:{action}:{id}"));
    let web_only = flag(d, "web_only");
    let mut rows = Buttons::new();
    if flag(d, "ok") && !web_only {
        let label = match conv.channel.as_str() {
            "telegram" => "📝 Черновиком в Telegram",
            "whatsapp" => "💬 Ссылка для WhatsApp",
            "hh" => "📋 Текст для чата hh",
            _ => "📥 В черновики Gmail",
        };
        rows.push(vec![button(label, "ok")]);
    }
    if let Some(hole) = strings(&d["placeholders"]).first() {
        rows.push(vec![button(
            &format!("✍️ Заполнить {}", head(&asked(hole), 30)),
            "fill",
        )]);
    }
    if d["last_answer"].is_object() {
        rows.push(vec![button("💾 Запомнить ответ", "save")]);
    }
    let no = if web_only {
        "✅ Ответил сам"
    } else {
        "🙅 Не отвечать"
    };
    rows.push(vec![button("🔁 Переделать", "redo"), button(no, "no")]);
    Ok(rows)
}

/// An approved draft is put where the owner sends it from. Returns what to tell him.
fn approve(
    conn: &Connection,
    clock: &dyn Clock,
    queue: &Queue,
    conv_id: &str,
    actor: &str,
) -> Result<String> {
    let conv = Conversation::load(conn, conv_id)?;
    let d = draft_of(&conv)?;
    let key = format!("draft:{conv_id}:{}", d["n"]);
    let thread = d["reply_to"]["thread_key"].as_str();
    transition(
        conn,
        clock,
        Entity::Conversation,
        conv_id,
        "approved",
        Some("draft_ready"),
        actor,
        Some(&json!({"n": d["n"]})),
    )?;
    let by_hand = |via: &str| {
        let data = json!({"via": via});
        walk(conn, clock, conv_id, &["sent", "waiting"], Some(&data), actor)
    };
    match conv.channel.as_str() {
        // there is no API for personal chats: the link opens WhatsApp with the text, the owner sends it
        "whatsapp" => {
            by_hand("wa.me link")?;
            let link = wa_link(thread, text(d, "text"));
            return Ok(format!(
                "Открой ссылку — WhatsApp подставит текст, отправишь сам:\n{link}"
            ));
        }
        // ADR 0034: the owner pastes and sends
        "hh" => {
            by_hand("hh chat, by the owner")?;
            let chat = thread.unwrap_or("");
            let chat = chat.strip_prefix("hh:").unwrap_or(chat);
            return Ok(format!(
                "Скопируй и отправь в чат hh: https://hh.kz/chat/{chat}\n\n{}",
                text(d, "text")
            ));
        }
        _ => {}
    }
    let telegram = conv.channel == "telegram";
    let task = NewTask {
        kind: if telegram { TG_DRAFT } else { DRAFT },
        payload: &json!({"conv_id": conv_id, "key": key}),
        key: Some(&key),
        delay_s: 0.0,
        max_attempts: 3,
    };
    enqueue(queue.conn, queue.clock, &task)?;
    Ok(if telegram {
        "Черновик появится в чате Telegram на ноуте; отправишь сам."
    } else {
        "Черновик появится в Gmail в течение минуты; отправишь сам (код письма не отправляет)."
    }
    .into())
}

pub(super) fn wa_link(thread: Option<&str>, text: &str) -> String {
    let digits = super::digits(thread.unwrap_or(""));
    let digits = if digits.chars().count() >= 7 {
        digits
    } else {
        String::new()
    };
    format!(
        "https://wa.me/{digits}?text={}",
        percent_encode(text).replace("%2F", "/")
    )
}

/// A button under a card: `ok`, `redo`, `fill`, `save` or `no`. Returns the answer to the owner.
pub fn message_decision(
    conn: &Connection,
    clock: &dyn Clock,
    queue: &Queue,
    action: &str,
    rowid: i64,
    cfg: &Config,
) -> Result<String> {
    let Some(mut conv) = Conversation::by_rowid(conn, rowid)? else {
        return Ok("Переписка не найдена.".into());
    };
    if conv.state != "draft_ready" {
        return Ok(format!(
            "Переписка уже в состоянии {}: черновик устарел.",
            conv.state
        ));
    }
    let id = conv.id.clone();
    let d = conv.data["draft"].clone();
    let web_only = flag(&d, "web_only");
    let outcome =
        |kind: &str, data: Value| note(conn, clock, Entity::Conversation, &id, kind, "owner", &data);
    Ok(match action {
        "ok" if !flag(&d, "ok") || web_only => {
            "Этот черновик нельзя одобрить (проверка правды или no-reply адрес).".into()
        }
        "ok" => format!("📥 Одобрено. {}", approve(conn, clock, queue, &id, "owner")?),
        "redo" => {
            let data = json!({"redo": d["n"]});
            walk(conn, clock, &id, &["triaged"], Some(&data), "owner")?;
            let key = format!("reply:{id}:{}", d["n"].as_i64().unwrap_or(0) + 1);
            queue.enqueue(REPLY, &json!({"conv_id": id}), Some(&key), 0.0)?;
            "🔁 Переделаю черновик в течение минуты.".into()
        }
        "fill" => match strings(&d["placeholders"]).first() {
            None => "Заполнять нечего.".into(),
            Some(hole) => {
                let value = format!("{rowid}|{}", iso(clock.now()));
                set_flag(conn, clock, FILL_FLAG, &value, "owner")?;
                format!(
                    "Напиши следующим сообщением: {}. (/cancel — передумал)",
                    asked(hole)
                )
            }
        },
        "save" => {
            let kept = &d["last_answer"];
            if !kept.is_object() {
                return Ok("Запоминать нечего.".into());
            }
            let question = text(kept, "question");
            let pattern = questions::pattern_for(question, None);
            questions::save_answer(cfg, &pattern, question, text(kept, "answer"))?;
            conv.data["draft"]["last_answer"] = Value::Null;
            conv.save(conn)?;
            outcome("note", json!({"kept_answer": head(question, 200)}))?;
            format!(
                "💾 Запомнил. На такой же вопрос отвечу этим текстом, в письмах и в анкетах: «{}»",
                head(question, 150)
            )
        }
        "no" => {
            let data = json!({"declined": d["n"]});
            walk(conn, clock, &id, &["triaged", "waiting"], Some(&data), "owner")?;
            outcome("reply_outcome", json!({"clean": false, "via": "declined"}))?;
            if web_only {
                "Ок, отметил: ответил сам."
            } else {
                "Ок, без ответа."
            }
            .into()
        }
        _ => "Неизвестное действие.".into(),
    })
}

// --- the draft in Gmail -------------------------------------------------------------------------------------------

/// The approved draft as a mail.
pub fn draft_bytes(
    conn: &Connection,
    kb: Option<&Kb>,
    conv_id: &str,
    from_addr: &str,
    stamp: &Stamp,
) -> Result<Vec<u8>> {
    let conv = Conversation::load(conn, conv_id)?;
    let d = draft_of(&conv)?;
    let to = &d["reply_to"];
    let reply = Reply {
        from_name: kb.map_or("", |k| &k.profile.name),
        from_addr,
        to_addr: text(to, "addr"),
        subject: text(to, "subject"),
        body: text(d, "text"),
        in_reply_to: to["ext_id"].as_str(),
        references: &strings(&to["references"]),
    };
    mail::build_reply(&reply, stamp).map_err(|e| Error::Invalid(e.to_string()))
}

/// The `inbox.draft` task (`workers/handlers.py: inbox_draft`): puts an approved reply into the drafts of Gmail. At most
/// once: the key is reserved before the APPEND, and a failure after that is `unknown` for the owner, never retried. An
/// error returned from here happened before that, so the task may run again.
#[allow(clippy::too_many_arguments)] // what a task handler has at hand
pub fn put_draft(
    conn: &Connection,
    clock: &dyn Clock,
    cfg: &Config,
    kb: Option<&Kb>,
    notifier: &dyn Notifier,
    fx: &SideEffects,
    connect: &Connect,
    guard: &dyn Fn() -> Result<()>,
    conv_id: &str,
    key: &str,
) -> Result<()> {
    let from = super::gmail_user(cfg, kb)
        .ok_or_else(|| Error::Config("no Gmail address: set inbox.gmail_user in settings.yaml".into()))?;
    let raw = draft_bytes(conn, kb, conv_id, &from, &Stamp::new(clock.now()))?;
    let mut mailbox = connect()?;
    guard()?;
    if !fx.plan(key, "gmail_draft", &json!({"conv_id": conv_id}))? {
        return Ok(()); // done or unknown: never twice
    }
    if mailbox.append_draft(&raw).is_err() {
        fx.mark(key, "unknown")?;
        let text = format!(
            "❓ Черновик в Gmail мог не создаться (ImapError). Проверь «Черновики»; если его нет: jobpipe effects \
             resolve {key} reset и одобри заново."
        );
        notifier.send(&text, false);
        return Ok(());
    }
    fx.mark(key, "done")?;
    let data = json!({"key": key});
    note(
        conn,
        clock,
        Entity::Conversation,
        conv_id,
        "draft_created",
        "system",
        &data,
    )?;
    notifier.send(
        "📥 Черновик ответа лежит в Gmail → «Черновики». Проверь, заполни [[ВПИШИ]] и отправь сам.",
        true,
    );
    Ok(())
}

// --- how good the drafts are --------------------------------------------------------------------------------------

/// The draft went out as it was written.
pub(super) fn is_clean(draft: &str, sent: &str) -> bool {
    let plain = |s: &str| squeeze(s).to_lowercase();
    let draft_text = plain(draft);
    !draft_text.is_empty() && !has_placeholder(draft) && similar::ratio(&draft_text, &plain(sent)) >= 0.97
}

/// (drafts sent unedited, all outcomes): what `l2_min_clean_approvals` of the policy is checked on.
pub fn clean_approvals(conn: &Connection) -> Result<(i64, i64)> {
    let mut q = conn
        .prepare("SELECT data_json FROM events WHERE entity = 'conversation' AND kind = 'reply_outcome'")?;
    let (mut clean, mut all) = (0, 0);
    for data in q.query_map([], |r| r.get::<_, String>(0))? {
        let data: Value = serde_json::from_str(&data?).unwrap_or_default();
        clean += i64::from(flag(&data, "clean"));
        all += 1;
    }
    Ok((clean, all))
}

// --- filling placeholders from Telegram ---------------------------------------------------------------------------

/// The rowid of the draft that waits for a value. The request expires after ten minutes.
fn pending(conn: &Connection, clock: &dyn Clock) -> Result<Option<String>> {
    let raw = get_flag(conn, FILL_FLAG)?.unwrap_or_default();
    let Some((rowid, at)) = raw
        .split_once('|')
        .filter(|(r, at)| !r.is_empty() && !at.is_empty())
    else {
        return Ok(None);
    };
    let age = clock.now().duration_since(parse_iso(at)?).as_secs_f64();
    Ok((age <= FILL_TTL_S).then(|| rowid.to_owned()))
}

pub fn fill_pending(conn: &Connection, clock: &dyn Clock) -> Result<bool> {
    Ok(pending(conn, clock)?.is_some())
}

/// The owner's next plain message replaces the first placeholder of the pending draft. It is his own text, so it does not
/// go through the truth gate. Returns the answer and the new buttons.
pub fn fill_next(conn: &Connection, clock: &dyn Clock, value: &str) -> Result<(String, Option<Buttons>)> {
    let rowid = pending(conn, clock)?;
    set_flag(conn, clock, FILL_FLAG, "", "owner")?;
    let only = |text: &str| Ok((text.to_owned(), None));
    let Some(rowid) = rowid else {
        return only("Запрос на заполнение истёк: нажми «✍️ Заполнить» ещё раз.");
    };
    let value = strip(value);
    if value == "/cancel" || value == "отмена" {
        return only("Ок, не заполняю.");
    }
    let rowid = rowid
        .parse()
        .map_err(|_| Error::Invalid(format!("{FILL_FLAG}: {rowid:?}")))?;
    let conv = Conversation::by_rowid(conn, rowid)?;
    let Some(mut conv) = conv.filter(|c| c.state == "draft_ready") else {
        return only("Черновик уже неактуален.");
    };
    let mut d = draft_of(&conv)?.clone();
    let mut holes = strings(&d["placeholders"]);
    if holes.is_empty() {
        return Err(Error::Invalid(format!("{} has no placeholder to fill", conv.id)));
    }
    let hole = holes.remove(0);
    let new = text(&d, "text").replacen(&hole, value, 1);
    let mut filled = strings(&d["filled"]);
    filled.push(hole.clone());
    let question = d["keep"][&hole].as_str().filter(|q| !q.is_empty());
    d["last_answer"] = question.map_or(Value::Null, |q| json!({"question": q, "answer": value}));
    d["text"] = new.as_str().into();
    d["filled"] = filled.into();
    let left = if holes.is_empty() {
        " Всё заполнено.".to_owned()
    } else {
        format!(" Осталось: {}", holes.join(", "))
    };
    d["placeholders"] = holes.into();
    conv.data["draft"] = d;
    conv.save(conn)?;
    let data = json!({"filled": hole});
    note(
        conn,
        clock,
        Entity::Conversation,
        &conv.id,
        "note",
        "owner",
        &data,
    )?;
    let answer = format!("✍️ Вставил.{left}\n\n— Черновик —\n{new}");
    Ok((answer, Some(card_buttons(conn, &conv.id)?)))
}
