//! The knowledge base (`services/kb.py`): the only source of truth for anything sent on the owner's behalf. It lives in
//! `$JOBPIPE_HOME/kb/`, never in the repository.

use std::path::Path;
use std::sync::LazyLock;

use jobpipe_core::config::Ordered;
use jobpipe_core::pystr::{PyRegex, int, split, squeeze, strip};
use jobpipe_core::{Error, Result};
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoleKind {
    #[default]
    Job,
    Project,
}

/// A date that cannot be read would answer a form with a wrong month, or stop every answer.
fn month(date: String) -> std::result::Result<String, String> {
    static DATE: LazyLock<PyRegex> = LazyLock::new(|| {
        PyRegex::new(r"^(\d{4})(?:-(\d{1,2})(?:-\d{1,2})?)?\Z", false).expect("a valid pattern")
    });
    if date.is_empty() {
        return Ok(date);
    }
    let text = strip(&date);
    let bad = || format!("a role's date is YYYY-MM or YYYY, not {date:?}");
    let found = DATE.groups(text).ok_or_else(bad)?;
    let year = found[1].unwrap_or("");
    match found[2] {
        None => Ok(year.to_owned()),
        Some(m) => match int(m) {
            Some(m @ 1..=12) => Ok(format!("{year}-{m:02}")),
            _ => Err(bad()),
        },
    }
}

fn start_month<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    month(String::deserialize(d)?).map_err(D::Error::custom)
}

fn end_month<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<String>, D::Error> {
    let date = Option::<String>::deserialize(d)?;
    date.map(month).transpose().map_err(D::Error::custom)
}

/// A job held or a project: employer, title, dates.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Role {
    pub id: String,
    /// For a project, its name.
    pub employer: String,
    #[serde(default)]
    pub title: String,
    /// YYYY-MM or YYYY
    #[serde(deserialize_with = "start_month")]
    pub start: String,
    /// None: present
    #[serde(default, deserialize_with = "end_month")]
    pub end: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub kind: RoleKind,
    #[serde(default)]
    pub stack: Vec<String>,
    #[serde(default)]
    pub link: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FactKind {
    #[default]
    Achievement,
    Responsibility,
    Skill,
    Education,
    Award,
    Project,
    Other,
}

/// What the owner may claim as theirs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Contribution {
    #[default]
    Me,
    Team,
    Led,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fact {
    pub id: String,
    /// The canonical wording.
    pub statement: String,
    /// Other allowed wordings of the same claim.
    #[serde(default)]
    pub phrasings: Vec<String>,
    /// The `Role.id` it belongs to; None: general.
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub kind: FactKind,
    #[serde(default)]
    pub contribution: Contribution,
    /// Technologies this fact proves.
    #[serde(default)]
    pub tech: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub date: Option<String>,
}

impl Fact {
    pub fn wordings(&self) -> impl Iterator<Item = &str> {
        std::iter::once(&self.statement)
            .chain(&self.phrasings)
            .map(String::as_str)
    }
}

/// The owner's verbatim answer to a recurring question.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    pub topic: String,
    /// Regexes matched against form labels.
    #[serde(default)]
    pub question_patterns: Vec<String>,
    pub answer: String,
    #[serde(default)]
    pub answer_ru: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct School {
    pub institution: String,
    #[serde(default)]
    pub degree: String,
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Education {
    /// Rendered as given.
    Line(String),
    School(School),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub name: String,
    #[serde(default)]
    pub headline: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub phone: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub links: Ordered<String>,
    #[serde(default)]
    pub citizenship: Option<String>,
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub education: Vec<Education>,
    #[serde(default)]
    pub relocation: Option<String>,
    /// group -> items, all backed by facts
    #[serde(default)]
    pub skills: Ordered<Vec<String>>,
}

fn full(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

impl Profile {
    /// Education as plain text, whichever form it was written in.
    pub fn education_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for e in &self.education {
            match e {
                Education::Line(line) => out.push(line.clone()),
                Education::School(s) => {
                    let years: Vec<&str> = full(&s.start)
                        .into_iter()
                        .chain([full(&s.end).unwrap_or("present")])
                        .collect();
                    let years = years.join("-");
                    let parts = [&s.degree, &s.institution, full(&s.location).unwrap_or(""), &years];
                    let parts: Vec<&str> = parts.into_iter().filter(|p| !p.is_empty()).collect();
                    out.push(parts.join(", "));
                    if s.degree.to_lowercase().contains("bachelor of science") {
                        out.push("BSc".into()); // the usual abbreviation of the same degree
                    }
                    out.extend(s.notes.iter().cloned());
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct Kb {
    pub profile: Profile,
    pub roles: Vec<Role>,
    pub facts: Vec<Fact>,
    pub answers: Vec<Answer>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FactsFile {
    roles: Vec<Role>,
    facts: Vec<Fact>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AnswersFile {
    /// `answers:` with nothing under it is left when the only answer is taken back.
    answers: Option<Vec<Answer>>,
}

/// An absent or empty file holds nothing.
fn read<T: DeserializeOwned>(dir: &Path, name: &str) -> Result<T> {
    let text = match std::fs::read_to_string(dir.join(name)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(Error::Config(format!("kb/{name}: {e}"))),
    };
    let value: serde_yaml_ng::Value = serde_yaml_ng::from_str(&text).map_err(|e| bad(name, &e))?;
    let value = if value.is_null() {
        serde_yaml_ng::Mapping::new().into()
    } else {
        value
    };
    serde_yaml_ng::from_value(value).map_err(|e| bad(name, &e))
}

fn bad(name: &str, e: &serde_yaml_ng::Error) -> Error {
    Error::Config(format!("kb/{name}: {e}"))
}

pub fn load(dir: &Path) -> Result<Kb> {
    let facts: FactsFile = read(dir, "facts.yaml")?;
    let kb = Kb {
        profile: read(dir, "profile.yaml")?,
        roles: facts.roles,
        facts: facts.facts,
        answers: read::<AnswersFile>(dir, "answers.yaml")?
            .answers
            .unwrap_or_default(),
    };
    kb.check()
}

impl Kb {
    fn check(self) -> Result<Self> {
        for (i, f) in self.facts.iter().enumerate() {
            if self.facts[..i].iter().any(|g| g.id == f.id) {
                return Err(Error::Config(format!(
                    "kb/facts.yaml: duplicate fact id {:?}",
                    f.id
                )));
            }
            if full(&f.role).is_some_and(|r| self.role(r).is_none()) {
                return Err(Error::Config(format!(
                    "kb/facts.yaml: fact {:?} points at an unknown role",
                    f.id
                )));
            }
        }
        Ok(self)
    }

    pub fn fact(&self, id: &str) -> Option<&Fact> {
        self.facts.iter().find(|f| f.id == id)
    }

    pub fn role(&self, id: &str) -> Option<&Role> {
        self.roles.iter().find(|r| r.id == id)
    }

    /// Every technology a fact or the profile names, with repeats.
    pub fn technologies(&self) -> impl Iterator<Item = &str> {
        let skills = self.profile.skills.0.iter().flat_map(|(_, items)| items);
        self.facts
            .iter()
            .flat_map(|f| &f.tech)
            .chain(skills)
            .map(String::as_str)
    }

    /// The answer whose matching pattern is the most specific (the longest): the owner's answer to this exact question
    /// beats a broad pattern. Of two equally long ones the later wins.
    pub fn answer_for(&self, question: &str) -> Option<&Answer> {
        let question = squeeze(question);
        let mut best: Option<(&Answer, usize)> = None;
        for a in &self.answers {
            for p in &a.question_patterns {
                let n = p.chars().count();
                let longest = best.is_none_or(|(_, len)| n >= len);
                let same = || {
                    plainly(p, &question)
                        .unwrap_or_else(|| PyRegex::new(p, true).is_ok_and(|re| re.is_match(&question)))
                };
                if longest && same() {
                    best = Some((a, n));
                }
            }
        }
        best.map(|(a, _)| a)
    }

    /// Adds the personal values to those a router hides; the owner's own win over the configured ones.
    pub fn hide_in(&self, pii: &mut Vec<(String, Vec<String>)>) {
        for (name, values) in self.pii_values() {
            match pii.iter_mut().find(|(n, _)| *n == name) {
                Some(known) => known.1 = values,
                None => pii.push((name, values)),
            }
        }
    }

    /// The values hidden from LLM providers in personal requests (ADR 0008).
    pub fn pii_values(&self) -> Vec<(String, Vec<String>)> {
        let p = &self.profile;
        let first = split(&p.name).next().map(str::to_owned);
        let name = std::iter::once(p.name.clone()).chain(first).collect();
        let mut out = vec![("NAME".to_owned(), name)];
        out.extend(full(&p.email).map(|v| ("EMAIL".to_owned(), vec![v.to_owned()])));
        out.extend(full(&p.phone).map(|v| ("PHONE".to_owned(), vec![v.to_owned()])));
        let link = |(k, v): &(String, String)| (format!("LINK_{}", k.to_uppercase()), vec![v.clone()]);
        out.extend(p.links.0.iter().map(link));
        out
    }
}

/// Whether `pattern` is found in `question` (one space between words), when that can be told without a regex engine.
/// Saved answers bring hundreds of patterns like `^are\s+you\s+over\s+18\?$`: compiling each for every question took
/// 14 s of CPU a run on the VM. None: the pattern has to be compiled.
fn plainly(pattern: &str, question: &str) -> Option<bool> {
    let folds = |c: char| c.is_ascii() || ('\u{400}'..='\u{45f}').contains(&c); // upper and lower case, nothing else
    if pattern.contains('|') || question.chars().any(|c| !folds(c) && c.is_alphabetic()) {
        return None;
    }
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
    let Some(body) = pattern.strip_prefix('^') else {
        let literal = pattern
            .chars()
            .all(|c| folds(c) && (c.is_alphanumeric() || " -,'/:;\"".contains(c)));
        let all = |s: &str| s.chars().map(lower).collect::<String>();
        return literal.then(|| all(question).contains(&all(pattern)));
    };
    let (mut p, mut q) = (body.chars().peekable(), question.chars());
    while let Some(c) = p.next() {
        let want = match c {
            '$' if p.peek().is_none() => return Some(q.next().is_none()),
            '\\' => match p.next()? {
                's' if p.next() == Some('+') => ' ',
                e if e.is_ascii_punctuation() || e == ' ' => e,
                _ => return None,
            },
            c if folds(c) && (c.is_alphanumeric() || " -,'/:;\"_%&#@!=<>~`".contains(c)) => c,
            _ => return None,
        };
        if matches!(p.peek(), Some('?' | '*' | '+' | '{')) {
            return None;
        }
        if q.next().map(lower) != Some(lower(want)) {
            return Some(false);
        }
    }
    Some(true)
}

/// The made-up knowledge base of `config.example/kb`.
#[cfg(test)]
pub fn example() -> Kb {
    load(Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../config.example/kb"
    )))
    .unwrap()
}

#[cfg(test)]
mod tests {
    /// The short way and the regex engine agree wherever the short way answers.
    #[test]
    fn plain_patterns_match_as_the_engine_does() {
        let patterns = [
            r"^are\s+you\s+over\s+18\?$",
            r"^are\s+you",
            r"^are\s+you\s+over\s+18\?",
            "^are you$",
            r"^are\ you$",
            "^",
            "^$",
            r"^a\.b$",
            r"^a.b$",
            "^ab?$",
            r"^ab\?$",
            "^a|b$",
            r"^why\s+.+\?$",
            r"^why\s*us$",
            r"^\w+$",
            "notice period",
            "c++",
            "salary (usd)",
            "Срок уведомления",
            r"^срок\s+уведомления$",
            r"^ваш\s+e\-mail\:$",
            "^k$",
            "k",
            "^a$b",
            "^a+$",
            r"^a\s{2}b$",
            r"^a\",
            "^[a",
            "",
            "18",
            r"^100%$",
            r"^\(optional\)\s+link$",
        ];
        let questions = [
            "Are you over 18?",
            "are you",
            "ARE YOU OVER 18? yes",
            "a.b",
            "axb",
            "ab?",
            "a",
            "ab",
            "b",
            "Why us?",
            "why us",
            "",
            "Your notice period?",
            "C++",
            "Salary (USD)",
            "срок уведомления",
            "СРОК УВЕДОМЛЕНИЯ",
            "Ваш E-mail:",
            "\u{212a}",
            "K",
            "\u{17f}",
            "a b",
            "aa",
            "100%",
            "(Optional) link",
            "Straße",
            "İ",
            "18",
            "Ёлка",
            "a$b",
        ];
        let mut told = 0;
        for p in patterns {
            for q in questions {
                let Some(short) = plainly(p, q) else { continue };
                told += 1;
                let engine = PyRegex::new(p, true).is_ok_and(|re| re.is_match(q));
                assert_eq!(short, engine, "{p:?} in {q:?}");
            }
        }
        assert!(told > 350, "{told}");
        assert_eq!(
            plainly(r"^are\s+you\s+over\s+18\?$", "Are you over 18?"),
            Some(true)
        );
    }

    use super::*;

    #[test]
    fn the_example_loads() {
        let kb = example();
        assert_eq!(
            kb.answer_for("What is your  notice period?").unwrap().topic,
            "notice_period"
        );
        assert!(kb.answer_for("Favourite colour?").is_none());
        assert_eq!(kb.role("searchco").unwrap().start, "2023-07");
        assert!(kb.technologies().any(|t| t == "ClickHouse"));
        let hidden: Vec<String> = kb.pii_values().into_iter().map(|(k, _)| k).collect();
        assert_eq!(hidden, ["NAME", "EMAIL", "PHONE", "LINK_GITHUB"]);
        assert_eq!(kb.profile.education_lines().len(), 1);
    }

    #[test]
    fn a_fact_of_an_unknown_role_is_an_error() {
        let mut kb = example();
        kb.facts[0].role = Some("nobody".into());
        assert!(kb.clone().check().is_err());
        kb.facts[0].role = None;
        kb.facts[0].id = kb.facts[1].id.clone();
        assert!(kb.check().is_err());
    }
}
