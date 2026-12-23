//! CV rendering and `kb extract` give the answers of the Python code (`tools/rust_golden_render.py`).
//! `JOBPIPE_GOLDEN=/path/big.json cargo test --test golden_render` checks a larger file.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use jobpipe_apply::kb::{Fact, Kb, Profile, Role};
use jobpipe_apply::kb_extract::{self, Extracted};
use jobpipe_apply::render::{CvContent, build_tex};
use jobpipe_services::llm::parse;
use serde::Deserialize;
use serde_json::{Value, json};

fn check(key: &str, answer: impl Fn(&Value) -> (Value, Value)) {
    let raw = match std::env::var("JOBPIPE_GOLDEN") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("../../../../tests/fixtures/rust_golden_render.json").to_owned(),
    };
    let g: Value = serde_json::from_str(&raw).unwrap();
    let rows = g[key].as_array().unwrap();
    let wrong: Vec<String> = rows
        .iter()
        .map(|r| (r, answer(r)))
        .filter(|(_, (got, want))| got != want)
        .map(|(r, (got, want))| format!("input {}\n  rust   {got}\n  python {want}", r[0]))
        .collect();
    let first = wrong[..wrong.len().min(3)].join("\n");
    assert!(
        wrong.is_empty() && !rows.is_empty(),
        "{} of {} differ:\n{first}",
        wrong.len(),
        rows.len()
    );
}

#[derive(Deserialize)]
struct Case {
    profile: Profile,
    roles: Vec<Role>,
    facts: Vec<Fact>,
}

#[test]
fn the_tex_is_the_same_byte_for_byte() {
    check("render", |r| {
        // from the text, not a parsed value: links and skill groups are in the owner's order
        let case: Case = serde_json::from_str(r[0].as_str().unwrap()).unwrap();
        let kb = Kb {
            profile: case.profile,
            roles: case.roles,
            facts: case.facts,
            answers: Vec::new(),
        };
        let content = CvContent {
            summary: r[1].as_str().unwrap().into(),
            bullets: serde_json::from_value(r[2].clone()).unwrap(),
            skills_order: serde_json::from_value(r[3].clone()).unwrap(),
        };
        (json!(build_tex(&kb, &content).ok()), r[4].clone())
    });
}

#[test]
fn only_quoted_facts_reach_the_draft() {
    check("extract", |r| {
        let out = match parse::<Extracted>(r[0].as_str().unwrap()) {
            Ok(out) => out,
            Err(e) => return (json!([e, null]), json!([r[2], r[3]])),
        };
        let res = kb_extract::check(out, r[1].as_str().unwrap());
        let draft: Value = serde_yaml_ng::from_str(&kb_extract::draft(&res)).unwrap();
        (json!([res.dropped, draft]), json!([r[2], r[3]]))
    });
}
