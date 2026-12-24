//! The ported functions give the answers of the Python code (`tools/rust_golden.py`).
//! `JOBPIPE_GOLDEN=/path/big.json cargo test --test golden` checks a larger file.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use jobpipe_services::failures::classify;
use jobpipe_services::label::{LabelBatch, verify};
use jobpipe_services::llm::parse;
use jobpipe_services::prompts::Pseudonymizer;
use serde_json::{Value, json};

fn golden() -> Value {
    let raw = match std::env::var("JOBPIPE_GOLDEN") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("../../../../tests/fixtures/rust_golden.json").to_owned(),
    };
    serde_json::from_str(&raw).unwrap()
}

/// Every case is checked, then the first few differences are shown together.
fn check(key: &str, answer: impl Fn(&Value) -> (Value, Value)) {
    let g = golden();
    let rows = g[key].as_array().unwrap();
    let wrong: Vec<String> = rows
        .iter()
        .map(|r| (r, answer(r)))
        .filter(|(_, (got, want))| got != want)
        .map(|(r, (got, want))| format!("input {}\n  rust   {got}\n  python {want}", r[0]))
        .collect();
    let first = wrong[..wrong.len().min(5)].join("\n");
    assert!(
        wrong.is_empty() && !rows.is_empty(),
        "{} differences:\n{first}",
        wrong.len()
    );
}

#[test]
fn labels_are_read_and_checked() {
    let now = "2026-12-23T06:00:00Z".parse().unwrap();
    check("labels", |r| {
        let got = match parse::<LabelBatch>(r[0].as_str().unwrap()) {
            Ok(batch) => batch
                .0
                .iter()
                .map(|l| Value::Object(verify(l, r[1].as_str().unwrap(), r[2].as_str(), now)))
                .collect(),
            // two parsers, two wordings
            Err(e) if e.starts_with("not valid JSON") => json!("not valid JSON"),
            Err(e) => json!(e),
        };
        (got, r[3].clone())
    });
}

#[test]
fn personal_values_are_hidden_and_restored() {
    let person = [
        ("NAME", vec!["Jane Q. Roe", "Jane", ""]),
        ("email", vec!["jane.roe@example.com"]),
        ("PHONE", vec!["+7 700 000-00-00", "\u{a0}"]),
        ("CITY", vec!["Ёлкин Й"]),
        ("LINK_X", vec!["https://x.example/(jane)?a=1"]),
        ("NONE", vec![]),
    ];
    let person = person.map(|(k, v)| (k.to_owned(), v.into_iter().map(str::to_owned).collect()));
    let p = Pseudonymizer::new(&person).unwrap();
    check("personal", |r| {
        let hidden = p.redact(r[0].as_str().unwrap());
        (json!([hidden, p.restore(&hidden)]), json!([r[1], r[2]]))
    });
}

#[test]
fn failures_have_their_causes() {
    check("failures", |r| {
        let (key, label) = classify(r[0].as_str().unwrap());
        (json!([key, label]), json!([r[1], r[2]]))
    });
}
