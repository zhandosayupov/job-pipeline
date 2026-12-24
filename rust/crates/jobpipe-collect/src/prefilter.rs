//! Deterministic prefilter (`services/prefilter.py`): drops what is clearly out of scope, keeps the rest for labeling.
//! The rules and their order are described there.

use jobpipe_core::config::Filters;
use jobpipe_core::pystr::{PyRegex, escape, is_word};
use jobpipe_core::{Error, Result};
use serde_json::{Map, Value, json};

use crate::posting::Posting;
use crate::text;

enum Kind {
    Regex(PyRegex),
    /// A whole word; `c++` and `c#` keep their symbols.
    Word(PyRegex),
}

struct Entry {
    text: String,
    kind: Kind,
}

impl Entry {
    fn new(text: &str) -> Result<Self> {
        let compile =
            |p: &str| PyRegex::new(p, true).map_err(|e| Error::Config(format!("filters.yaml: {e}")));
        let kind = match text.strip_prefix("re:") {
            Some(p) => Kind::Regex(compile(p)?),
            None => Kind::Word(compile(&escape(text))?),
        };
        Ok(Self {
            text: text.to_owned(),
            kind,
        })
    }

    fn matches(&self, text: &str) -> bool {
        let rx = match &self.kind {
            Kind::Regex(rx) => return rx.is_match(text),
            Kind::Word(rx) => rx,
        };
        let part = |c: char| is_word(c) || matches!(c, '+' | '#');
        let mut from = 0;
        while let Some((a, b)) = rx.find(&text[from..]).map(|(a, b)| (from + a, from + b)) {
            if !text[..a].chars().next_back().is_some_and(part) && !text[b..].chars().next().is_some_and(part)
            {
                return true;
            }
            let Some(c) = text[a..].chars().next() else { break };
            from = a + c.len_utf8();
        }
        false
    }
}

struct List(Vec<Entry>);

impl List {
    fn new(entries: &[String]) -> Result<Self> {
        entries
            .iter()
            .map(|e| Entry::new(e))
            .collect::<Result<_>>()
            .map(Self)
    }

    fn first(&self, text: &str) -> Option<&str> {
        self.0.iter().find(|e| e.matches(text)).map(|e| e.text.as_str())
    }
}

#[derive(Debug)]
pub struct Decision {
    /// The rule that dropped the posting; None keeps it.
    pub rule: Option<&'static str>,
    pub matched: Option<String>,
    pub signals: Map<String, Value>,
}

pub struct Prefilter {
    title_include: List,
    title_exclude: List,
    title_exclude_exceptions: List,
    text_exclude: List,
    onsite_excluded_locations: List,
    years_exceptions: List,
    max_required_years: Option<i64>,
    work_authorized: Vec<String>,
}

/// The parts that are there and not empty, one per line.
fn lines(parts: &[Option<&str>]) -> String {
    parts
        .iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n")
}

impl Prefilter {
    pub fn new(f: &Filters, work_authorized: &[String]) -> Result<Self> {
        Ok(Self {
            title_include: List::new(&f.title_include)?,
            title_exclude: List::new(&f.title_exclude)?,
            title_exclude_exceptions: List::new(&f.title_exclude_exceptions)?,
            text_exclude: List::new(&f.text_exclude)?,
            onsite_excluded_locations: List::new(&f.onsite_excluded_locations)?,
            years_exceptions: List::new(&f.years_exceptions)?,
            max_required_years: f.max_required_years,
            work_authorized: work_authorized.iter().map(|c| c.to_uppercase()).collect(),
        })
    }

    /// A posting whose title or company is on `filters.years_exceptions`: the years gate leaves it alone.
    pub fn years_excepted(&self, text: &str) -> bool {
        self.years_exceptions.first(text).is_some()
    }

    pub fn decide(&self, p: &Posting) -> Decision {
        // Title rules first: they drop about 90% of the postings, and the signals read the whole description.
        let title_drop = |rule, matched: Option<&str>| Decision {
            rule: Some(rule),
            matched: matched.map(str::to_owned),
            signals: Map::new(),
        };
        if !self.title_include.0.is_empty() && self.title_include.first(&p.title).is_none() {
            return title_drop("title_not_eng", None);
        }
        if let Some(hit) = self.title_exclude.first(&p.title)
            && self.title_exclude_exceptions.first(&p.title).is_none()
        {
            return title_drop("title_excluded", Some(hit));
        }

        let (location, country) = (p.location.as_deref(), p.country.as_deref());
        let blob = lines(&[
            Some(&p.title),
            location,
            p.remote.as_deref(),
            Some(&p.description),
        ]);
        let visa = text::visa_signal(&blob);
        let remote = text::remote_signal(&lines(&[p.remote.as_deref(), location, Some(&p.title)]))
            .or_else(|| text::remote_signal(&p.description));
        let years = text::required_years(&p.description);
        let published = p.salary_text.clone().filter(|s| !s.is_empty());
        let signals = json!({
            "visa": visa.as_ref().map(|v| v.0),
            "visa_evidence": visa.as_ref().map(|v| &v.1),
            "remote": remote,
            "salary": published.or_else(|| text::salary_text(&p.description)),
            "lang": text::detect_lang(&format!("{}\n{}", p.title, p.description)),
            "excerpt": text::excerpt(&p.description, 700),
            "req_years": years,
        });
        let Value::Object(signals) = signals else {
            unreachable!("json! of an object")
        };

        let is_remote = remote == Some("remote");
        let (rule, matched) = if let Some(hit) = self
            .text_exclude
            .first(&format!("{}\n{}", p.title, p.description))
        {
            (Some("text_excluded"), Some(hit.to_owned()))
        } else if let Some(hit) = self
            .onsite_excluded_locations
            .first(&format!("{}\n{}", location.unwrap_or(""), country.unwrap_or("")))
            .filter(|_| !is_remote)
        {
            (Some("location_ru_by"), Some(hit.to_owned()))
        } else if let Some(n) = years.filter(|n| self.max_required_years.is_some_and(|max| *n > max))
            && self
                .years_exceptions
                .first(&format!("{}\n{}", p.title, p.company))
                .is_none()
        {
            (Some("too_many_years"), Some(format!("{n}+ years")))
        } else if let Some(("no", evidence)) = visa
            && !is_remote
            && !self
                .work_authorized
                .contains(&country.unwrap_or("").to_uppercase())
        {
            (Some("no_sponsorship"), Some(evidence))
        } else {
            (None, None)
        };
        Decision {
            rule,
            matched,
            signals,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_keep_their_symbols() {
        let hit = |e: &str, t: &str| Entry::new(e).unwrap().matches(t);
        assert!(hit("c++", "Senior C++ dev") && !hit("c", "Senior C++ dev") && !hit("ios", "Curiosity"));
        assert!(
            hit("aa", "aaa aa"),
            "an overlapping miss does not hide a later match"
        );
        assert!(Entry::new("re:(").is_err());
    }
}
