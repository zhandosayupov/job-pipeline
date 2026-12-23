//! Companies with a live process and the daily list of open replies, as Python has them (`tools/rust_golden_live.py`).
//! `JOBPIPE_GOLDEN=/path/big.json cargo test --test golden_live` checks a larger file.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::cell::RefCell;

use jobpipe_apply::live::{protect_live, remind_replies};
use jobpipe_apply::protect::unprotect;
use jobpipe_core::clock::{Clock, FakeClock, local};
use jobpipe_core::config::{Config, Policy, Protected, example, read};
use jobpipe_core::control::set_flag;
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::events::transition;
use jobpipe_core::notifier::{Buttons, Notifier};
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result};
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{Connection, params_from_iter};
use serde_json::{Value, json};

const NOW: &str = "2026-11-26T06:00:00Z"; // the tool's NOW

/// What was sent since the last call.
#[derive(Default)]
struct Chat(RefCell<Vec<Value>>);

impl Notifier for Chat {
    fn send_card(&self, text: &str, _: bool, buttons: &Buttons) -> bool {
        self.0.borrow_mut().push(json!(["send", text, buttons]));
        true
    }

    fn send_file(&self, path: &str, caption: &str) -> bool {
        let name = path.rsplit('/').next();
        self.0.borrow_mut().push(json!(["file", name, caption]));
        true
    }
}

const TABLES: [(&str, &str); 4] = [
    ("jobs", "SELECT id, protected FROM jobs ORDER BY rowid"),
    (
        "applications",
        "SELECT id, state, updated_at FROM applications ORDER BY rowid",
    ),
    (
        "events",
        "SELECT ts, entity, entity_id, kind, from_state, to_state, actor, data_json FROM events ORDER BY id",
    ),
    (
        "control",
        "SELECT key, value, updated_at FROM control ORDER BY key",
    ),
];

fn rows(conn: &Connection, sql: &str) -> Vec<Value> {
    let mut q = conn.prepare(sql).unwrap();
    let n = q.column_count();
    let cell = |v: ValueRef| match v {
        ValueRef::Integer(i) => json!(i),
        ValueRef::Null => Value::Null,
        v => match v.as_str().unwrap() {
            s if s.starts_with(['{', '[']) => serde_json::from_str(s).unwrap(),
            s => json!(s),
        },
    };
    let read = |r: &rusqlite::Row| (0..n).map(|i| Ok(cell(r.get_ref(i)?))).collect();
    let rows = q.query_map([], read).unwrap();
    rows.collect::<rusqlite::Result<_>>().unwrap()
}

fn load(conn: &Connection, db: &Value) {
    conn.pragma_update(None, "foreign_keys", false).unwrap(); // the tables come in the order of their names
    for (table, rows) in db.as_object().unwrap() {
        for row in rows.as_array().unwrap() {
            let row = row.as_object().unwrap();
            let columns: Vec<&str> = row.keys().map(String::as_str).collect();
            let values = row.values().map(|v| match v {
                Value::Null => Sql::Null,
                Value::Number(n) => Sql::Integer(n.as_i64().unwrap()),
                Value::String(s) => s.clone().into(),
                v => v.to_string().into(),
            });
            let marks = vec!["?"; row.len()].join(", ");
            let sql = format!("INSERT INTO {table} ({}) VALUES ({marks})", columns.join(", "));
            conn.execute(&sql, params_from_iter(values)).unwrap();
        }
    }
    conn.pragma_update(None, "foreign_keys", true).unwrap();
}

fn call(call: &Value, conn: &Connection, clock: &FakeClock, cfg: &Config, chat: &Chat) -> Result<Value> {
    let text = |i: usize| call[i].as_str().unwrap();
    Ok(match text(0) {
        "protect" => json!(protect_live(conn, clock, cfg, chat)?),
        "remind" => json!(remind_replies(conn, clock, cfg, chat)?),
        "unprotect" => {
            let today = local(clock.now(), &cfg.settings.timezone)?.date();
            json!(unprotect(&cfg.home.join("config"), conn, clock, today, text(1))?)
        }
        "advance" => {
            clock.advance(call[1].as_i64().unwrap());
            Value::Null
        }
        "flag" => json!(set_flag(conn, clock, text(1), text(2), "owner")?),
        "move" => {
            transition(
                conn,
                clock,
                Entity::Application,
                text(1),
                text(2),
                None,
                "system",
                None,
            )?;
            Value::Null
        }
        other => panic!("unknown call {other}"),
    })
}

/// The first difference of one case from Python.
fn go(n: usize, case: &Value) -> Option<String> {
    let mut cfg = example();
    cfg.home = std::env::temp_dir().join(format!("jobpipe-live-{}-{n}", std::process::id()));
    cfg.settings.timezone = case["tz"].as_str().unwrap().to_owned();
    cfg.settings.inbox = Default::default();
    cfg.policy = Policy::default();
    let dir = cfg.home.join("config");
    std::fs::create_dir_all(&dir).unwrap();
    let list = json!({"companies": case["protected"]}).to_string(); // JSON is YAML
    std::fs::write(dir.join("protected.yaml"), list).unwrap();
    let (conn, clock, chat) = (memory_db(), FakeClock::new(NOW), Chat::default());
    load(&conn, &case["db"]);
    let mut wrong = None;
    for (i, c) in case["calls"].as_array().unwrap().iter().enumerate() {
        clock.advance(1);
        let got = call(c, &conn, &clock, &cfg, &chat).unwrap_or_else(|e| match e {
            Error::InvalidTransition(_) => json!({"error": "InvalidTransition"}),
            Error::StaleState(_) => json!({"error": "StaleState"}),
            e => json!({"error": e.to_string()}),
        });
        let mut answer = vec![got];
        answer.append(&mut chat.0.borrow_mut());
        let (got, want) = (Value::from(answer), &case["answers"][i]);
        if got != *want {
            wrong = Some(format!("case {n}, call {i} {c}\n  rust   {got}\n  python {want}"));
            break;
        }
    }
    for (table, sql) in TABLES {
        let (got, want) = (json!(rows(&conn, sql)), &case["left"][table]);
        if wrong.is_none() && got != *want {
            wrong = Some(format!("case {n}, {table}\n  rust   {got}\n  python {want}"));
        }
    }
    let left: Protected = read(&dir, "protected.yaml").unwrap();
    let entries = left.companies.iter();
    let got: Value = entries
        .map(|e| json!([e.name, e.aliases, e.domains, e.reason, e.until]))
        .collect();
    std::fs::remove_dir_all(&cfg.home).unwrap();
    let want = &case["companies"];
    wrong.or_else(|| {
        (got != *want).then(|| format!("case {n}, protected.yaml\n  rust   {got}\n  python {want}"))
    })
}

#[test]
fn live_processes_are_found_as_python_finds_them() {
    let raw = match std::env::var("JOBPIPE_GOLDEN") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("../../../../tests/fixtures/rust_golden_live.json").to_owned(),
    };
    let golden: Value = serde_json::from_str(&raw).unwrap();
    let cases = golden["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let wrong: Vec<String> = cases.iter().enumerate().filter_map(|(n, c)| go(n, c)).collect();
    let first = wrong[..wrong.len().min(4)].join("\n");
    assert!(wrong.is_empty(), "{} cases differ:\n{first}", wrong.len());
}
