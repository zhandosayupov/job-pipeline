//! `jobpipe kb extract cv.md` (`services/kb_extract.py`): a first draft of the knowledge base from the owner's CV.
//!
//! Every fact must quote a line that is really in the CV, and its numbers and technologies must be there too; anything
//! else is dropped and listed. The result is `kb/facts.draft.yaml`: it never overwrites `facts.yaml`, the owner merges it.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use jobpipe_core::pystr::{PyRegex, head, repr_list, squeeze};
use jobpipe_core::{Error, Result};
use jobpipe_services::lax::{Answer, Fields};
use jobpipe_services::llm::{LlmError, Router};
use jobpipe_services::prompts::Pseudonymizer;

use crate::kb::{Contribution, Fact, FactKind, Role, RoleKind};

const ROLE_KINDS: [(&str, RoleKind); 2] = [("job", RoleKind::Job), ("project", RoleKind::Project)];
const FACT_KINDS: [(&str, FactKind); 7] = [
    ("achievement", FactKind::Achievement),
    ("responsibility", FactKind::Responsibility),
    ("skill", FactKind::Skill),
    ("education", FactKind::Education),
    ("award", FactKind::Award),
    ("project", FactKind::Project),
    ("other", FactKind::Other),
];
const CONTRIBUTIONS: [(&str, Contribution); 3] = [
    ("me", Contribution::Me),
    ("team", Contribution::Team),
    ("led", Contribution::Led),
];

static PUNCTUATION: LazyLock<PyRegex> =
    LazyLock::new(|| PyRegex::new(r"[^\w%+#.]+", false).expect("a valid pattern"));
static NUMBER: LazyLock<PyRegex> =
    LazyLock::new(|| PyRegex::new(r"\d+(?:[.,]\d+)?", false).expect("a valid pattern"));

/// What the model found in the CV, not checked yet.
#[derive(Debug, Default)]
pub struct Extracted {
    pub roles: Vec<Role>,
    /// Each with the CV line it came from.
    pub facts: Vec<(Fact, String)>,
}

#[derive(Debug, Default)]
pub struct ExtractResult {
    pub roles: Vec<Role>,
    pub facts: Vec<Fact>,
    /// Why something was left out, for the owner.
    pub dropped: Vec<String>,
}

struct ReadRole(Role);
struct ReadFact(Fact, String);

/// One of the words of `table`; the first is the default.
fn one_of<T: Copy, const N: usize>(f: &mut Fields, name: &str, table: &[(&'static str, T); N]) -> T {
    let word = f.literal_or(name, &table.map(|(w, _)| w), table[0].0);
    table
        .iter()
        .find(|(w, _)| *w == word)
        .map_or(table[0].1, |(_, v)| *v)
}

fn word<T: Copy + PartialEq>(table: &[(&'static str, T)], value: T) -> &'static str {
    table.iter().find(|(_, v)| *v == value).map_or("", |(w, _)| w)
}

impl Answer for ReadRole {
    fn read(f: &mut Fields) -> Self {
        let role = Role {
            id: f.string("id"),
            employer: f.string("employer"),
            title: f.string_or("title", ""),
            start: f.string("start"),
            end: f.maybe_string("end"),
            location: f.maybe_string("location"),
            kind: one_of(f, "kind", &ROLE_KINDS),
            stack: f.strings("stack"),
            link: f.maybe_string("link"),
        };
        f.no_other_fields(&[
            "id", "employer", "title", "start", "end", "location", "kind", "stack", "link",
        ]);
        Self(role)
    }
}

impl Answer for ReadFact {
    fn read(f: &mut Fields) -> Self {
        let fact = Fact {
            id: f.string("id"),
            statement: f.string("statement"),
            phrasings: f.strings("phrasings"),
            role: f.maybe_string("role"),
            kind: one_of(f, "kind", &FACT_KINDS),
            contribution: one_of(f, "contribution", &CONTRIBUTIONS),
            tech: f.strings("tech"),
            tags: f.strings("tags"),
            source: f.maybe_string("source"),
            date: f.maybe_string("date"),
        };
        let quote = f.string_or("quote", "");
        f.no_other_fields(&[
            "id",
            "statement",
            "phrasings",
            "role",
            "kind",
            "contribution",
            "tech",
            "tags",
            "source",
            "date",
            "quote",
        ]);
        Self(fact, quote)
    }
}

impl Answer for Extracted {
    fn read(f: &mut Fields) -> Self {
        Self {
            roles: f
                .list::<ReadRole>("roles", false)
                .into_iter()
                .map(|r| r.0)
                .collect(),
            facts: f
                .list::<ReadFact>("facts", false)
                .into_iter()
                .map(|r| (r.0, r.1))
                .collect(),
        }
    }
}

fn norm(s: &str) -> String {
    squeeze(&PUNCTUATION.replace(&s.to_lowercase(), " "))
}

pub fn check(out: Extracted, cv: &str) -> ExtractResult {
    let mut res = ExtractResult::default();
    let body = norm(cv);
    for r in out.roles {
        if body.contains(&norm(&r.employer)) {
            res.roles.push(r);
        } else {
            // no employer name in the log
            res.dropped
                .push(format!("role {}: its employer is not in the CV", r.id));
        }
    }
    let mut seen: Vec<String> = Vec::new();
    for (mut f, quote) in out.facts {
        if let Some(why) = refusal(&f, &quote, &body) {
            res.dropped.push(format!("{}: {why}", f.id));
            continue;
        }
        if seen.contains(&f.id) {
            f.id = format!("{}-{}", f.id, seen.len());
        }
        if !seen.contains(&f.id) {
            seen.push(f.id.clone());
        }
        f.role = f.role.filter(|id| res.roles.iter().any(|r| r.id == *id));
        f.source = Some("kb extract".into());
        res.facts.push(f);
    }
    res
}

/// Why a fact cannot be trusted: truth starts here, so a doubt drops it.
fn refusal(f: &Fact, quote: &str, body: &str) -> Option<String> {
    let q = norm(quote);
    if q.is_empty() || !body.contains(&q) {
        return Some("quote not found in the CV".into());
    }
    let numbers = NUMBER.find_iter(&f.statement).map(|(a, b)| &f.statement[a..b]);
    let missing: Vec<&str> = numbers.filter(|n| !quote.contains(n)).collect();
    if !missing.is_empty() {
        return Some(format!("numbers {} not in its quote", repr_list(&missing)));
    }
    let tech: Vec<&String> = f.tech.iter().filter(|t| !body.contains(&norm(t))).collect();
    (!tech.is_empty()).then(|| format!("technologies {} not in the CV", repr_list(&tech)))
}

/// The CV goes out pseudonymized and the answer is never restored: the fact base needs no name, e-mail or phone, so they
/// cannot reach the draft file or the console. The router must be without the profile's values for the same reason.
pub fn extract(
    router: &Router,
    cv_text: &str,
    pii: &[(String, Vec<String>)],
) -> std::result::Result<ExtractResult, LlmError> {
    let redacted = Pseudonymizer::new(pii)?.redact(cv_text);
    let variables = [("cv", head(&redacted, 20_000))];
    let out = router.complete_as::<Extracted>("kb_extract", &variables, true)?;
    Ok(check(out.data, &redacted))
}

pub fn write_draft(res: &ExtractResult, kb_dir: &Path) -> Result<PathBuf> {
    let path = kb_dir.join("facts.draft.yaml");
    std::fs::create_dir_all(kb_dir)
        .and_then(|()| std::fs::write(&path, draft(res)))
        .map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
    Ok(path)
}

/// The same data as Python's file, with simpler quoting and no line wrapping.
pub fn draft(res: &ExtractResult) -> String {
    let mut out = String::from(
        "# DRAFT from `jobpipe kb extract`. Review every line against your CV, fix wording, then move\n\
         # what is true into facts.yaml. Dropped by the checks:\n",
    );
    for d in &res.dropped {
        out += &format!("#   {d}\n");
    }
    out += if res.roles.is_empty() {
        "roles: []\n"
    } else {
        "roles:\n"
    };
    for r in &res.roles {
        let mut e = Entry::new(&mut out);
        e.text("id", &r.id);
        e.text("employer", &r.employer);
        e.text("title", &r.title);
        e.text("start", &r.start);
        e.maybe("end", &r.end);
        e.maybe("location", &r.location);
        e.text("kind", word(&ROLE_KINDS, r.kind));
        e.list("stack", &r.stack);
        e.maybe("link", &r.link);
    }
    out += if res.facts.is_empty() {
        "facts: []\n"
    } else {
        "facts:\n"
    };
    for f in &res.facts {
        let mut e = Entry::new(&mut out);
        e.text("id", &f.id);
        e.text("statement", &f.statement);
        e.list_if_any("phrasings", &f.phrasings);
        e.maybe("role", &f.role);
        if f.kind != FactKind::default() {
            e.text("kind", word(&FACT_KINDS, f.kind));
        }
        if f.contribution != Contribution::default() {
            e.text("contribution", word(&CONTRIBUTIONS, f.contribution));
        }
        e.list_if_any("tech", &f.tech);
        e.list_if_any("tags", &f.tags);
        e.maybe("source", &f.source);
        e.maybe("date", &f.date);
    }
    out
}

/// One mapping of a YAML list, written field by field.
struct Entry<'a> {
    out: &'a mut String,
    lead: &'static str,
}

impl<'a> Entry<'a> {
    fn new(out: &'a mut String) -> Self {
        Self { out, lead: "- " }
    }

    fn line(&mut self, name: &str, value: &str) {
        *self.out += &format!("{}{name}:{value}\n", self.lead);
        self.lead = "  ";
    }

    fn text(&mut self, name: &str, value: &str) {
        self.line(name, &format!(" {}", scalar(value)));
    }

    fn maybe(&mut self, name: &str, value: &Option<String>) {
        if let Some(v) = value {
            self.text(name, v);
        }
    }

    fn list(&mut self, name: &str, items: &[String]) {
        self.line(name, if items.is_empty() { " []" } else { "" });
        for i in items {
            *self.out += &format!("  - {}\n", scalar(i));
        }
    }

    fn list_if_any(&mut self, name: &str, items: &[String]) {
        if !items.is_empty() {
            self.list(name, items);
        }
    }
}

/// Plain only when no YAML version can read the text as anything but itself; else in double quotes.
fn scalar(s: &str) -> String {
    const WORDS: [&str; 9] = ["y", "n", "yes", "no", "on", "off", "true", "false", "null"];
    let plain = |c: char| c.is_alphanumeric() || " .,;()+%/_-'&=*<>".contains(c);
    let safe = s.starts_with(char::is_alphabetic)
        && s.chars().all(plain)
        && !s.ends_with(' ')
        && !WORDS.contains(&s.to_lowercase().as_str());
    if safe {
        return s.to_owned();
    }
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\n' => out.push_str("\\n"),
            '\0'..='\x1f'
            | '\x7f'..='\u{9f}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{feff}'
            | '\u{fffe}'
            | '\u{ffff}' => {
                out.push_str(&format!("\\u{:04X}", u32::from(c)));
            }
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use jobpipe_core::config::{Secrets, example as config};
    use jobpipe_core::{clock::FakeClock, db::testing::memory_db, http::FakeTransport};
    use serde_json::json;

    use super::*;

    #[test]
    fn contact_details_are_neither_sent_nor_stored() {
        let cv = "Alex Example, alex@example.com, +0 000 000 0000\n- Cut p99 latency by 35% (C++)\n";
        let facts = json!({"facts": [{"id": "f", "statement": "Cut p99 latency by 35%", "tech": ["C++"],
                                      "quote": "- Cut p99 latency by 35% (C++)"},
                                     {"id": "me", "statement": "By {{NAME}}", "quote": "{{NAME}}, {{EMAIL}}"}]});
        let reply = json!({"choices": [{"message": {"content": facts.to_string()}}]}).to_string();
        let t = FakeTransport::default().on("", 200, "application/json", reply.as_bytes());
        let (mut cfg, conn) = (config(), memory_db());
        cfg.secrets = Secrets::new([("GEMINI_API_KEY".to_owned(), "k".to_owned())].into());
        cfg.llm.personal_on_training_providers = true; // the example says no: the owner decides
        let clock = FakeClock::new("2026-11-26T06:00:00Z");
        let router = Router::new(&cfg, &conn, &clock, &t);

        let res = extract(&router, cv, &crate::kb::example().pii_values()).unwrap();
        let sent = t.seen.borrow().join("\n");
        assert!(
            sent.contains("{{NAME}}, {{EMAIL}}, {{PHONE}}") && sent.contains("p99"),
            "{sent}"
        );
        assert!(!sent.contains("alex@example.com") && !sent.contains("Alex Example"));
        let dir = std::env::temp_dir().join(format!("jobpipe-kb-extract-{}", std::process::id()));
        let text = std::fs::read_to_string(write_draft(&res, &dir).unwrap()).unwrap();
        assert!(
            text.contains("- id: f\n") && !text.contains("Alex") && !text.contains("alex@"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
