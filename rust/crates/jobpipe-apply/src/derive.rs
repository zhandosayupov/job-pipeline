//! Form questions settled by rule from the KB and the posting, without an LLM and without a new claim
//! (`services/derive.py`, ADR 0033). What is settled is saved like the owner's answer.

use std::sync::LazyLock;

use jiff::civil::Date;
use jobpipe_core::Result;
use jobpipe_core::config::Policy;
use jobpipe_core::pystr::{PyRegex, int, squeeze, strip};

use crate::forms::{YES, full, general_experience, home_country, whole_years};
use crate::kb::{Kb, Role, RoleKind};
use crate::{Rx, rx, rx_case};

static DECLINE: Rx = LazyLock::new(|| {
    rx(concat!(
        r"don.?t wish|do not wish|prefer not|decline|not to (?:say|answer|disclose|self)|",
        r"choose not|rather not|не хочу",
    ))
});
static DEMOGRAPHIC: Rx = LazyLock::new(|| {
    rx(concat!(
        r"gender|sexual orientation|ethnic|race\b|racial|disabilit|veteran|transgender|",
        r"military|pronoun|hispanic|latin",
    ))
});
pub(crate) static WORKED_AT: Rx = LazyLock::new(|| {
    rx(concat!(
        r"(?:worked|been employed|employed)\s+(?:at|for|by|with)\s+(.+?)(?:\s+(?:before|in the past|",
        r"previously|as an?|in a)\b|[?(,]|$)|previously worked (?:at|for) (.+?)(?:[?(,]|$)",
    ))
});
static CONSENT: Rx = LazyLock::new(|| {
    rx(concat!(
        r"^(?:i agree|i acknowledge|i consent|i confirm|i have read|acknowledge)|",
        r"(?:confirm|certify) that (?:the|all) information .*(?:true|accurate|complete)|",
        r"have read and understand|by (?:selecting|checking|clicking) .*(?:agree|consent)|",
        // a privacy notice's own box: "Accept GDPR Notice", "Candidate Privacy Notice Acknowledgement"
        r"(?:privacy|gdpr|data[- ]protection) (?:notice|policy|statement)(?: acknowledg\w+)?$",
    ))
});
static MARKETING: Rx = LazyLock::new(|| {
    rx(concat!(
        r"consent to receiv\w* (?:sms|text|whatsapp|marketing|promotional)|",
        r"(?:sms|whatsapp) (?:messages|updates)",
    ))
});
static OPT_IN: Rx = LazyLock::new(|| rx(r"opt[- ]?in .*(?:whatsapp|sms|text)"));
static SANCTIONS: Rx = LazyLock::new(|| rx("cuba|iran|north korea|syria|crimea|donetsk|luhansk"));
static RESIDENCE: Rx = LazyLock::new(|| rx("resid|live|citizen"));
static EU_RIGHT: Rx =
    LazyLock::new(|| rx(r"right to (?:reside|live|work).*(?:european union|\beu\b|\buk\b|united kingdom)"));
static COUNTRY: Rx = LazyLock::new(|| {
    rx(concat!(
        r"(?:which|what|select the) country|country (?:are you|where you|of residence)|",
        r"currently (?:based|located|live)|current location|where do you live",
    ))
});
static EMPLOYER: Rx = LazyLock::new(|| {
    rx(concat!(
        r"(?:current|most recent|present|previous|current or previous|current or most recent) ",
        r"(?:company|employer)|name of your (?:current|most recent|previous)",
    ))
});
static TITLE: Rx =
    LazyLock::new(|| rx("(?:current|most recent|previous|current or previous) (?:job )?title"));
/// "If located in the US, in what city and state do you reside?"
static US_ONLY: Rx = LazyLock::new(|| {
    rx(concat!(
        r"^if (?:you are |you're )?(?:located|based|residing|living) in the ",
        r"(?:us|u\.s\.|united states)",
    ))
});
static YEARS: Rx = LazyLock::new(|| rx("how many years|years of (?:experience|professional)"));
static HEARD: Rx = LazyLock::new(|| {
    rx(concat!(
        r"how did you (?:hear|find|first hear|initially hear|learn)|application route|",
        r"where did you (?:hear|find)|source of application|question_\d+\[\]",
    ))
});
static EXPERIENCE: Rx = LazyLock::new(|| {
    rx(concat!(
        r"^(?:do you have|have you (?:ever )?(?:used|worked with|built|owned|managed|run|",
        r"personally|been)|which best describes your experience|rate your)",
    ))
});
static NEGATIVE: Rx = LazyLock::new(|| rx(r"^(?:no\b|none\b|i haven.?t|i have not|neither|never)"));
static NO: Rx = LazyLock::new(|| rx(r"^no\b"));
static AGREE: Rx = LazyLock::new(|| rx("^(?:yes|i agree|i acknowledge|i confirm|agree|acknowledge)"));
static LINKEDIN: Rx = LazyLock::new(|| rx("linkedin"));
static COMPANY_SITE: Rx =
    LazyLock::new(|| rx("company (?:website|site|career)|careers? (?:page|site|website)|job board|website"));
static OTHER: Rx = LazyLock::new(|| rx(r"^other\b"));
static CITY: Rx = LazyLock::new(|| rx("location|city"));

const EU_UK: [&str; 29] = [
    "AT", "BE", "BG", "HR", "CY", "CZ", "DK", "EE", "FI", "FR", "DE", "GR", "HU", "IE", "IT", "LV", "LT",
    "LU", "MT", "NL", "PL", "PT", "RO", "SK", "SI", "ES", "SE", "GB", "UK",
];

/// A question of a form, and where the form comes from.
#[derive(Debug, Clone, Copy, Default)]
pub struct Question<'a> {
    pub label: &'a str,
    /// The field's kind as it is stored (`forms::Kind`).
    pub kind: &'a str,
    pub options: &'a [String],
    pub company: &'a str,
    /// The posting's source.
    pub source: &'a str,
}

/// The current job, or the one that ended last.
fn current_job(kb: &Kb) -> Option<&Role> {
    let jobs = || kb.roles.iter().filter(|r| r.kind == RoleKind::Job);
    let end = |r: &Role| r.end.clone().unwrap_or_default();
    jobs()
        .find(|r| end(r).is_empty())
        .or_else(|| jobs().max_by_key(|r| end(r)))
}

/// "5-7 years" style options: the one whose range holds `years`.
fn bucket(options: &[String], years: i64) -> Option<&String> {
    static NUMBER: Rx = LazyLock::new(|| rx_case(r"\d+"));
    static BELOW: Rx = LazyLock::new(|| rx("less|under|fewer|<"));
    options.iter().find(|o| {
        let nums: Vec<i64> = NUMBER.find_iter(o).filter_map(|(a, b)| int(&o[a..b])).collect();
        let range = match nums[..] {
            [] => return false,
            [n] if BELOW.is_match(o) => 0..=n - 1,
            [.., n] if BELOW.is_match(o) => 0..=n,
            [n] => n..=1_000_000,
            [low, high, ..] => low..=high,
        };
        range.contains(&years)
    })
}

/// The answer by rule, or None. Never a claim the KB does not hold.
///
/// Fails when the years of work are asked and a role's date cannot be read.
pub fn derive(q: &Question, kb: &Kb, policy: &Policy, today: Date) -> Result<Option<String>> {
    let text = squeeze(q.label);
    let options = q.options;
    let listed = !options.is_empty();
    let is = |rx: &PyRegex| rx.is_match(&text);
    let option = |rx: &PyRegex| options.iter().find(|o| rx.is_match(strip(o))).cloned();
    let said = |s: &str| Ok(Some(s.to_owned()));

    if listed && (options.iter().any(|o| MARKETING.is_match(o)) || is(&OPT_IN)) {
        return Ok(option(&NO)); // SMS, WhatsApp, marketing: the private choice
    }
    if is(&DEMOGRAPHIC) {
        if listed {
            return Ok(option(&DECLINE));
        }
        if matches!(q.kind, "text" | "textarea") {
            return said("Prefer not to say");
        }
    }
    if listed && let Some(found) = WORKED_AT.groups(&text) {
        let named = found[1].or(found[2]).unwrap_or("");
        return Ok(if at_someone_else(q.company, &text, strip(named), kb) {
            option(&NEGATIVE)
        } else {
            None
        });
    }
    if is(&CONSENT) {
        return if !listed || q.kind == "checkbox" {
            said("Yes")
        } else {
            Ok(option(&AGREE))
        };
    }
    if listed && is(&SANCTIONS) && is(&RESIDENCE) {
        let there = kb
            .profile
            .location
            .as_deref()
            .is_some_and(|l| SANCTIONS.is_match(&l.to_lowercase()));
        return Ok(option(if there { &YES } else { &NEGATIVE }));
    }
    if listed && is(&EU_RIGHT) {
        let free = policy
            .work_authorized_countries
            .iter()
            .any(|c| EU_UK.contains(&c.to_uppercase().as_str()));
        return Ok(option(if free { &YES } else { &NO }));
    }
    let country = home_country(kb);
    if is(&COUNTRY) {
        let Some(country) = country else {
            return Ok(None);
        };
        if !listed {
            let whole = kb.profile.location.as_deref().filter(|_| is(&CITY));
            return said(whole.unwrap_or(country));
        }
        let country = country.to_lowercase();
        let hit = options.iter().find(|o| strip(o).to_lowercase() == country);
        return Ok(hit.cloned().or_else(|| option(&OTHER)));
    }
    if !listed {
        if is(&EMPLOYER) {
            return Ok(current_job(kb).map(|r| r.employer.clone()));
        }
        if is(&TITLE) {
            return Ok(current_job(kb).and_then(|r| full(&r.title)).map(str::to_owned));
        }
        let us = ["us", "usa", "united states", "united states of america"];
        if is(&US_ONLY) && !us.contains(&country.unwrap_or("").to_lowercase().as_str()) {
            return said("Not applicable: I am not located in the US");
        }
        return Ok(None); // the rules below choose an option
    }
    if is(&YEARS) {
        if !general_experience(&text) {
            return Ok(None);
        }
        let years = whole_years(kb, today)?;
        return Ok(years.and_then(|y| bucket(options, y)).cloned());
    }
    if is(&HEARD) {
        let linkedin = (q.source == "linkedin_email")
            .then(|| option(&LINKEDIN))
            .flatten();
        let linkedin = linkedin.filter(|o| !o.is_empty());
        return Ok(linkedin
            .or_else(|| option(&COMPANY_SITE))
            .or_else(|| option(&OTHER)));
    }
    if policy.absent_experience == "no" && is(&EXPERIENCE) {
        return Ok(option(&NEGATIVE));
    }
    Ok(None)
}

/// "Have you worked at X?" is surely about someone the owner never worked for: X is none of the owner's employers, and
/// it is the company of the form where that is known.
fn at_someone_else(company: &str, text: &str, named: &str, kb: &Kb) -> bool {
    let (text, named, company) = (text.to_lowercase(), named.to_lowercase(), company.to_lowercase());
    let mentioned = |name: &str| named.contains(name) || text.contains(name);
    let mut employers = kb.roles.iter().map(|r| r.employer.to_lowercase());
    !employers.any(|e| !e.is_empty() && mentioned(&e)) && mentioned(&company)
}

/// "Have you worked at <one of the owner's employers>?": a saved generic "No" must not answer it.
pub fn names_own_employer(label: &str, kb: &Kb) -> bool {
    let text = squeeze(label).to_lowercase();
    let mut employers = kb.roles.iter().map(|r| r.employer.to_lowercase());
    WORKED_AT.is_match(&text) && employers.any(|e| !e.is_empty() && text.contains(&e))
}
