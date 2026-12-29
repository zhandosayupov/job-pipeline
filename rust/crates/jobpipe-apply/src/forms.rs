//! Answers for application form fields (`services/forms.py`). The laptop worker scans a form and sends its fields; every
//! value is decided here or the field is left unanswered. Nothing is generated: values come from the profile, the CV and
//! letter artifacts, verbatim entries of `answers.yaml`, or the policy's rules (ADR 0016). Unknown means unanswered,
//! which turns the application into an approval card.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use jiff::ToSpan;
use jiff::civil::Date;
use jobpipe_core::config::{AnswerMode, Policy};
use jobpipe_core::pyjson::dumps;
use jobpipe_core::pystr::{PyRegex, ascii_digits, int, is_digits, is_word, split, squeeze, strip};
use jobpipe_core::{Error, Result};
use jobpipe_services::lax;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::derive::names_own_employer;
use crate::kb::{Answer, Kb, Role, RoleKind};
use crate::policy::{listed, mode_of, needs_sponsorship};
use crate::truth::experience_years;
use crate::{Rx, rx, rx_case};

// --- what the worker and the VM exchange -----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Text,
    Textarea,
    Email,
    Tel,
    Url,
    Select,
    Radio,
    Checkbox,
    Checkboxes,
    File,
    Combobox,
    Buttons,
    Date,
    Number,
}

/// One question of a form, as the worker's scan sends it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Map<String, Value>")]
pub struct FormField {
    /// Selector or name the worker can fill again.
    pub key: String,
    pub label: String,
    pub kind: Kind,
    pub required: bool,
    pub options: Vec<String>,
}

impl lax::Answer for FormField {
    fn read(f: &mut lax::Fields) -> Self {
        Self {
            key: f.string("key"),
            label: f.string("label"),
            kind: Kind::default(),
            required: f.boolean_or("required", false),
            options: f.strings("options"),
        }
    }
}

/// Reads what pydantic reads: "true" and 1 are a bool, unknown keys are ignored, null is not a missing key.
impl TryFrom<Map<String, Value>> for FormField {
    type Error = String;

    fn try_from(object: Map<String, Value>) -> std::result::Result<Self, String> {
        let mut field: Self = lax::read(&object)?;
        if let Some(kind) = object.get("kind") {
            let known = kind.is_string().then(|| Kind::deserialize(kind).ok());
            field.kind = known.flatten().ok_or("invalid fields: kind: literal_error")?;
        }
        Ok(field)
    }
}

/// Where a value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Profile,
    KbAnswer,
    Policy,
    Cv,
    Letter,
    Posting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldAnswer {
    pub key: String,
    pub value: String,
    pub source: Source,
    pub topic: Option<&'static str>,
}

/// A line of the manifest; the fields stand in the order of `json.dumps(sort_keys=True)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub key: String,
    pub value: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Resolution {
    pub answers: Vec<FieldAnswer>,
    pub unanswered: Vec<FormField>,
    pub topics_asked: BTreeSet<String>,
    pub topics_preapproved: BTreeSet<String>,
    pub fields: Vec<FormField>,
}

impl Resolution {
    /// Every key and its value, by key.
    pub fn manifest(&self) -> Vec<Entry> {
        let entry = |a: &FieldAnswer| Entry {
            key: a.key.clone(),
            value: Some(a.value.clone()),
        };
        let mut out: Vec<Entry> = self.answers.iter().map(entry).collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out
    }

    /// What the submit compares with the approved fill: every required question by its label (React forms give new field
    /// ids on each load) and its value. A new required question changes it; an optional field answered meanwhile does
    /// not. Without the field list every key counts.
    pub fn manifest_hash(&self) -> String {
        if self.fields.is_empty() {
            let open = self.unanswered.iter().map(|f| Entry {
                key: f.key.clone(),
                value: None,
            });
            return manifest_hash(self.manifest().into_iter().chain(open).collect());
        }
        let values: HashMap<&str, &str> = self
            .answers
            .iter()
            .map(|a| (a.key.as_str(), a.value.as_str()))
            .collect();
        let required = self
            .fields
            .iter()
            .filter(|f| f.required && f.kind != Kind::File)
            .map(|f| Entry {
                key: squeeze(&f.label.to_lowercase()),
                value: values.get(f.key.as_str()).map(|v| (*v).to_owned()),
            });
        manifest_hash(required.collect())
    }
}

/// SHA-256 of the manifest as Python's `json.dumps(ensure_ascii=False, sort_keys=True)` writes it. The database keeps
/// these, and either version may compare one that the other wrote.
fn manifest_hash(mut manifest: Vec<Entry>) -> String {
    manifest.sort_by(|a, b| a.key.cmp(&b.key));
    let digest = Sha256::digest(dumps(&manifest));
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

// --- what a label asks -----------------------------------------------------------------------------------------

static TOPICS: LazyLock<[(&str, PyRegex); 8]> = LazyLock::new(|| {
    [
        (
            "compensation",
            rx(concat!(
                r"salary|compensation|expected (?:pay|total|base)|pay expectation|desired pay|",
                r"зарплат|заработн|оклад|ожидани\w+ по (?:доходу|зарплате)",
            )),
        ),
        (
            "visa",
            rx(concat!(
                r"visa|sponsor|work permit|authori[sz]ed to work|eligib\w+ to work|right to work|",
                r"legally (?:able|permitted) to work|виз\w*|разрешени\w+ на работу",
            )),
        ),
        ("citizenship", rx(r"citizenship|nationality|passport|гражданств")),
        (
            "notice_period",
            rx(concat!(
                r"notice period|when can you start|start date|earliest start|availability|",
                r"когда (?:сможете|готовы) (?:выйти|приступить)",
            )),
        ),
        ("start_date", rx(r"\bstart\b.*\bdate\b")),
        (
            "reason_for_leaving",
            rx(r"reason for leaving|why (?:are you|do you want to) leav|причин\w+ ухода"),
        ),
        ("references", rx(r"\breferences?\b|referee|рекомендаци")),
        ("relocation", rx(r"relocat|переезд")),
    ]
});

/// The sensitive or recurring topic of a question.
pub fn topic_of(label: &str) -> Option<&'static str> {
    TOPICS.iter().find(|(_, rx)| rx.is_match(label)).map(|(t, _)| *t)
}

/// What of the profile a label asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    Languages,
    Years,
    WorkLocation,
    Projects,
    FullName,
    FirstName,
    LastName,
    Country,
    Email,
    Phone,
    Linkedin,
    Github,
    Website,
    Location,
}

/// The first match counts.
static PROFILE: LazyLock<[(Ask, PyRegex); 15]> = LazyLock::new(|| {
    [
        (
            Ask::Languages,
            rx(concat!(
                r"language skill|languages? (?:do )?you speak|spoken languages|languages? spoken|",
                r"which languages|языки",
            )),
        ),
        (
            Ask::Years,
            rx(r"years of (?:[\w-]+ ){0,4}experience|how many years|опыт\w* работы.*лет|сколько лет"),
        ),
        (
            Ask::WorkLocation,
            rx(concat!(
                r"address from which you plan|where do you plan (?:on|to) work|plan(?:ning)? to work from|",
                r"where (?:are|will) you (?:be )?(?:based|located|working from)|payroll",
            )),
        ),
        (
            Ask::Projects,
            rx(concat!(
                r"open[- ]source|side projects?|(?:ai|personal) projects?|link (?:to )?(?:your )?",
                r"(?:projects|work|code)",
            )),
        ),
        // before the first and the last name: "First and Last Name" is the full one
        (
            Ask::FullName,
            rx(concat!(
                r"first (?:and|&) last name|first name (?:and|&) (?:last name|surname)|",
                r"имя и фамилия|vor-? und (?:nach|zu)name|vollständiger name|volledige naam|^naam$|",
                r"nom complet|nombre completo",
            )),
        ),
        (
            Ask::FirstName,
            rx(r"first name|given name|^name \(first\)|^имя$|^vorname|^voornaam|^pr[ée]nom"),
        ),
        (
            Ask::LastName,
            rx(concat!(
                r"last name|surname|family name|^фамилия|^(?:nach|familien)name|^achternaam|",
                r"^nom de famille|^apellidos?\b",
            )),
        ),
        (
            Ask::FullName,
            rx(r"^(?:full |legal |preferred (?:full )?)?name\b|^фио|^имя и фамилия"),
        ),
        (
            Ask::Country,
            rx(r"^country(?: of residence)?$|^country you (?:live|reside) in|^страна"),
        ),
        (Ask::Email, rx(r"e-?mail|почта")),
        (
            Ask::Phone,
            rx(r"phone|mobile|телефон|tel[ée]?fo+n|t[ée]l[ée]phone|handynummer"),
        ),
        (Ask::Linkedin, rx(r"linkedin")),
        (Ask::Github, rx(r"github")),
        (Ask::Website, rx(r"website|portfolio|personal (?:site|url)|сайт")),
        (
            Ask::Location,
            rx(r"^(?:current )?(?:location|city)|where are you (?:based|located)|город"),
        ),
    ]
});
static RESUME: Rx = LazyLock::new(|| rx(r"resume|cv\b|curriculum|lebenslauf|резюме"));
static LETTER: Rx = LazyLock::new(|| {
    rx(concat!(
        r"cover letter|motivation|why .*(?:join|interested|company)|^why [\w .&'-]{1,40}\?$|",
        r"why do you want|why are you interested|what attracted you|what (?:excites|interests) you|",
        r"what draws you|anschreiben|motivationsschreiben|сопроводительн|",
        r"почему (?:вы )?(?:хотите|мы)",
    ))
});
pub(crate) static YES: Rx = LazyLock::new(|| rx(r"^(yes|да)\b"));
static NO: Rx = LazyLock::new(|| rx(r"^(no|нет)\b"));

// --- the profile -----------------------------------------------------------------------------------------------

/// The value unless it is empty.
pub(crate) fn full(s: &str) -> Option<&str> {
    Some(s).filter(|s| !s.is_empty())
}

/// The last part of the owner's location.
pub(crate) fn home_country(kb: &Kb) -> Option<&str> {
    let location = kb.profile.location.as_deref()?;
    full(strip(location.rsplit(',').next().unwrap_or("")))
}

/// Fails, like the Python, when a role's date cannot be read, whatever is asked.
fn profile_value(ask: Ask, kb: &Kb, today: Date) -> Result<Option<String>> {
    let years = whole_years(kb, today)?;
    let p = &kb.profile;
    let (first, last) = p.name.split_once(' ').unwrap_or((&p.name, ""));
    let link = |name| p.links.get(name).map(String::as_str);
    let value = match ask {
        Ask::Years => return Ok(years.map(|y| y.to_string())),
        Ask::Projects => return Ok(projects_link(kb)),
        Ask::Languages => return Ok(Some(p.languages.join("; ")).filter(|l| !l.is_empty())),
        Ask::FirstName => Some(first),
        Ask::LastName => full(last),
        Ask::FullName => Some(p.name.as_str()),
        Ask::Country => home_country(kb),
        Ask::Email => p.email.as_deref(),
        Ask::Phone => p.phone.as_deref(),
        Ask::Linkedin => link("linkedin"),
        Ask::Github => link("github"),
        Ask::Website => link("site").and_then(full).or_else(|| link("website")),
        Ask::Location | Ask::WorkLocation => p.location.as_deref(),
    };
    Ok(value.map(str::to_owned))
}

/// Whole years of work, counted from the roles' dates as the truth gate counts them. None below one year.
pub(crate) fn whole_years(kb: &Kb, today: Date) -> Result<Option<i64>> {
    let years = experience_years(kb, today)?;
    Ok((years >= 1.0).then_some(years as i64))
}

/// Words a question about all the owner's years may use. Any other word names a technology or a field ("with AWS"), and
/// the total is no answer to it.
static GENERAL_EXPERIENCE: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    "how many years year yrs of experience do you have had got possess bring total overall professional relevant \
     work working commercial industry full time paid software engineering development programming coding tech \
     technology it role position similar field engineer developer the a an as in within number please specify enter \
     state indicate what is your career required optional numeric answer \
     сколько лет опыт опыта опытом работы работали у вас вашего ваш общий всего коммерческий коммерческого \
     разработки разработке программирования профессиональный профессионального в ит"
        .split(' ')
        .collect()
});

/// "How many years of experience do you have?", not of something in particular.
pub fn general_experience(label: &str) -> bool {
    static WORD: Rx = LazyLock::new(|| rx_case(r"[\w+#]+"));
    let label = label.to_lowercase();
    WORD.find_iter(&label)
        .all(|(a, b)| is_digits(&label[a..b]) || GENERAL_EXPERIENCE.contains(&label[a..b]))
}

fn projects_link(kb: &Kb) -> Option<String> {
    let project = |r: &Role| {
        let link = r.link.as_deref().and_then(full)?;
        (r.kind == RoleKind::Project).then(|| format!("{}: {link}", r.employer))
    };
    let github = kb.profile.links.get("github").filter(|l| !l.is_empty()).cloned();
    let links: Vec<String> = github
        .into_iter()
        .chain(kb.roles.iter().filter_map(project))
        .collect();
    (!links.is_empty()).then(|| links.join("; "))
}

// --- options ---------------------------------------------------------------------------------------------------

/// Maps an answer onto an option of a list: the same text, then yes/no, then one inside the other as whole words. Without options the
/// answer itself.
pub fn pick_option(options: &[String], wanted: &str) -> Option<String> {
    if options.is_empty() {
        return Some(wanted.to_owned());
    }
    let low = strip(wanted).to_lowercase();
    let first = |fits: &dyn Fn(&str) -> bool| options.iter().find(|o| fits(o)).cloned();
    let yes_no = || {
        let rx = [&YES, &NO].into_iter().find(|rx| rx.is_match(&low))?;
        first(&|o| rx.is_match(strip(o)))
    };
    // whole words: "No" is not in "Not sure", nor "Male" in "female engineer", nor "Java" in "JavaScript"
    let inside = |o: &str| {
        let o = strip(o).to_lowercase();
        !o.is_empty() && (has_words(&o, &low) || (o.chars().count() > 1 && has_words(&low, &o)))
    };
    first(&|o| strip(o).to_lowercase() == low)
        .or_else(yes_no)
        .or_else(|| first(&|o| !low.is_empty() && inside(o)))
}

fn has_words(text: &str, words: &str) -> bool {
    let in_word = |c: Option<char>| c.is_some_and(is_word);
    let mut at = text.char_indices().map(|(i, _)| i);
    at.any(|i| {
        let after = text[i..].strip_prefix(words);
        after.is_some_and(|rest| !in_word(text[..i].chars().next_back()) && !in_word(rest.chars().next()))
    })
}

/// Several answers ("English (B2); Russian (native)") onto checkbox options: each part by its first word ("English" ->
/// "English (ENG)"); a part with no option goes to "Other" when there is one.
pub fn pick_many(options: &[String], wanted: &str) -> Option<String> {
    let first_word = |s: &str| {
        let word = split(s).next().map(str::to_lowercase);
        word.map(|w| w.trim_matches(['(', ')', ',']).to_owned())
    };
    let other = options.iter().find(|o| strip(o).to_lowercase() == "other");
    let mut picked: Vec<String> = Vec::new();
    for part in wanted.split(';').map(strip).filter(|p| !p.is_empty()) {
        let head = first_word(part);
        let same_start = options
            .iter()
            .find(|o| first_word(o).is_some_and(|w| Some(w) == head));
        let hit = same_start
            .cloned()
            .or_else(|| pick_option(options, part))
            .filter(|h| options.contains(h))
            .or_else(|| other.cloned());
        picked.extend(hit.filter(|h| !h.is_empty() && !picked.contains(h)));
    }
    (!picked.is_empty()).then(|| picked.join("; "))
}

// --- yes/no questions the KB settles ---------------------------------------------------------------------------

static COUNTRIES: LazyLock<[(&str, PyRegex); 9]> = LazyLock::new(|| {
    [
        ("US", r"\b(?:U\.?S\.?A?|United States|America)\b"),
        ("CA", r"\bCanada\b"),
        ("GB", r"\b(?:UK|U\.K\.|United Kingdom|Britain)\b"),
        ("DE", r"\bGermany\b"),
        ("NL", r"\bNetherlands\b"),
        ("IE", r"\bIreland\b"),
        ("SG", r"\bSingapore\b"),
        ("AE", r"\b(?:UAE|Dubai|United Arab Emirates)\b"),
        ("KZ", r"\bKazakhstan\b"),
    ]
    .map(|(code, pattern)| (code, rx_case(pattern)))
});
static ONSITE: Rx = LazyLock::new(|| {
    rx(concat!(
        r"on-?site|in[- ]person|in-office|in (?:the|our)(?: [\w.-]+){0,3} office|",
        r"\boffice\b.{0,40}\b(?:days?|week)\b|\b(?:days?|week)\b.{0,40}\boffice\b",
    ))
});
static YES_NO_START: Rx = LazyLock::new(|| rx(r"^(?:are|do|did|have|will|would|is|can)\b"));
/// "5+ years of Python" is not a yes/no.
static YEARS_ASKED: Rx = LazyLock::new(|| rx(r"\d+\s*\+?\s*(?:years?|yrs?|лет|года?)\b"));
static US_PERSON: Rx =
    LazyLock::new(|| rx(r"\bU\.?S\.? (?:person|citizen|national)|green card|permanent resident"));
static BASED_IN: Rx = LazyLock::new(|| {
    rx(concat!(
        r"(?:currently )?(?:based|located|living|residing|reside|live) in (?:the )?",
        r"([A-Z][\w .,'-]{1,40}?)\s*\??$",
    ))
});
static EXPERIENCE_YN: Rx = LazyLock::new(|| {
    rx(concat!(
        r"^(?:have you|do you have|are you)\b.*\b",
        r"(?:experience|expereince|worked|used|familiar|built)",
    ))
});
static NAME: Rx = LazyLock::new(|| rx_case(r"[A-Za-z][A-Za-z0-9+#./-]*"));

fn yes_no(yes: bool) -> &'static str {
    if yes { "Yes" } else { "No" }
}

/// Yes/no questions the knowledge base settles without a new claim: residence, on-site work (the owner's own remote
/// answer says it is fine), and experience with a technology the KB proves. The absence of a technology is never turned
/// into "No": that stays the owner's.
fn derived_yes(label: &str, kb: &Kb, options: &[String]) -> Option<&'static str> {
    if !options.is_empty() && !options.iter().any(|o| YES.is_match(strip(o))) {
        return None;
    }
    let p = &kb.profile;
    if let Some(citizenship) = p.citizenship.as_deref().and_then(full)
        && US_PERSON.is_match(label)
    {
        let us = ["us", "usa", "united states", "american"];
        return Some(yes_no(us.contains(&strip(citizenship).to_lowercase().as_str())));
    }
    if let Some(home) = p.location.as_deref().and_then(full)
        && YES_NO_START.is_match(label)
        && let Some(place) = BASED_IN.first_groups(label).next()
    {
        let place = place.trim_matches([' ', ',', '.']).to_lowercase();
        let home = home.to_lowercase();
        let near = home.contains(&place) || split(&home.replace(',', " ")).any(|w| place.contains(w));
        return Some(yes_no(!place.is_empty() && near));
    }
    if ONSITE.is_match(label) {
        static FINE: Rx = LazyLock::new(|| rx(r"on-?site"));
        let fine = kb
            .answer_for("remote work")
            .is_some_and(|a| FINE.is_match(&a.answer));
        return fine.then_some("Yes");
    }
    if EXPERIENCE_YN.is_match(label) && !YEARS_ASKED.is_match(label) {
        let tech: HashSet<String> = kb.technologies().map(str::to_lowercase).collect();
        let names: Vec<&str> = NAME
            .find_iter(label)
            .map(|(a, b)| label[a..b].trim_end_matches(['.', ',', '?', '-', '/']))
            .collect();
        let known = |w: &str| tech.contains(&w.to_lowercase());
        // A name the KB lacks next to one it has ("Python and AWS", "C++ and Tokio") would be claimed by "Yes".
        let foreign = |w: &str| {
            !known(w)
                && w != "I"
                && (w.starts_with(|c: char| c.is_ascii_uppercase()) || w.contains(['+', '#']))
        };
        if names.iter().any(|w| w.len() > 1 && known(w)) && !names.iter().skip(1).any(|w| foreign(w)) {
            return Some("Yes");
        }
    }
    None
}

/// Visa questions answered by rule. None when the job's country is unknown and the question names none.
fn work_auth_answer(label: &str, policy: &Policy, country: Option<&str>, kb: &Kb) -> Option<String> {
    static CITIZENSHIP: Rx = LazyLock::new(|| rx(r"citizenship|nationality|passport|гражданств"));
    static SPONSOR: Rx = LazyLock::new(|| {
        rx(concat!(
            r"(?:require|need|will you need|now or in the future).*sponsor|sponsorship.*(?:require|need)|",
            r"нужн\w+ .*виз|потребуется .*виз",
        ))
    });
    static AUTHORIZED: Rx =
        LazyLock::new(|| rx(r"authori[sz]ed|eligib|right to work|legally|permitted|разрешени"));

    if CITIZENSHIP.is_match(label) && !YES_NO_START.is_match(label) {
        return kb.profile.citizenship.clone();
    }
    // the question may name the country itself: "...right to work in the US or Canada?"
    let named = || {
        let free = |c: &str| policy.work_authorized_countries.iter().any(|a| a == c);
        let mut named = COUNTRIES
            .iter()
            .filter(|(_, rx)| rx.is_match(label))
            .map(|(c, _)| *c)
            .peekable();
        named.peek()?;
        Some(named.any(|c| !free(c)))
    };
    let need = needs_sponsorship(policy, country).or_else(named)?;
    if SPONSOR.is_match(label) {
        return Some(yes_no(need).to_owned());
    }
    AUTHORIZED.is_match(label).then(|| yes_no(!need).to_owned())
}

// --- the employment block --------------------------------------------------------------------------------------

/// Greenhouse's employment block: `#company-name-0`, `#title-0`, `#start-date-month-0` (also `start-month--0`), ...
/// Index 0 is the most recent job. Filled from the KB's roles or left empty.
static EMPLOYMENT_KEY: Rx = LazyLock::new(|| {
    rx_case(concat!(
        r"(company-name|title|start-date-month|start-date-year|end-date-month|end-date-year|",
        r"start-month|start-year|end-month|end-year)-+(\d+)$",
    ))
});
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The part and the index a key of the employment block names.
fn employment_key(key: &str) -> Option<(&str, usize)> {
    let found = EMPLOYMENT_KEY.groups(key.trim_start_matches('#'))?;
    let index = int(found[2]?).and_then(|i| usize::try_from(i).ok());
    Some((found[1]?, index.unwrap_or(usize::MAX)))
}

/// The value for one field of the employment block, from the KB's jobs, newest first.
fn employment_value(part: &str, index: usize, options: &[String], kb: &Kb) -> Result<Option<String>> {
    let mut jobs: Vec<&Role> = kb.roles.iter().filter(|r| r.kind == RoleKind::Job).collect();
    jobs.sort_by(|a, b| b.start.cmp(&a.start));
    let Some(role) = jobs.get(index) else {
        return Ok(None);
    };
    match part {
        "company-name" => return Ok(Some(role.employer.clone())),
        "title" => return Ok(full(&role.title).map(str::to_owned)),
        _ => {}
    }
    let start = part.starts_with("start");
    let date = if start {
        Some(role.start.as_str())
    } else {
        role.end.as_deref()
    };
    let Some(date) = date.and_then(full) else {
        return Ok(None); // a current job has no end date
    };
    let (year, month) = date.split_once('-').unwrap_or((date, ""));
    if part.ends_with("year") {
        return Ok(Some(year.to_owned()));
    }
    if month.is_empty() {
        return Ok(None);
    }
    let bad = || Error::Config(format!("kb/facts.yaml: no such month: {date:?}"));
    let number = int(month).filter(|n| (1..=12).contains(n)).ok_or_else(bad)?;
    let name = MONTHS[(number - 1) as usize];
    let pick = |wanted: &str| pick_option(options, wanted).filter(|o| !o.is_empty());
    Ok(pick(name)
        .or_else(|| pick(&number.to_string()))
        .or_else(|| pick_option(options, month)))
}

// --- the form --------------------------------------------------------------------------------------------------

/// What is known of the application besides the KB and the policy.
#[derive(Debug, Clone, Copy, Default)]
pub struct Application<'a> {
    /// ISO 3166-1 alpha-2; None: unknown.
    pub job_country: Option<&'a str>,
    /// `ru` takes the owner's Russian answers where there are any.
    pub lang: &'a str,
    pub cv_path: Option<&'a str>,
    pub letter: Option<&'a str>,
    /// The salary range as the posting words it.
    pub posting_salary: Option<&'a str>,
}

type Found = (String, Source);

struct Resolver<'a> {
    kb: &'a Kb,
    policy: &'a Policy,
    app: &'a Application<'a>,
    today: Date,
}

/// An answer to every field that has one. `today` is the owner's date: years of work and start dates count from it.
///
/// Fails where a value cannot be read: a role's date in the KB, or the posting's salary.
pub fn resolve(
    fields: &[FormField],
    kb: &Kb,
    policy: &Policy,
    app: &Application,
    today: Date,
) -> Result<Resolution> {
    let r = Resolver {
        kb,
        policy,
        app,
        today,
    };
    let mut res = Resolution {
        fields: fields.to_vec(),
        ..Resolution::default()
    };
    for f in fields {
        let label = squeeze(&f.label);
        let (found, topic) = if let Some((part, index)) = employment_key(&f.key) {
            let value = employment_value(part, index, &f.options, kb)?;
            (value.map(|v| (v, Source::Profile)), None)
        } else if let Some(upload) = r.upload(f.kind, &label) {
            (upload, None)
        } else {
            let topic = topic_of(&label);
            let found = match topic {
                Some(topic) => r.sensitive(topic, &label)?,
                None => r.general(f, &label)?,
            };
            if let Some(topic) = topic {
                res.topics_asked.insert(topic.to_owned());
                if found.is_some() {
                    res.topics_preapproved.insert(topic.to_owned());
                }
            }
            (found.and_then(|a| r.fit(f, &label, topic, a)), topic)
        };
        match found {
            Some((value, source)) => res.answers.push(FieldAnswer {
                key: f.key.clone(),
                value,
                source,
                topic,
            }),
            None if f.required || topic.is_some() => res.unanswered.push(f.clone()),
            None => {}
        }
    }
    Ok(res)
}

impl Resolver<'_> {
    /// The CV and the letter: `Some(None)` is an upload with nothing to put there, `None` a question.
    fn upload(&self, kind: Kind, label: &str) -> Option<Option<Found>> {
        let given = |text: Option<&str>, source| Some((text.and_then(full)?.to_owned(), source));
        let letter = || given(self.app.letter, Source::Letter).filter(|_| LETTER.is_match(label));
        match kind {
            Kind::File => {
                let cv = given(self.app.cv_path, Source::Cv).filter(|_| RESUME.is_match(label));
                Some(cv.or_else(letter))
            }
            Kind::Textarea => letter().map(Some),
            _ => None,
        }
    }

    fn mode(&self, topic: &str) -> AnswerMode {
        if self.policy.sensitive_topics.iter().any(|t| t == topic) {
            mode_of(self.policy, topic)
        } else {
            AnswerMode::Preapproved
        }
    }

    /// The owner's own words for this question.
    fn saved(&self, label: &str) -> Option<Found> {
        let wording = |a: &Answer| {
            let russian = a.answer_ru.as_deref().and_then(full);
            let russian = russian.filter(|_| self.app.lang == "ru");
            russian.unwrap_or(&a.answer).to_owned()
        };
        let answer = self.kb.answer_for(label)?;
        Some((wording(answer), Source::KbAnswer))
    }

    fn sensitive(&self, topic: &str, label: &str) -> Result<Option<Found>> {
        let (policy, country) = (self.policy, self.app.job_country);
        let salary = self.app.posting_salary;
        let by_policy = |value: Option<String>| value.map(|v| (v, Source::Policy));
        Ok(match self.mode(topic) {
            AnswerMode::Ask => None,
            // where the rule cannot tell, the owner's own answer, if saved
            AnswerMode::WorkAuthorization => {
                by_policy(work_auth_answer(label, policy, country, self.kb)).or_else(|| self.saved(label))
            }
            AnswerMode::PostingRange => salary.and_then(full).map(|s| (s.to_owned(), Source::Posting)),
            // what the owner earns now is a fact: never the rule's number
            AnswerMode::SalaryRule if PAID_NOW.is_match(label) => self.saved(label),
            AnswerMode::SalaryRule => {
                let source = salary.and_then(full).map_or(Source::Policy, |_| Source::Posting);
                salary_answer(policy, country, salary).map(|v| (v, source))
            }
            AnswerMode::Preapproved => self.saved(label),
        })
    }

    fn general(&self, f: &FormField, label: &str) -> Result<Option<Found>> {
        static LANGUAGES: Rx = LazyLock::new(|| rx("programming|language|coding|tech"));
        let kb = self.kb;
        let ask = PROFILE.iter().find(|(_, rx)| rx.is_match(label)).map(|(a, _)| *a);
        if let Some(ask) = ask.filter(|a| *a != Ask::Years || general_experience(label))
            && let Some(value) = profile_value(ask, kb, self.today)?
        {
            return Ok(Some((value, Source::Profile)));
        }
        if !names_own_employer(label, kb)
            && let Some(found) = self.saved(label)
        {
            return Ok(Some(found));
        }
        match f.kind {
            Kind::Buttons | Kind::Radio | Kind::Select | Kind::Combobox | Kind::Checkbox | Kind::Text => {
                Ok(derived_yes(label, kb, &f.options).map(|v| (v.to_owned(), Source::KbAnswer)))
            }
            Kind::Checkboxes if LANGUAGES.is_match(label) => {
                let known = ["c++", "python", "rust", "java", "go"];
                let listed = |o: &String| known.contains(&o.to_lowercase().as_str());
                let langs = kb.profile.skills.get("languages").filter(|l| !l.is_empty());
                let langs = langs.filter(|_| f.options.iter().any(listed));
                Ok(langs.map(|l| (l.join("; "), Source::Profile)))
            }
            _ => Ok(None),
        }
    }

    /// The answer in the form the field takes, or None when it does not fit.
    fn fit(&self, f: &FormField, label: &str, topic: Option<&str>, found: Found) -> Option<Found> {
        static SPAN: Rx = LazyLock::new(|| rx(r"\b(?:months?|weeks?|days?)\b"));
        static AT_ONCE: Rx = LazyLock::new(|| rx("immediately|no notice period|right away|asap"));
        let (mut value, mut source) = found;
        if topic == Some("notice_period")
            && matches!(f.kind, Kind::Text | Kind::Number)
            && SPAN.is_match(label)
            && AT_ONCE.is_match(&value)
        {
            value = "0".to_owned(); // "Notice Period (months)" with "Immediately" saved
        }
        value = match f.kind {
            Kind::Number => {
                let published = source == Source::Posting;
                as_number(&value, label, topic, self.app.job_country, published)?
            }
            Kind::Date => start_date_from(&value, self.today)?,
            Kind::Checkboxes => pick_many(&f.options, &value)?,
            Kind::Select | Kind::Radio | Kind::Checkbox | Kind::Combobox | Kind::Buttons => {
                // A rule that fits none of the options ("8+ years ...?" -> "12" for Yes/No, or Yes/No for a form's own
                // list of right-to-work statuses) gives way to the owner's saved answer to this question.
                let by_rule = match topic {
                    None => source == Source::Profile,
                    Some(t) => source == Source::Policy && self.mode(t) == AnswerMode::WorkAuthorization,
                };
                let picked = match pick_option(&f.options, &value) {
                    None if by_rule => {
                        let saved = self.saved(label)?.0;
                        source = Source::KbAnswer;
                        pick_option(&f.options, &saved)
                    }
                    picked => picked,
                }?;
                if f.kind == Kind::Combobox && f.options.is_empty() && picked.chars().count() > 40 {
                    return None; // a sentence typed into a list with unknown options: ask instead
                }
                picked
            }
            _ => value,
        };
        Some((value, source))
    }
}

// --- numbers, salaries, dates ----------------------------------------------------------------------------------

static OTHER_CURRENCY: Rx = LazyLock::new(|| {
    rx(concat!(
        r"\b(?:eur|euros?|gbp|chf|pln|sek|nok|dkk|czk|huf|ron|kzt|rub|inr|cad|aud|sgd|aed)\b|",
        r"[€£₸₽₹]|zł|local currency",
    ))
});
static MONTHLY: Rx = LazyLock::new(|| {
    rx(r"monthly|per month|a month|/\s*month|monatlich|monatsgehalt|mensuel|в месяц|месячн")
});
static SHORT_PERIOD: Rx = LazyLock::new(|| rx(r"hourly|per hour|daily|day rate|weekly|per week|почасов"));
static AMOUNT: Rx = LazyLock::new(|| rx(r"\d+(?:[ ,]\d{3})*(?:\.\d+)?(?:\s*[kк](?![a-zа-я]))?"));
static DOLLARS: Rx = LazyLock::new(|| rx(r"usd|\$"));
static YEARLY: Rx = LazyLock::new(|| rx(r"year|annual|annum|\bp\.?a\b|yearly|\bгод|jahr"));
static PAID_NOW: Rx = LazyLock::new(|| {
    rx(concat!(
        r"\b(?:current|present|previous|last|most recent)\b[^.?!]{0,30}\b(?:salary|compensation|pay)\b|",
        r"\b(?:salary|compensation|pay)\b[^.?!]{0,30}\b(?:now|at present|at the moment|",
        r"currently(?!\s+(?:look|seek|expect|target|aim|want|hop|desir)))\b|",
        r"(?:текущ|нынешн|предыдущ|последн)\w+[^.?!]{0,30}(?:зарплат|заработн|оклад|доход)",
    ))
});

/// A number field takes digits only. None when the bare number would not say the same as the answer: a range, another
/// currency than the answer's (or an unnamed one outside the US), an hourly or daily rate. `published`: the amount is the
/// posting's own, so a field that names no currency means the posting's.
pub fn as_number(
    value: &str,
    label: &str,
    topic: Option<&str>,
    country: Option<&str>,
    published: bool,
) -> Option<String> {
    static A_YEAR: Rx = LazyLock::new(|| rx("year|annual|annum|год"));
    static LOCAL: Rx = LazyLock::new(|| rx("local currency"));
    let mut amounts = AMOUNT.find_iter(value);
    let (start, end) = amounts.next()?;
    if amounts.next().is_some() {
        return None;
    }
    let found = &value[start..end];
    let thousands = ['k', 'K', 'к', 'К'];
    let digits = found.trim_end_matches(|c| c == ' ' || thousands.contains(&c));
    let digits = ascii_digits(digits).replace([',', ' '], "");
    let mut number: f64 = strip(&digits).parse().ok().filter(|n: &f64| n.is_finite())?;
    if found.ends_with(thousands) {
        number *= 1000.0;
    }
    let salary = topic == Some("compensation");
    // a bare number is the owner's own
    if salary && strip(value) != strip(found) {
        if SHORT_PERIOD.is_match(label) || (LOCAL.is_match(label) && !published) {
            return None;
        }
        let (asked, given) = (currencies(label), currencies(value));
        let dollars = asked == ["$"] && given == ["USD"];
        if !given.is_empty() && !asked.is_empty() && asked != given && !dollars {
            return None;
        }
        if given.is_empty() && OTHER_CURRENCY.is_match(label) {
            return None;
        }
        let abroad = country.unwrap_or("").to_uppercase() != "US";
        if !published && abroad && DOLLARS.is_match(value) && !DOLLARS.is_match(label) {
            return None;
        }
        if MONTHLY.is_match(label) && A_YEAR.is_match(value) {
            number /= 12.0;
        } else if MONTHLY.is_match(value) && YEARLY.is_match(label) {
            return None; // a 13th salary, bonuses: not for us to multiply
        }
    }
    if number.fract() == 0.0 || salary {
        return Some((number.round_ties_even() as i128).to_string());
    }
    Some(number.to_string())
}

/// The upper bound of a published salary ("$120,000 - $175,000", "$120k - $175k", "до 1 500 000 ₸"): its largest
/// number. Millions are not read: "$2M" beside a salary is somebody's funding, and a wrong number would be sent.
fn salary_top(posting: &str) -> Option<i128> {
    static PENSION: Rx = LazyLock::new(|| rx(r"\b401\s?\(?k\)?"));
    static SALARY: Rx = LazyLock::new(|| {
        rx(concat!(
            r"(\d{1,3}(?:[,. \u00a0\u2009\u202f]\d{3})+(?!\d)|\d+)",
            r"([.,]\d{1,2}(?=\s?[kк](?!\w))|\.\d+)?(\s?[kк](?!\w))?",
        ))
    });
    let mut text = String::new();
    let mut from = 0;
    for (a, b) in PENSION.find_iter(posting) {
        text += &posting[from..a];
        text.push(' ');
        from = b;
    }
    text += &posting[from..];
    let numbers = SALARY.captures_iter(&text).map(|found| {
        let part = |i: usize| found.get(i).copied().flatten().map(|(a, b)| &text[a..b]);
        let mut digits: String = ascii_digits(part(1).unwrap_or(""))
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        digits += &ascii_digits(part(2).unwrap_or("")).replace(',', ".");
        let amount: f64 = digits.parse().unwrap_or(0.0);
        (amount * if part(3).is_some() { 1000.0 } else { 1.0 }) as i128
    });
    numbers.max()
}

/// `f"{n:,}"`
fn grouped(n: i128) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::from(if n < 0 { "-" } else { "" });
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    out
}

/// The currencies a text names, sorted. A bare «$» stays «$»: in Canada or Singapore it is another dollar.
fn currencies(text: &str) -> Vec<&'static str> {
    static KNOWN: LazyLock<Vec<(&'static str, PyRegex)>> = LazyLock::new(|| {
        let known = [
            ("CAD", r"\bcad\b|\bca?\$"),
            ("AUD", r"\baud\b|\bau?\$"),
            ("SGD", r"\bsgd\b|\bs\$"),
            ("HKD", r"\bhkd\b|\bhk\$"),
            ("USD", r"\busd\b|\bus\$"),
            ("EUR", r"\beur(?:os?)?\b|€"),
            ("GBP", r"\bgbp\b|£"),
            ("CHF", r"\bchf\b"),
            ("PLN", r"\bpln\b|zł"),
            ("SEK", r"\bsek\b"),
            ("NOK", r"\bnok\b"),
            ("DKK", r"\bdkk\b"),
            ("CZK", r"\bczk\b"),
            ("HUF", r"\bhuf\b"),
            ("RON", r"\bron\b"),
            ("INR", r"\binr\b|₹"),
            ("AED", r"\baed\b"),
            ("KZT", r"\bkzt\b|₸"),
            ("RUB", r"\brub\b|₽|руб"),
            ("JPY", r"\bjpy\b"),
            ("CNY", r"\bcny\b|\brmb\b|\bcn¥"),
        ];
        known.map(|(code, pattern)| (code, rx(pattern))).into()
    });
    static BARE: Rx = LazyLock::new(|| rx(r"(?<![a-z])\$"));
    let mut found: Vec<_> = KNOWN
        .iter()
        .filter(|(_, rx)| rx.is_match(text))
        .map(|(c, _)| *c)
        .collect();
    if !found
        .iter()
        .any(|c| ["USD", "CAD", "AUD", "SGD", "HKD"].contains(c))
        && BARE.is_match(text)
    {
        found.push("$");
    }
    if text.contains(['¥', '￥']) && !found.iter().any(|c| ["JPY", "CNY"].contains(c)) {
        found.push("¥"); // yen or yuan: the country tells
    }
    found.sort_unstable();
    found
}

/// The upper bound of the posting's own range, in its currency and for its period ("€80,000 - 95,000" -> "95,000 EUR per
/// year"). None (the owner is asked) when the text does not say one clear yearly or monthly amount.
fn posting_answer(posting: &str, country: Option<&str>) -> Option<String> {
    static MILLIONS: Rx = LazyLock::new(|| rx(r"\d\s?(?:m|mio|mln|mn|млн|м)(?!\w)|\bmillions?\b|миллион"));
    let top = salary_top(posting).filter(|top| *top != 0)?;
    let [code] = currencies(posting)[..] else {
        return None;
    };
    if SHORT_PERIOD.is_match(posting) || MILLIONS.is_match(posting) {
        return None;
    }
    let code = match (code, &*country.unwrap_or("").to_uppercase()) {
        ("$", "US") => "USD",
        ("¥", "JP") => "JPY",
        ("¥", "CN") => "CNY",
        ("¥", _) => return None,
        (code, _) => code,
    };
    // one unit is about a dollar
    let big_unit = ["EUR", "GBP", "USD", "CAD", "AUD", "SGD", "CHF", "$"].contains(&code);
    let period = if MONTHLY.is_match(posting) {
        "month"
    } else if YEARLY.is_match(posting) || (big_unit && top >= 30_000) {
        "year" // nobody pays 30,000 a month without saying so
    } else {
        return None; // "€10k", "2000 EUR": a bonus, a month, a year?
    };
    if big_unit && (top >= 1_000_000 || (period == "year" && top < 1_000)) {
        return None; // somebody's funding, two numbers read as one, or "60-95" that meant thousands
    }
    let top = grouped(top);
    Some(match code {
        "$" => format!("${top} per {period}"),
        _ => format!("{top} {code} per {period}"),
    })
}

/// `salary_rule` (ADR 0054): the posting's own range when it has one: its upper bound, or the range as written in a
/// market country; None (asked) when it cannot be read. Without a range: asked in a market country, elsewhere the
/// owner's amount for that country (`salary_by_country`) or the floor in USD a year.
pub fn salary_answer(policy: &Policy, country: Option<&str>, posting: Option<&str>) -> Option<String> {
    let posting = posting.unwrap_or("");
    if listed(&policy.salary_market_countries, country.unwrap_or("")) {
        return salary_top(posting)
            .filter(|top| *top != 0)
            .map(|_| strip(posting).to_owned());
    }
    if !strip(posting).is_empty() {
        return posting_answer(posting, country);
    }
    let country = country.unwrap_or("").to_uppercase();
    let mut own = policy.salary_by_country.iter();
    if let Some((_, amount)) =
        own.find(|(c, amount)| c.to_uppercase() == country && !strip(amount).is_empty())
    {
        return Some(strip(amount).to_owned());
    }
    let floor = i128::from(policy.salary_floor_usd_year);
    Some(format!("{} USD per year", grouped(floor)))
}

/// A date picker asks when the owner can start: the date their own saved notice answer gives ("Two weeks after signing
/// the offer" -> today + 14 days), as MM/DD/YYYY. A date written out (2027-01-25, 25.01.2027, 01/25/2027) is used as it
/// is unless it has passed. None when it names no date and no span.
pub fn start_date_from(answer: &str, today: Date) -> Option<String> {
    static AT_ONCE: Rx = LazyLock::new(|| {
        rx(concat!(
            r"\b(?:immediately|right away|asap|as soon as possible|no notice period)\b|",
            r"сразу|немедленно|в любое время",
        ))
    });
    static FULL: Rx = LazyLock::new(|| {
        rx(concat!(
            r"\b(20[0-9]{2})-([0-9]{1,2})-([0-9]{1,2})\b|\b([0-9]{1,2})\.([0-9]{1,2})\.(20[0-9]{2})\b|",
            r"\b([0-9]{1,2})/([0-9]{1,2})/(20[0-9]{2})\b",
        ))
    });
    static TOMORROW: Rx = LazyLock::new(|| rx(r"\btomorrow\b|\bзавтра\b"));
    static SPAN: Rx = LazyLock::new(|| rx(r"(\d+|[a-zа-я]+)\s+(day|week|month|дн|недел|месяц)"));
    let after = |days: i64| {
        let date = today.checked_add(days.days()).ok()?;
        Some(date.strftime("%m/%d/%Y").to_string())
    };
    if let Some(m) = FULL.groups(answer) {
        let part = |i: usize| m[i].and_then(|p| p.parse::<i16>().ok());
        let (y, month, d) = [(1, 2, 3), (6, 5, 4), (9, 7, 8)]
            .into_iter()
            .find_map(|(y, month, d)| Some((part(y)?, part(month)?, part(d)?)))?;
        let day = Date::new(y, i8::try_from(month).ok()?, i8::try_from(d).ok()?).ok()?;
        return (day >= today).then(|| day.strftime("%m/%d/%Y").to_string());
    }
    if TOMORROW.is_match(answer) {
        return after(1);
    }
    if AT_ONCE.is_match(answer) {
        // the next Monday, not today: still in the future when the form is read
        return after(7 - i64::from(today.weekday().to_monday_zero_offset()));
    }
    let found = SPAN.groups(answer)?;
    let n = match found[1]?.to_lowercase().as_str() {
        "a" | "an" | "one" | "одну" | "один" => 1,
        "two" | "две" | "два" => 2,
        "three" | "три" => 3,
        "four" | "четыре" => 4,
        "six" => 6,
        "eight" => 8,
        digits => int(digits).filter(|n| *n != 0)?,
    };
    let days = match found[2]?.to_lowercase().as_str() {
        "day" | "дн" => 1,
        "week" | "недел" => 7,
        _ => 30,
    };
    after(n.checked_mul(days)?)
}
