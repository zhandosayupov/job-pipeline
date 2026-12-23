//! Triage of recruiter messages (`services/triage.py`, S5): rules first, the LLM only for what rules cannot tell.
//!
//! Categories: `invite` (an interview or a call), `screening_question` (questions before the process goes on),
//! `info_request` (asks for a CV, a portfolio, availability), `rejection`, `ack` ("we received your application"),
//! `job_alert` (a saved search: its vacancy links become postings), `spam`, `other`.
//!
//! Sensitive topics are found by regex as well as by the LLM, and the union is used: a topic the model missed still
//! forces the owner's Approve (ADR 0016).

use std::collections::BTreeSet;
use std::sync::LazyLock;

use jobpipe_core::pystr::{self, PyRegex, squeeze, strip};
use jobpipe_services::lax::{Answer, Fields};
use jobpipe_services::llm::{LlmError, Router};
use serde_json::Value;

use crate::message::InMessage;

const CATEGORIES: [&str; 8] = [
    "invite",
    "screening_question",
    "info_request",
    "rejection",
    "ack",
    "job_alert",
    "spam",
    "other",
];
/// The categories somebody waits for an answer to.
pub const NEEDS_REPLY: [&str; 3] = ["invite", "screening_question", "info_request"];

pub(crate) type Topic = (&'static str, PyRegex);

pub(crate) fn rx(pattern: &str) -> PyRegex {
    PyRegex::new(pattern, true).expect("a fixed pattern")
}

fn any_of(patterns: &[&str]) -> PyRegex {
    rx(&patterns.join("|"))
}

static REJECTION: LazyLock<PyRegex> = LazyLock::new(|| {
    any_of(&[
        r"not (?:to )?(?:be )?mov(?:e|ing) forward",
        r"decided to (?:move forward|proceed|go ahead) with other",
        r"(?:pursue|proceed with|move forward with) other candidates",
        r"not (?:be )?(?:proceed|progress)(?:ing)? (?:with|further)",
        r"position has (?:now )?been filled",
        r"regret to inform",
        r"will not be (?:taking|moving)",
        r"not (?:been )?selected",
        r"unable to offer you",
        r"не готовы (?:пригласить|сделать|предложить)",
        r"(?:приняли|принято) решение (?:не|в пользу другого)",
        r"к сожалению,? (?:мы )?(?:не (?:можем|готовы)|вынуждены отказать|ваша кандидатура)",
        r"отказ(?:ом)? по (?:вакансии|вашему отклику)",
    ])
});
static INVITE: LazyLock<PyRegex> = LazyLock::new(|| {
    any_of(&[
        r"invite you (?:to|for) (?:an? )?(?:interview|call|chat|conversation|technical)",
        r"(?:schedule|book|set up|arrange) (?:a|an|the|some) (?:time|call|interview|chat|meeting)",
        r"calendly\.com",
        r"cal\.com/",
        r"goodtime\.io",
        r"availability for (?:a|an) (?:call|interview)",
        r"(?:next step|next round) (?:is|would be) (?:a|an) (?:call|interview)",
        r"приглаша\w* (?:вас )?на (?:собеседование|интервью|звонок|встречу)",
        r"приглашение на (?:собеседование|интервью)",
        r"(?:назначить|согласовать) (?:время|звонок|собеседование)",
    ])
});
static ACK: LazyLock<PyRegex> = LazyLock::new(|| {
    any_of(&[
        r"thank(?:s| you) for (?:applying|your application|your interest)",
        r"we(?:'ve| have) received your application",
        r"application (?:has been )?received",
        r"received your application",
        r"спасибо за (?:отклик|интерес к вакансии)",
        r"ваш отклик (?:получен|доставлен|отправлен)",
        r"резюме (?:получено|доставлено)",
    ])
});
static QUESTION_HINT: LazyLock<PyRegex> = LazyLock::new(|| {
    any_of(&[
        r"please (?:answer|complete|fill|let us know|share|send)",
        r"could you (?:please )?(?:share|send|tell|let)",
        r"a few (?:quick )?questions",
        r"ответьте",
        r"расскажите",
        r"пришлите",
        r"подскажите",
    ])
});
static INFO_HINT: LazyLock<PyRegex> = LazyLock::new(|| {
    any_of(&[
        r"send (?:us )?your (?:cv|resume|portfolio)",
        r"пришлите (?:резюме|cv)",
    ])
});
static JOB_WORDS: LazyLock<PyRegex> = LazyLock::new(|| {
    any_of(&[
        r"\b(?:interview|position|role|vacancy|opening|opportunit\w+|recruit\w*|hiring|candidate|application|resume|cv|job|engineer|developer|talent)\b",
        r"вакансi?\w*",
        r"собеседовани\w*",
        r"резюме",
        r"рекрутер\w*",
        r"отклик\w*",
        r"кандидат\w*",
        r"позици\w+",
    ])
});
// the same list as jobpipe_apply::forms::TOPICS
static TOPICS: LazyLock<Vec<Topic>> = LazyLock::new(|| {
    vec![
        (
            "compensation",
            any_of(&[
                r"salary",
                r"compensation",
                r"expected (?:pay|total|base)",
                r"pay expectation",
                r"desired pay",
                r"зарплат",
                r"заработн",
                r"оклад",
                r"ожидани\w+ по (?:доходу|зарплате)",
            ]),
        ),
        (
            "visa",
            any_of(&[
                r"visa",
                r"sponsor",
                r"work permit",
                r"authori[sz]ed to work",
                r"eligib\w+ to work",
                r"right to work",
                r"legally (?:able|permitted) to work",
                r"виз\w*",
                r"разрешени\w+ на работу",
            ]),
        ),
        (
            "citizenship",
            any_of(&[r"citizenship", r"nationality", r"passport", r"гражданств"]),
        ),
        (
            "notice_period",
            any_of(&[
                r"notice period",
                r"when can you start",
                r"start date",
                r"earliest start",
                r"availability",
                r"когда (?:сможете|готовы) (?:выйти|приступить)",
            ]),
        ),
        ("start_date", any_of(&[r"\bstart\b.*\bdate\b"])),
        (
            "reason_for_leaving",
            any_of(&[
                r"reason for leaving",
                r"why (?:are you|do you want to) leav",
                r"причин\w+ ухода",
            ]),
        ),
        (
            "references",
            any_of(&[r"\breferences?\b", r"referee", r"рекомендаци"]),
        ),
        ("relocation", any_of(&[r"relocat", r"переезд"])),
    ]
});
/// Only in messages, not in application forms.
pub(crate) static EXTRA_TOPICS: LazyLock<Vec<Topic>> = LazyLock::new(|| {
    vec![
        (
            "interview_scheduling",
            any_of(&[
                r"interview",
                r"schedule",
                r"availability",
                r"time slot",
                r"calendly",
                r"when (?:are|would) you (?:be )?(?:free|available)",
                r"собеседовани",
                r"интервью",
                r"удобное время",
                r"созвон",
            ]),
        ),
        (
            "offer",
            any_of(&[r"\boffer\b", r"оффер", r"предложение о работе"]),
        ),
    ]
});
static ALERT: LazyLock<PyRegex> =
    LazyLock::new(|| rx("новые вакансии|подходящие вакансии|job alert|jobs? (?:for|matching) you"));
/// A line break that is only there because mail is wrapped: not before an empty line or a list item.
static SOFT_BREAK: LazyLock<PyRegex> = LazyLock::new(|| rx(r"(?<!\n)\n(?!\n|\s*(?:\d+[.)]|[-•*])\s)"));
static SENTENCE_END: LazyLock<PyRegex> = LazyLock::new(|| rx(r"(?<=[.!?])\s+|\n+"));
static NO_WORD: LazyLock<PyRegex> = LazyLock::new(|| rx(r"[^\w?]+"));

pub fn topics_of(text: &str) -> BTreeSet<String> {
    let all = TOPICS.iter().chain(&*EXTRA_TOPICS);
    all.filter(|(_, rx)| rx.is_match(text))
        .map(|(t, _)| (*t).to_owned())
        .collect()
}

/// At most ten sentences that end with a question mark, without the marks of list items.
pub fn questions_in(text: &str) -> Vec<String> {
    let text = SOFT_BREAK.replace(text, " ");
    let mut out: Vec<String> = Vec::new();
    for s in SENTENCE_END.split(&text) {
        let s = squeeze(s);
        let s = s.trim_start_matches(|c| "-•*0123456789.) ".contains(c));
        if s.ends_with('?') && (8..=400).contains(&s.chars().count()) && !out.iter().any(|o| o == s) {
            out.push(s.to_owned());
        }
    }
    out.truncate(10);
    out
}

/// What the LLM answers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TriageOut {
    pub category: String,
    pub questions: Vec<String>,
    pub topics: Vec<String>,
    pub summary: String,
}

impl Answer for TriageOut {
    fn read(f: &mut Fields) -> Self {
        let category = match f.raw("category") {
            None => f.string("category"), // notes that it is missing
            Some(v) => {
                let said = strip(v.as_str().unwrap_or("")).to_lowercase();
                if !CATEGORIES.contains(&said.as_str()) {
                    f.note("category", "literal_error");
                }
                said
            }
        };
        let questions = if f
            .raw("questions")
            .and_then(Value::as_array)
            .is_some_and(|q| q.len() > 15)
        {
            f.note("questions", "too_long");
            Vec::new()
        } else {
            f.strings("questions")
        };
        let topics = f.strings("topics");
        let summary = f.string_or("summary", "");
        if summary.chars().count() > 300 {
            f.note("summary", "string_too_long");
        }
        Self {
            category,
            questions,
            topics,
            summary,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Triage {
    pub category: String,
    /// rule:<name>, llm or fallback
    pub by: &'static str,
    pub questions: Vec<String>,
    pub topics: BTreeSet<String>,
    pub summary: String,
}

impl Triage {
    fn new(category: &str, by: &'static str, questions: Vec<String>, topics: BTreeSet<String>) -> Self {
        Self {
            category: category.to_owned(),
            by,
            questions,
            topics,
            summary: String::new(),
        }
    }

    fn bare(category: &str, by: &'static str) -> Self {
        Self::new(category, by, Vec::new(), BTreeSet::new())
    }
}

/// Is the message from one of these addresses or domains (or a subdomain)?
pub fn host_matches<P: AsRef<str>>(m: &InMessage, patterns: &[P]) -> bool {
    let (addr, domain) = (m.from_addr.to_lowercase(), m.domain());
    patterns.iter().any(|p| {
        let p = p.as_ref().to_lowercase();
        addr == p || domain == p || domain.strip_suffix(&p).is_some_and(|d| d.ends_with('.'))
    })
}

/// Whose mail is about jobs, from the `inbox` section of the settings.
pub struct Senders<'a> {
    pub ats_domains: &'a [String],
    pub alert_senders: &'a [String],
    pub ignore: &'a [String],
}

/// Only job-related mail is stored or sent to an LLM; the rest of the mailbox is never read further. `linked`: it
/// belongs to an application.
pub fn is_job_related(m: &InMessage, s: &Senders, linked: bool) -> bool {
    if host_matches(m, s.ignore) {
        return false;
    }
    linked
        || host_matches(m, s.ats_domains)
        || host_matches(m, s.alert_senders)
        || !m.auto && JOB_WORDS.is_match(&format!("{}\n{}", m.subject, pystr::head(&m.text, 3000)))
}

pub fn by_rules(m: &InMessage, alert_senders: &[String]) -> Option<Triage> {
    let text = squeeze(&format!("{}\n{}", m.subject, m.text)); // phrases broken by hard line wraps still match
    let vacancies = || {
        m.links
            .iter()
            .filter(|(h, _)| h.contains("/vacancy/") || h.contains("/jobs/view/"))
    };
    if host_matches(m, alert_senders) && (vacancies().nth(1).is_some() || ALERT.is_match(&text)) {
        return Some(Triage::bare("job_alert", "rule:alert"));
    }
    if REJECTION.is_match(&text) {
        return Some(Triage::bare("rejection", "rule:rejection"));
    }
    if INVITE.is_match(&text) {
        let mut topics = topics_of(&text);
        topics.insert("interview_scheduling".into());
        return Some(Triage::new(
            "invite",
            "rule:invite",
            questions_in(&m.text),
            topics,
        ));
    }
    let plain = ACK.is_match(&text) && !QUESTION_HINT.is_match(&text) && questions_in(&m.text).is_empty();
    plain.then(|| Triage::bare("ack", "rule:ack"))
}

fn norm(s: &str) -> String {
    squeeze(&NO_WORD.replace(&s.to_lowercase(), " "))
}

/// Keeps only questions that are really in the message; the topics are the union with those the patterns find.
pub fn check_llm(out: TriageOut, m: &InMessage) -> Triage {
    let body = norm(&m.text);
    let mut questions = out.questions;
    questions.retain(|q| {
        let q = norm(q);
        !q.is_empty() && body.contains(&q)
    });
    let mut topics = topics_of(&format!("{}\n{}", m.subject, m.text));
    let known = |t: &String| TOPICS.iter().chain(&*EXTRA_TOPICS).any(|(k, _)| k == t);
    topics.extend(out.topics.into_iter().filter(known));
    let mut category = out.category;
    if category == "screening_question" && questions.is_empty() {
        questions = questions_in(&m.text);
        if questions.is_empty() {
            category = "info_request".into();
        }
    }
    Triage {
        summary: out.summary,
        ..Triage::new(&category, "llm", questions, topics)
    }
}

/// Without an LLM: a message with questions is a screening, anything else `other` (the owner is told about it).
pub fn fallback(m: &InMessage) -> Triage {
    let questions = questions_in(&m.text);
    let text = format!("{}\n{}", m.subject, m.text);
    let category = if INFO_HINT.is_match(&text) {
        "info_request"
    } else if !questions.is_empty() {
        "screening_question"
    } else {
        "other"
    };
    Triage::new(category, "fallback", questions, topics_of(&text))
}

/// Rules, then the LLM, then [`fallback`] when there is none or none answers (`inbox._triage`).
pub fn triage(router: Option<&Router>, m: &InMessage, alert_senders: &[String]) -> Result<Triage, LlmError> {
    if let Some(rule) = by_rules(m, alert_senders) {
        return Ok(rule);
    }
    let Some(router) = router else {
        return Ok(fallback(m));
    };
    let domain = m.domain();
    let sender = if m.from_name.is_empty() {
        &domain
    } else {
        &m.from_name
    };
    let message = pystr::head(&m.text, 4000);
    let variables = [
        ("subject", m.subject.as_str()),
        ("sender", sender),
        ("message", message),
    ];
    match router.complete_as::<TriageOut>("triage", &variables, true) {
        Ok(out) => Ok(check_llm(out.data, m)),
        Err(LlmError::Unavailable { .. }) => Ok(fallback(m)),
        Err(e) => Err(e),
    }
}
