//! Random walks through the state machine of applying end where Python's do (`tools/rust_golden_apply.py`): the same
//! answers and messages after every call, the same tables at the end.
//! `JOBPIPE_GOLDEN=/path/big.json cargo test --test golden_apply` checks a larger file.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use jobpipe_apply::apply::{on_fill_result, on_submit_result, resolve_for, schedule};
use jobpipe_apply::forms::FormField;
use jobpipe_apply::kb::{self, Kb};
use jobpipe_apply::pending::{
    answer_questions, owner_decision, pending_action, pending_card, refill_answerable,
};
use jobpipe_apply::setbacks::{
    heal_lost_fills, heal_lost_submits, requeue_failed, submit_lost, worker_broken,
};
use jobpipe_core::clock::FakeClock;
use jobpipe_core::config::{Config, example};
use jobpipe_core::control::{SideEffects, set_flag};
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::notifier::{Buttons, Notifier};
use jobpipe_core::queue::{Queue, Want};
use jobpipe_core::{Error, Result};
use jobpipe_services::failures::stuck_sites;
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

struct Walk<'a> {
    conn: Connection,
    clock: FakeClock,
    cfg: Config,
    kb: Kb,
    chat: Chat,
    forms: &'a [Value],
}

impl Walk<'_> {
    fn form(&self, i: &Value) -> Vec<FormField> {
        let i = usize::try_from(i.as_u64().unwrap()).unwrap();
        serde_json::from_value(self.forms[i].clone()).unwrap()
    }

    fn call(&self, call: &Value) -> Result<Value> {
        let Self {
            conn,
            clock,
            cfg,
            kb,
            chat,
            ..
        } = self;
        let queue = Queue {
            conn,
            clock,
            cfg: &cfg.settings.queue,
        };
        let text = |i: usize| call[i].as_str().unwrap();
        let int = |i: usize| call[i].as_i64().unwrap();
        Ok(match text(0) {
            "schedule" => {
                let limit = usize::try_from(int(1)).unwrap();
                json!(schedule(conn, clock, cfg, &queue, chat, limit)?)
            }
            "resolve" => {
                let res = resolve_for(conn, clock, cfg, kb, text(1), &self.form(&call[2]))?;
                let open: Vec<&str> = res.unanswered.iter().map(|f| f.key.as_str()).collect();
                json!([res.manifest_hash(), open])
            }
            "fill" => {
                let r = serde_json::from_value(call[2].clone()).unwrap();
                json!(on_fill_result(conn, clock, cfg, &queue, chat, text(1), &r)?)
            }
            "submit" => {
                let mut r = call[2].clone();
                if !r["new_fields"].is_null() {
                    r["new_fields"] = json!(self.form(&r["new_fields"]));
                } else if let Some(r) = r.as_object_mut() {
                    r.remove("new_fields");
                }
                let r = serde_json::from_value(r).unwrap();
                json!(on_submit_result(conn, clock, cfg, Some(kb), chat, text(1), &r)?)
            }
            "heal" => json!([
                heal_lost_fills(conn, clock)?,
                heal_lost_submits(conn, clock, cfg, chat)?
            ]),
            "card" => json!(pending_card(conn, text(1))?),
            "refill" => json!(refill_answerable(conn, clock, cfg, kb)?),
            "answers" => {
                let (out, refilled) = answer_questions(conn, clock, cfg, chat, None, kb)?;
                json!([out.answered, out.for_owner, refilled])
            }
            "requeue" => json!(requeue_failed(conn, clock, cfg, call[1].as_bool().unwrap())?),
            "stuck" => json!(stuck_sites(conn, clock, call[1].as_i64(), call[2] == true)?),
            "flag" => json!(set_flag(conn, clock, text(1), text(2), "owner")?),
            "advance" => {
                clock.advance(int(1));
                Value::Null
            }
            "broken" => json!(worker_broken(conn, clock, chat, text(1), text(2), text(3))?),
            "finish" => {
                let want = Want {
                    types: &[text(1)],
                    ..Want::default()
                };
                match queue.lease("w", &want)? {
                    Some(task) => json!([task.id, queue.complete(task.id)?]),
                    None => Value::Null,
                }
            }
            "lost" => json!(submit_lost(conn, clock, cfg, chat, text(1))?),
            "decide" => json!(owner_decision(conn, clock, &queue, text(1), int(2))?),
            "tap" => json!(pending_action(conn, clock, &queue, text(1), int(2))?),
            "resolve_key" => {
                let se = SideEffects {
                    conn,
                    clock,
                    run_id: None,
                };
                json!(se.resolve(text(1), text(2), "owner")?)
            }
            other => panic!("unknown call {other}"),
        })
    }
}

/// The tables as the tool reads them.
const TABLES: [(&str, &str); 7] = [
    ("jobs", "SELECT id, state, updated_at FROM jobs ORDER BY rowid"),
    (
        "applications",
        "SELECT id, state, data_json, updated_at FROM applications ORDER BY rowid",
    ),
    (
        "events",
        "SELECT ts, entity, entity_id, kind, from_state, to_state, actor, data_json FROM events ORDER BY id",
    ),
    (
        "tasks",
        "SELECT id, type, payload_json, status, attempts, max_attempts, next_run_at, idempotency_key, last_error, \
         lease_owner, lease_until, updated_at FROM tasks ORDER BY id",
    ),
    (
        "side_effects",
        "SELECT key, kind, status, data_json, created_at, updated_at FROM side_effects ORDER BY key",
    ),
    (
        "control",
        "SELECT key, value, updated_at FROM control ORDER BY key",
    ),
    (
        "questions",
        "SELECT id, pattern, label, kind, options_json, app_ids_json, state, answer, created_at FROM questions \
         ORDER BY id",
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

/// The home directory of one walk, removed at the end.
struct Home(PathBuf);

impl Home {
    fn new(name: usize) -> Self {
        let home = std::env::temp_dir().join(format!("jobpipe-walk-{}-{name}", std::process::id()));
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config.example/kb");
        std::fs::create_dir_all(home.join("kb")).unwrap();
        for file in std::fs::read_dir(example).unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), home.join("kb").join(file.file_name())).unwrap();
        }
        std::fs::write(home.join("cv.pdf"), "%PDF").unwrap();
        std::fs::write(home.join("letter.txt"), "Hello,\r\nбуду рад\n").unwrap();
        Self(home)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Goes one walk and returns its first difference from Python: what follows it would only repeat it.
fn go(name: usize, walk: &Value, forms: &[Value]) -> Option<String> {
    let home = Home::new(name);
    let at = home.0.to_str().unwrap().replace('\\', "/");
    let walk: Value = serde_json::from_str(&walk.to_string().replace("@home", &at)).unwrap();
    let mut cfg = example();
    cfg.home = home.0.clone();
    cfg.settings.timezone = walk["cfg"]["timezone"].as_str().unwrap().to_owned();
    cfg.settings.queue = Default::default();
    cfg.policy = serde_json::from_value(walk["cfg"]["policy"].clone()).unwrap();
    let w = Walk {
        conn: memory_db(),
        clock: FakeClock::new(NOW),
        cfg,
        kb: kb::load(&home.0.join("kb")).unwrap(),
        chat: Chat::default(),
        forms,
    };
    load(&w.conn, &walk["db"]);
    let calls = walk["calls"].as_array().unwrap();
    for (i, call) in calls.iter().enumerate() {
        w.clock.advance(1);
        let got = w.call(call).unwrap_or_else(|e| match e {
            Error::InvalidTransition(_) => json!({"error": "InvalidTransition"}),
            Error::StaleState(_) => json!({"error": "StaleState"}),
            Error::NotFound(_) => json!({"error": "NotFound"}),
            Error::Paused => json!({"error": "Paused"}),
            e => json!({"error": e.to_string()}),
        });
        let mut answer = vec![got];
        answer.append(&mut w.chat.0.borrow_mut());
        let (got, want) = (Value::from(answer), &walk["answers"][i]);
        if got != *want {
            return Some(format!(
                "walk {name}, call {i} {call}\n  rust   {got}\n  python {want}"
            ));
        }
    }
    for (table, sql) in TABLES {
        let got = rows(&w.conn, sql);
        let want = walk["left"][table].as_array().unwrap();
        let first = (0..got.len().max(want.len())).find(|i| got.get(*i) != want.get(*i));
        if let Some(i) = first {
            let (got, want) = (json!(got.get(i)), json!(want.get(i)));
            return Some(format!(
                "walk {name}, {table} {i}\n  rust   {got}\n  python {want}"
            ));
        }
    }
    None
}

#[test]
fn a_walk_ends_where_python_ends_it() {
    let raw = match std::env::var("JOBPIPE_GOLDEN") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("../../../../tests/fixtures/rust_golden_apply.json").to_owned(),
    };
    let golden: Value = serde_json::from_str(&raw).unwrap();
    let list = |key: &str| golden[key].as_array().unwrap();
    assert!(!list("walks").is_empty());
    let walks = list("walks").iter().enumerate();
    let wrong: Vec<String> = walks.filter_map(|(i, w)| go(i, w, list("forms"))).collect();
    let first = wrong[..wrong.len().min(5)].join("\n");
    assert!(wrong.is_empty(), "{} walks differ:\n{first}", wrong.len());
}
