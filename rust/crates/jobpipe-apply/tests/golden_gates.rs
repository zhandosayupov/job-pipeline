//! The gates and the form answers give the answers of the Python code (`tools/rust_golden_gates.py`).
//! `JOBPIPE_GOLDEN=/path/big.json cargo test --test golden_gates` checks a larger file.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::collections::BTreeSet;
use std::sync::LazyLock;

use jiff::civil::Date;
use jobpipe_apply::derive::{Question, derive, names_own_employer};
use jobpipe_apply::forms::{self, Application, FormField, Resolution};
use jobpipe_apply::kb::{Kb, Role};
use jobpipe_apply::policy::{ApplyFacts, Decision, decide_apply, decide_message, needs_sponsorship};
use jobpipe_apply::truth::{Claim, Context, TruthGate, canon, experience_years};
use jobpipe_core::Result;
use jobpipe_core::config::Policy;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

struct Golden {
    raw: Value,
    kbs: Vec<Kb>,
    policies: Vec<Policy>,
}

fn read<T: DeserializeOwned>(v: &Value) -> T {
    serde_json::from_value(v.clone()).unwrap()
}

fn read_or_empty<T: DeserializeOwned>(v: &Value) -> Vec<T> {
    if v.is_null() { Vec::new() } else { read(v) }
}

static GOLDEN: LazyLock<Golden> = LazyLock::new(|| {
    let raw = match std::env::var("JOBPIPE_GOLDEN") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("../../../../tests/fixtures/rust_golden_gates.json").to_owned(),
    };
    let raw: Value = serde_json::from_str(&raw).unwrap();
    let kb = |k: &Value| Kb {
        profile: read(&k["profile"]),
        roles: read_or_empty(&k["roles"]),
        facts: read_or_empty(&k["facts"]),
        answers: read_or_empty(&k["answers"]),
    };
    Golden {
        kbs: raw["kbs"].as_array().unwrap().iter().map(kb).collect(),
        policies: read(&raw["policies"]),
        raw,
    }
});

fn kb(i: &Value) -> &'static Kb {
    &GOLDEN.kbs[i.as_u64().unwrap() as usize]
}

fn policy(i: &Value) -> &'static Policy {
    &GOLDEN.policies[i.as_u64().unwrap() as usize]
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn day(v: &Value) -> Date {
    text(v).parse().unwrap()
}

/// The answer, or "error" where Python raises.
fn or_error<T: Serialize>(answer: Result<T>) -> Value {
    answer.map_or(json!("error"), |a| json!(a))
}

/// Every case is checked against its last element, then the first few differences are shown together.
fn check(key: &str, answer: impl Fn(&Value) -> Value) {
    let rows = GOLDEN.raw[key].as_array().unwrap();
    let wrong: Vec<String> = rows
        .iter()
        .map(|r| (r, answer(r), r.as_array().unwrap().last().unwrap()))
        .filter(|(_, got, want)| got != *want)
        .map(|(r, got, want)| format!("input {r}\n  rust   {got}\n  python {want}"))
        .collect();
    let first = wrong[..wrong.len().min(5)].join("\n");
    assert!(
        wrong.is_empty() && !rows.is_empty(),
        "{key}: {} of {} differ:\n{first}",
        wrong.len(),
        rows.len()
    );
}

#[test]
fn claims_are_checked() {
    check("truth", |r| {
        let allowed: Vec<&str> = r[2].as_array().unwrap().iter().map(text).collect();
        let about = Context {
            allowed: &allowed,
            job_text: text(&r[3]),
        };
        let claims = TruthGate::new(kb(&r[1]), about, day(&r[4])).map(|gate| {
            let report = gate.check(text(&r[0]));
            assert_eq!(report.ok(), report.unmatched().count() == 0);
            let row = |c: &Claim| json!([c.kind, c.text, c.ok, c.fact_id]);
            report.claims.iter().map(row).collect::<Vec<_>>()
        });
        or_error(claims)
    });
    check("canon", |r| json!(canon(text(&r[0]))));
    check("years", |r| or_error(experience_years(kb(&r[1]), day(&r[0]))));
}

#[test]
fn questions_are_settled_by_rule() {
    check("derive", |r| {
        let options: Vec<String> = read(&r[2]);
        let q = Question {
            label: text(&r[0]),
            kind: text(&r[1]),
            options: &options,
            company: text(&r[3]),
            source: text(&r[4]),
        };
        or_error(derive(&q, kb(&r[5]), policy(&r[6]), day(&r[7])))
    });
    check("own_employer", |r| {
        json!(names_own_employer(text(&r[0]), kb(&r[1])))
    });
}

#[test]
fn labels_and_options_are_understood() {
    check("topics", |r| {
        assert_eq!(json!(forms::topic_of(text(&r[0]))), r[1], "{}", r[0]);
        json!(forms::general_experience(text(&r[0])))
    });
    check("options", |r| {
        let options: Vec<String> = read(&r[0]);
        assert_eq!(json!(forms::pick_option(&options, text(&r[1]))), r[2], "{r}");
        json!(forms::pick_many(&options, text(&r[1])))
    });
    check("fields", |r| {
        serde_json::from_value::<FormField>(r[0].clone()).map_or(json!("error"), |f| json!(f))
    });
}

#[test]
fn numbers_salaries_and_dates_are_worded() {
    check("salary", |r| {
        json!(forms::salary_answer(policy(&r[0]), r[1].as_str(), r[2].as_str()))
    });
    check("numbers", |r| {
        let (topic, country) = (r[2].as_str(), r[3].as_str());
        json!(forms::as_number(
            text(&r[0]),
            text(&r[1]),
            topic,
            country,
            r[4] == true
        ))
    });
    check("dates", |r| {
        let role = json!({"id": "r", "employer": "Acme", "start": r[0]});
        json!(serde_json::from_value::<Role>(role).ok().map(|role| role.start))
    });
    check("start", |r| {
        json!(forms::start_date_from(text(&r[0]), day(&r[1])))
    });
}

#[test]
fn forms_are_answered() {
    check("forms", |r| {
        let fields: Vec<FormField> = read(&r[0]);
        let given = |name: &str| r[3][name].as_str();
        let app = Application {
            job_country: given("job_country"),
            lang: given("lang").unwrap_or("en"),
            cv_path: given("cv_path"),
            letter: given("letter"),
            posting_salary: given("posting_salary"),
        };
        let res = forms::resolve(&fields, kb(&r[1]), policy(&r[2]), &app, day(&r[4]));
        or_error(res.map(|res| {
            let without = Resolution {
                fields: Vec::new(),
                ..res.clone()
            };
            json!({
                "answers": res.answers,
                "unanswered": res.unanswered,
                "asked": res.topics_asked,
                "preapproved": res.topics_preapproved,
                "hash": res.manifest_hash(),
                "keys_hash": without.manifest_hash(),
            })
        }))
    });
}

fn decided(d: &Decision) -> Value {
    json!([d.route.as_str(), d.reasons])
}

#[test]
fn autonomy_is_decided() {
    check("apply", |r| {
        let f = &r[1];
        let flag = |name: &str| f[name].as_bool().unwrap();
        let facts = ApplyFacts {
            platform: read(&f["platform"]),
            protected: flag("protected"),
            dry_run: flag("dry_run"),
            paused: flag("paused"),
            already_applied: flag("already_applied"),
            truth_ok: flag("truth_ok"),
            unanswered_questions: read(&f["unanswered_questions"]),
            similar_role_warning: flag("similar_role_warning"),
            applied_today: read(&f["applied_today"]),
            topics_asked: read(&f["topics_asked"]),
            topics_preapproved: read(&f["topics_preapproved"]),
            job_country: read(&f["job_country"]),
            posting_salary_known: flag("posting_salary_known"),
        };
        decided(&decide_apply(policy(&r[0]), &facts))
    });
    check("messages", |r| {
        let topics: BTreeSet<String> = read(&r[2]);
        decided(&decide_message(policy(&r[0]), text(&r[1]), &topics))
    });
    check("sponsorship", |r| {
        json!(needs_sponsorship(policy(&r[0]), r[1].as_str()))
    });
}
