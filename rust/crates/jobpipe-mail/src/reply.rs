//! Reply drafts for recruiter messages (`services/reply.py`, S5): built from the KB only and never sent by code.
//!
//! * Each question is matched to a topic. Sensitive topics are never answered with generated text: the owner's verbatim
//!   answer, the visa rule of the job's country, or a placeholder `[[ВПИШИ: ...]]` the owner fills in. Interview times
//!   and offers are always placeholders.
//! * The LLM only writes the connecting text around those fixed answers. One it dropped is put back, the rest goes
//!   through the truth gate, and a draft that fails it cannot be approved.
//! * Without an LLM a plain template is used.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use jiff::civil::Date;
use jobpipe_apply::forms::topic_of;
use jobpipe_apply::kb::Kb;
use jobpipe_apply::policy::{mode_of, needs_sponsorship};
use jobpipe_apply::truth::{Context, TruthGate, TruthReport};
use jobpipe_core::config::{AnswerMode, Policy};
use jobpipe_core::pyjson::dumps;
use jobpipe_core::pystr::{self, PyRegex, head, is_space, squeeze, strip};
use jobpipe_services::lax::{Answer, Fields};
use jobpipe_services::llm::{LlmError, Router};
use serde::Serialize;

use crate::triage::{EXTRA_TOPICS, rx};

const MAX_WORDS: usize = 220;
pub const SLOT_HOLE: &str = "[[ВПИШИ: удобное время для звонка]]";
/// Topics no answer is ever taken for, not even from the KB.
const ONLY_OWNER: [&str; 2] = ["interview_scheduling", "offer"];
const TOPIC_RU: [(&str, &str); 10] = [
    ("compensation", "зарплатные ожидания"),
    ("notice_period", "срок выхода"),
    ("start_date", "дата выхода"),
    ("visa", "виза/разрешение на работу"),
    ("citizenship", "гражданство"),
    ("references", "рекомендации"),
    ("reason_for_leaving", "причина ухода"),
    ("interview_scheduling", "удобное время для звонка"),
    ("offer", "ответ по офферу"),
    ("relocation", "переезд"),
];

static PLACEHOLDER: LazyLock<PyRegex> = LazyLock::new(|| rx(r"\[\[[^\]]{1,80}\]\]"));
static NOT_A_PERSON: LazyLock<PyRegex> =
    LazyLock::new(|| rx(r"@|\bteam\b|no.?reply|recruit(?:ing|ment)\b|\bhr\b|talent|careers|hiring"));
static SIGNATURE: LazyLock<PyRegex> =
    LazyLock::new(|| rx(r"\n\s*(?:best regards|kind regards|regards|thanks|с уважением|спасибо)[,!.]?\s*\n"));
static NO_WORD: LazyLock<PyRegex> = LazyLock::new(|| rx(r"[^\w\[\]:]+"));

/// What the LLM answers.
struct ReplyOut(String);

impl Answer for ReplyOut {
    fn read(f: &mut Fields) -> Self {
        let reply = f.string("reply");
        if reply.chars().count() > 4000 {
            f.note("reply", "string_too_long");
        }
        Self(reply)
    }
}

#[derive(Debug, Clone)]
pub struct Draft {
    pub text: String,
    pub lang: &'static str,
    /// False: the template, no LLM.
    pub generated: bool,
    /// Verbatim answers inserted as they are.
    pub fixed: Vec<String>,
    pub placeholders: Vec<String>,
    pub topics: BTreeSet<String>,
    /// placeholder -> question whose answer may go to answers.yaml
    pub keep: BTreeMap<String, String>,
    pub truth: TruthReport,
    pub notes: Vec<String>,
}

impl Draft {
    pub fn ok(&self) -> bool {
        self.truth.ok()
    }
}

pub fn has_placeholder(text: &str) -> bool {
    PLACEHOLDER.is_match(text)
}

pub fn lang_of(text: &str) -> &'static str {
    let text = text.to_lowercase();
    let cyrillic = text.chars().filter(|c| matches!(c, 'а'..='я' | 'ё')).count();
    let latin = text.chars().filter(char::is_ascii_lowercase).count();
    if cyrillic > latin { "ru" } else { "en" }
}

fn question_topic(q: &str) -> Option<&'static str> {
    topic_of(q).or_else(|| {
        EXTRA_TOPICS
            .iter()
            .find(|(_, rx)| rx.is_match(q))
            .map(|(t, _)| *t)
    })
}

fn visa_sentence(policy: &Policy, country: Option<&str>, lang: &str) -> Option<&'static str> {
    Some(match (needs_sponsorship(policy, country)?, lang) {
        (true, "ru") => "Для работы в этой стране мне понадобится визовая поддержка.",
        (false, "ru") => "Виза или спонсорство для работы в этой стране мне не нужны.",
        (true, _) => "I would need visa sponsorship to work in this location.",
        (false, _) => "I do not need visa sponsorship to work in this location.",
    })
}

/// What the KB and the policy say to the questions of a message.
#[derive(Debug, Default, PartialEq)]
pub struct Answers {
    /// (question, verbatim answer)
    pub fixed: Vec<(String, String)>,
    pub holes: Vec<String>,
    pub topics: BTreeSet<String>,
    pub keep: BTreeMap<String, String>,
}

pub fn answers_for(
    questions: &[String],
    kb: &Kb,
    policy: &Policy,
    job_country: Option<&str>,
    lang: &str,
) -> Answers {
    let from_kb = |q: &str| {
        let a = kb.answer_for(q)?;
        let russian = a.answer_ru.as_ref().filter(|ru| lang == "ru" && !ru.is_empty());
        Some(russian.unwrap_or(&a.answer).clone())
    };
    let mut out = Answers::default();
    for q in questions {
        let topic = question_topic(q);
        out.topics.extend(topic.map(str::to_owned));
        let sensitive = topic.filter(|t| policy.sensitive_topics.iter().any(|s| s == t));
        let only_owner = topic.is_some_and(|t| ONLY_OWNER.contains(&t));
        let mode = mode_of(policy, topic.unwrap_or(""));
        let answer = match (sensitive, mode) {
            _ if only_owner => None,
            (Some("visa"), AnswerMode::WorkAuthorization) => {
                visa_sentence(policy, job_country, lang).map(str::to_owned)
            }
            (Some("citizenship"), AnswerMode::WorkAuthorization) => kb.profile.citizenship.clone(),
            // a message is not a form: the owner writes the number
            (Some(_), AnswerMode::Ask | AnswerMode::PostingRange) => None,
            _ => from_kb(q),
        };
        if let Some(answer) = answer.filter(|a| !a.is_empty()) {
            out.fixed.push((q.clone(), answer));
            continue;
        }
        let Some(topic) = topic.filter(|_| sensitive.is_some() || only_owner) else {
            continue;
        };
        let name = TOPIC_RU
            .iter()
            .find(|(t, _)| *t == topic)
            .map_or(topic, |(_, ru)| ru);
        let hole = format!("[[ВПИШИ: {name}]]");
        if !out.holes.contains(&hole) {
            out.holes.push(hole.clone());
        }
        if !only_owner && mode == AnswerMode::Preapproved {
            // the policy takes this topic from answers.yaml, which has no entry
            out.keep.entry(hole).or_insert_with(|| q.clone());
        }
    }
    out
}

/// Empty for a team's or a robot's mailbox.
pub fn first_name(name: &str) -> String {
    if NOT_A_PERSON.is_match(name) {
        return String::new();
    }
    let plain = name.replace(['"', '\'', '<', '>', '(', ')'], " ");
    pystr::split(&plain).next().unwrap_or("").to_owned()
}

fn template(
    kb: &Kb,
    lang: &str,
    to_name: &str,
    fixed: &[String],
    holes: &[String],
    interview: bool,
) -> String {
    let first = first_name(to_name);
    let name = &kb.profile.name;
    let greeting = |comma: &str| {
        if first.is_empty() {
            String::new()
        } else {
            format!("{comma} {first}")
        }
    };
    let (hello, thanks, glad, bye) = if lang == "ru" {
        (
            format!("Здравствуйте{}!", greeting(",")),
            "Спасибо за сообщение.",
            "С удовольствием пообщаюсь.",
            format!("С уважением,\n{name}"),
        )
    } else {
        (
            format!("Hello{},", greeting("")),
            "Thank you for your message.",
            "I would be glad to talk.",
            format!("Best regards,\n{name}"),
        )
    };
    let mut parts = vec![hello.as_str(), thanks];
    parts.extend(interview.then_some(glad));
    parts.extend(fixed.iter().chain(holes).map(String::as_str));
    parts.push(&bye);
    parts.join("\n\n")
}

/// The message to answer and what is known about the job.
#[derive(Debug, Clone, Copy)]
pub struct Incoming<'a> {
    pub message: &'a str,
    pub subject: &'a str,
    pub to_name: &'a str,
    pub category: &'a str,
    pub questions: &'a [String],
    pub topics: &'a BTreeSet<String>,
    pub company: Option<&'a str>,
    pub job_title: Option<&'a str>,
    pub job_country: Option<&'a str>,
    /// Free times from the owner's calendar.
    pub slots: &'a [String],
}

/// The variables that are JSON lists in the prompt. The order of the fields is Python's.
#[derive(Serialize)]
struct FixedItem<'a> {
    question: &'a str,
    answer: &'a str,
}

#[derive(Serialize)]
struct FactItem<'a> {
    id: &'a str,
    wordings: Vec<&'a str>,
}

/// `today` ends the owner's current job for the years of experience the truth gate allows.
pub fn build(
    kb: &Kb,
    policy: &Policy,
    router: Option<&Router>,
    m: &Incoming,
    today: Date,
) -> Result<Draft, LlmError> {
    let lang = lang_of(&format!("{}\n{}", m.subject, m.message));
    let Answers {
        fixed: qa,
        mut holes,
        mut topics,
        keep,
    } = answers_for(m.questions, kb, policy, m.job_country, lang);
    let invite = m.category == "invite";
    if invite && !holes.iter().any(|h| h == SLOT_HOLE) {
        holes.push(SLOT_HOLE.to_owned());
    }
    let mut fixed: Vec<String> = qa.iter().map(|(_, a)| a.clone()).collect();
    if !m.slots.is_empty()
        && let Some(at) = holes.iter().position(|h| h == SLOT_HOLE)
    {
        // a fixed answer, not generated text: the times are free in the owner's own calendar
        holes.remove(at);
        let (intro, tail) = if lang == "ru" {
            (
                "Мне удобно в любое из этих окон:",
                "Если не подходит, предложите своё время.",
            )
        } else {
            (
                "I am available at any of these times:",
                "If none of them works, I am happy to adapt.",
            )
        };
        let times: String = m.slots.iter().map(|s| format!("- {s}\n")).collect();
        fixed.push(format!("{intro}\n{times}{tail}"));
    }
    topics.extend(m.topics.iter().cloned());

    let about = [
        m.company.unwrap_or(""),
        m.job_title.unwrap_or(""),
        m.to_name,
        m.subject,
    ];
    let quotable: Vec<&str> = about
        .into_iter()
        .chain(fixed.iter().map(String::as_str))
        .filter(|t| !t.is_empty())
        .collect();
    let context = Context {
        allowed: &quotable,
        job_text: "",
    };
    let gate = TruthGate::new(kb, context, today).map_err(LlmError::Other)?;
    let check = |text: &str| gate.check(&without(text, &fixed));

    let mut notes = Vec::new();
    let mut written = None;
    if let Some(router) = router {
        let first = first_name(m.to_name);
        let qa: Vec<_> = qa
            .iter()
            .map(|(question, answer)| FixedItem { question, answer })
            .collect();
        let facts: Vec<_> = kb
            .facts
            .iter()
            .map(|f| FactItem {
                id: &f.id,
                wordings: f.wordings().collect(),
            })
            .collect();
        let or = |value: Option<&'_ str>| value.filter(|v| !v.is_empty()).unwrap_or("unknown").to_owned();
        let (company, role) = (or(m.company), or(m.job_title));
        let (answers, placeholders, mut facts) = (dumps(&qa), dumps(&holes), dumps(&facts));
        for attempt in 0..2 {
            let variables = [
                ("language", if lang == "ru" { "Russian" } else { "English" }),
                ("category", m.category),
                ("message", head(m.message, 3000)),
                ("company", &company),
                ("role", &role),
                ("first_name", if first.is_empty() { "(none)" } else { &first }),
                ("fixed", &answers),
                ("placeholders", &placeholders),
                ("facts", &facts),
                ("name", &kb.profile.name),
            ];
            let out = match router.complete_as::<ReplyOut>("reply", &variables, true) {
                Ok(out) => out.data.0,
                Err(LlmError::Unavailable { .. }) => {
                    notes.push("LLM недоступен: черновик по шаблону".to_owned());
                    break;
                }
                Err(e) => return Err(e),
            };
            let text = complete(strip(&out), &fixed, &holes);
            let words = pystr::split(&text).count();
            if words > MAX_WORDS + 40 {
                notes.push(format!("длинный ответ ({words} слов)"));
            }
            let truth = check(&text);
            let ok = truth.ok();
            if !ok && attempt == 0 {
                let bad: Vec<&str> = truth.unmatched().map(|c| c.text.as_str()).collect();
                facts += &format!("\nDO NOT mention: {}", bad.join(", "));
            }
            written = Some((text, truth));
            if ok {
                break;
            }
        }
    }
    let generated = written.is_some();
    let (text, truth) = written.unwrap_or_else(|| {
        let text = template(kb, lang, m.to_name, &fixed, &holes, invite);
        let truth = check(&text);
        (text, truth)
    });
    Ok(Draft {
        text,
        lang,
        generated,
        fixed,
        placeholders: holes,
        topics,
        keep,
        truth,
        notes,
    })
}

fn norm(s: &str) -> String {
    squeeze(&NO_WORD.replace(&s.to_lowercase(), " "))
}

/// Puts back any fixed answer or placeholder the model dropped or rephrased, above the signature.
fn complete(text: &str, fixed: &[String], holes: &[String]) -> String {
    let said = norm(text);
    let missing: Vec<&str> = fixed
        .iter()
        .chain(holes)
        .map(String::as_str)
        .filter(|x| !said.contains(&norm(x)))
        .collect();
    if missing.is_empty() {
        return text.to_owned();
    }
    let add = missing.join("\n\n");
    let end = |s: &str| s.trim_end_matches(is_space).to_owned();
    match SIGNATURE.find(text) {
        Some((at, _)) => format!("{}\n\n{add}\n{}", end(&text[..at]), &text[at..]),
        None => format!("{}\n\n{add}", end(text)),
    }
}

/// The generated part only: verbatim KB answers and placeholders are not claims to check.
fn without(text: &str, fixed: &[String]) -> String {
    let text = fixed.iter().fold(text.to_owned(), |t, x| t.replace(x, " "));
    PLACEHOLDER.replace(&text, " ")
}
