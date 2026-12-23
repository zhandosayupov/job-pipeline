//! The same calls of the Bot API as Python's for the owner's commands, taps and texts (`tools/rust_golden_bot.py`).
//! `JOBPIPE_GOLDEN=/path/big.json cargo test --test golden_bot` checks a larger file.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jobpipe_bot::dispatch::handle;
use jobpipe_bot::poll::{Api, Event};
use jobpipe_bot::service::Service;
use jobpipe_core::clock::FakeClock;
use jobpipe_core::config::{Config, Settings, example};
use jobpipe_core::db::testing::migrate;
use jobpipe_core::http::{Request, Response, Transport};
use jobpipe_core::pystr::PyRegex;
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{Connection, params_from_iter};
use serde_json::{Value, json};

const NOW: &str = "2026-11-26T06:00:00Z"; // the tool's NOW
const OWNER: i64 = 1;

/// Telegram: keeps the calls in the form of the tool.
#[derive(Default)]
struct Telegram {
    calls: Mutex<Vec<Value>>,
    no_edit: Mutex<bool>,
}

impl Transport for Telegram {
    fn send(&self, r: &Request) -> Result<Response, String> {
        let method = r.url.rsplit('/').next().unwrap();
        let mut answer = json!({"ok": true, "result": {"message_id": 900}});
        if method == "getMe" {
            answer["result"] = json!({"username": "My_Bot", "active_usernames": ["my_bot", "Second_Bot"]});
        } else {
            let mut body = r.body.unwrap().clone();
            let body = body.as_object_mut().unwrap();
            if let Some(markup) = body.remove("reply_markup") {
                let rows = markup["inline_keyboard"].as_array().unwrap().iter();
                let row = |row: &Value| -> Value {
                    let buttons = row.as_array().unwrap().iter();
                    buttons.map(|b| json!([b["text"], b["callback_data"]])).collect()
                };
                body.insert("buttons".into(), rows.map(row).collect());
            }
            self.calls.lock().unwrap().push(json!([method, body]));
            if method == "editMessageText" && *self.no_edit.lock().unwrap() {
                answer = json!({"ok": false, "error_code": 400, "description": "message can't be edited"});
            }
        }
        Ok(Response {
            status: 200,
            content_type: "application/json".into(),
            location: None,
            retry_after: None,
            body: Box::new(std::io::Cursor::new(answer.to_string())),
        })
    }

    fn send_raw(&self, _: &Request, _: &str, _: &[u8]) -> Result<Response, String> {
        Err("no files here".into())
    }
}

/// The home directory of one case, removed at the end.
struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn load(conn: &Connection, db: &Value) {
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
}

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

const TABLES: [(&str, &str); 10] = [
    ("jobs", "id, state, protected, data_json, updated_at"),
    ("applications", "id, state, data_json, updated_at"),
    ("conversations", "id, state, data_json, updated_at"),
    ("questions", "*"),
    (
        "messages",
        "id, conversation_id, channel, ext_id, from_addr, from_name, body, data_json, ts",
    ),
    (
        "tasks",
        "type, status, payload_json, idempotency_key, next_run_at",
    ),
    ("side_effects", "key, status"),
    (
        "events",
        "ts, entity, entity_id, kind, from_state, to_state, actor, data_json",
    ),
    ("control", "key, value, updated_at"),
    ("held_messages", "text, n"),
];

/// Without the size of the database file and the seconds /pause took.
fn steady(calls: &[Value]) -> Value {
    let mut text = Value::from(calls.to_vec()).to_string();
    for (pattern, plain) in [(r"\d+ КБ", "N КБ"), (r"заняла [\d.]+ с", "заняла N с")] {
        let rx = PyRegex::new(pattern, false).unwrap();
        while let Some((from, to)) = rx.find(&text).filter(|(a, b)| &text[*a..*b] != plain) {
            text.replace_range(from..to, plain);
        }
    }
    serde_json::from_str(&text).unwrap()
}

fn config(v: &Value, home: &Path) -> Config {
    let mut cfg = example();
    cfg.home = home.to_owned();
    cfg.db_path = home.join("t.db");
    cfg.settings = Settings::default();
    cfg.settings.timezone = v["timezone"].as_str().unwrap().to_owned();
    cfg.settings.label = serde_json::from_value(v["label"].clone()).unwrap();
    cfg.policy = serde_json::from_value(v["policy"].clone()).unwrap();
    cfg.filters = serde_json::from_value(v["filters"].clone()).unwrap();
    cfg
}

/// The tool's update number `n`.
fn event(step: &Value, n: usize) -> Event {
    let (chat, from) = (json!({"id": OWNER}), json!({"id": OWNER}));
    let message = |text: &Value| json!({"message_id": n, "chat": chat, "from": from, "text": text});
    if !step["text"].is_null() {
        return Event::Message(serde_json::from_value(message(&step["text"])).unwrap());
    }
    let mut tap = json!({"id": n.to_string(), "from": from, "data": step["tap"]});
    if !step["on"].is_null() {
        tap["message"] = message(&step["on"]);
        tap["message"]["caption"] = step["caption"].clone();
    }
    Event::Callback(serde_json::from_value(tap).unwrap())
}

/// The first difference of one case from Python.
fn go(n: usize, case: &Value) -> Option<String> {
    let home = std::env::temp_dir().join(format!("jobpipe-bot-{}-{n}", std::process::id()));
    let home = Home(home);
    std::fs::create_dir_all(home.0.join("config")).unwrap();
    std::fs::create_dir_all(home.0.join("kb")).unwrap();
    let list = json!({"companies": case["cfg"]["protected"]}).to_string(); // JSON is YAML
    std::fs::write(home.0.join("config/protected.yaml"), list).unwrap();
    let kb = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../config.example/kb");
    for file in std::fs::read_dir(kb).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_file() {
            std::fs::copy(file.path(), home.0.join("kb").join(file.file_name())).unwrap();
        }
    }
    let conn = Connection::open(home.0.join("t.db")).unwrap();
    conn.execute_batch("PRAGMA synchronous = OFF; BEGIN").unwrap();
    migrate(&conn).unwrap();
    conn.execute_batch("COMMIT; PRAGMA foreign_keys = OFF; BEGIN")
        .unwrap(); // the tables come by name
    load(&conn, &case["db"]);
    conn.execute_batch("COMMIT").unwrap();

    let clock = Arc::new(FakeClock::new(NOW));
    let telegram = Arc::new(Telegram::default());
    let cfg = Arc::new(config(&case["cfg"], &home.0));
    let mut service = Service::new(cfg, clock.clone(), telegram.clone());
    (service.dashboard_after, service.random) = (None, || 0.4);
    let (service, api) = (Arc::new(service), Api::new(telegram.clone(), "1:x"));

    let steps = case["steps"].as_array().unwrap().iter();
    for (i, (step, want)) in steps.zip(case["answers"].as_array().unwrap()).enumerate() {
        clock.advance(1 + step["wait"].as_i64().unwrap());
        *telegram.no_edit.lock().unwrap() = step["no_edit"] == json!(true);
        let done = handle(&service, &api, event(step, i + 1));
        let mut calls = std::mem::take(&mut *telegram.calls.lock().unwrap());
        let why = done.err().map(|e| e.to_string());
        if why.is_some() {
            calls.push("error".into());
        }
        let got = steady(&calls);
        if got != *want {
            let why = why.unwrap_or_default();
            return Some(format!(
                "case {n}, step {step} {why}\n  rust   {got}\n  python {want}"
            ));
        }
    }
    for (table, columns) in TABLES {
        let mut got = rows(&conn, &format!("SELECT {columns} FROM {table} ORDER BY rowid"));
        if table == "control" {
            got.sort_by_key(|r| r[0].as_str().unwrap().to_owned());
        }
        let want = case["left"][table].as_array().unwrap();
        for i in 0..got.len().max(want.len()) {
            if got.get(i) != want.get(i) {
                let (got, want) = (json!(got.get(i)), json!(want.get(i)));
                return Some(format!(
                    "case {n}, {table} row {i}\n  rust   {got}\n  python {want}"
                ));
            }
        }
    }
    let answers = std::fs::read_to_string(home.0.join("kb/answers.yaml")).unwrap();
    (json!(answers) != case["left"]["answers.yaml"]).then(|| format!("case {n}: answers.yaml\n{answers}"))
}

#[test]
fn the_owner_sees_what_python_shows() {
    let raw = match std::env::var("JOBPIPE_GOLDEN") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("../../../../tests/fixtures/rust_golden_bot.json").to_owned(),
    };
    let all: Value = serde_json::from_str(&raw).unwrap();
    let cases = all["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let wrong: Mutex<Vec<String>> = Mutex::default();
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                loop {
                    let n = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(case) = cases.get(n) else { return };
                    wrong.lock().unwrap().extend(go(n, case));
                }
            });
        }
    });
    let wrong = wrong.into_inner().unwrap();
    let first = wrong[..wrong.len().min(6)].join("\n");
    assert!(
        wrong.is_empty(),
        "{} of {} cases differ:\n{first}",
        wrong.len(),
        cases.len()
    );
}
