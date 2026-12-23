//! The answers of the Python code (`tools/rust_golden_mail.py`). `JOBPIPE_GOLDEN=/path cargo test` checks another file.

#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::fmt::Debug;
use std::path::PathBuf;

use jiff::Timestamp;
use jobpipe_mail::mail::parse_email;
use serde_json::{Map, Value, json};

const NOW: &str = "2026-12-07T05:30:00Z";

fn golden(key: &str) -> Vec<Value> {
    let path = std::env::var_os("JOBPIPE_GOLDEN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../tests/fixtures/rust_golden_mail.json")
        });
    let text = std::fs::read_to_string(path).unwrap();
    let mut all: Value = serde_json::from_str(&text).unwrap();
    serde_json::from_value(all[key].take()).unwrap()
}

fn now() -> Timestamp {
    NOW.parse().unwrap()
}

/// One character per byte.
fn raw(v: &Value) -> Vec<u8> {
    v.as_str()
        .unwrap()
        .chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap())
        .collect()
}

/// Prints the first differences and fails at the end, so one run shows more than one of them.
struct Diff(usize, usize);

impl Diff {
    fn check<T: PartialEq + Debug>(&mut self, case: impl Debug, got: T, want: T) {
        self.1 += 1;
        if got != want {
            self.0 += 1;
            if self.0 <= 8 {
                println!("--- {case:?}\n got {got:?}\nwant {want:?}");
            }
        }
    }

    fn done(self) {
        println!("{} cases", self.1);
        assert!(self.1 > 0 && self.0 == 0, "{} of {} differ", self.0, self.1);
    }
}

/// Without what is empty, as the tool writes it.
fn compact(v: Value) -> Value {
    let empty = |v: &Value| match v {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    };
    match v {
        Value::Object(m) => Value::Object(m.into_iter().filter(|(_, v)| !empty(v)).collect::<Map<_, _>>()),
        v => v,
    }
}

#[test]
fn mail() {
    let mut d = Diff(0, 0);
    for case in golden("mail") {
        let got = parse_email(&raw(&case["raw"]), None, 400, now()).map_or(Value::Null, |m| {
            let ext_id = if m.ext_id.starts_with("<no-id-") {
                "<no-id>".into()
            } else {
                m.ext_id
            };
            compact(json!({
                "ext_id": ext_id, "ts": m.ts, "from_addr": m.from_addr, "from_name": m.from_name, "to": m.to,
                "subject": m.subject, "text": m.text, "links": m.links, "in_reply_to": m.in_reply_to,
                "references": m.references, "invites": m.invites, "auto": m.auto,
            }))
        });
        d.check(&case["raw"], got, case["want"].clone());
    }
    d.done();
}
