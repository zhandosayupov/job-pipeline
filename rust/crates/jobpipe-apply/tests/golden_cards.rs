//! What the owner sees in Telegram is what the Python code shows him (`tools/rust_golden_cards.py`).
//! `JOBPIPE_GOLDEN=/path/big.json cargo test --test golden_cards` checks a larger file.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};
use jobpipe_apply::{cards, dashboard, funnel, limits, status};
use jobpipe_core::clock::{FakeClock, iso};
use jobpipe_core::config::{Config, example, read};
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::notifier::{Buttons, Edited, Notifier, mute};
use jobpipe_core::queue::Queue;
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result, control};
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

const NOW: &str = "2026-11-26T06:00:00Z"; // the tool's NOW

fn golden(key: &str) -> Vec<Value> {
    let raw = match std::env::var("JOBPIPE_GOLDEN") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("../../../../tests/fixtures/rust_golden_cards.json").to_owned(),
    };
    let mut all: Value = serde_json::from_str(&raw).unwrap();
    match all[key].take() {
        Value::Array(rows) if !rows.is_empty() => rows,
        _ => panic!("no cases under {key}"),
    }
}

/// Every case is checked, then the first few differences are shown together.
fn report(wrong: &[String]) {
    let first = wrong[..wrong.len().min(5)].join("\n");
    assert!(wrong.is_empty(), "{} differences:\n{first}", wrong.len());
}

/// The last item of a row is Python's answer to the others.
fn check(key: &str, answer: impl Fn(&[Value]) -> Value) {
    let mut wrong = Vec::new();
    for row in golden(key) {
        let (want, input) = row.as_array().unwrap().split_last().unwrap();
        let got = answer(input);
        if got != *want {
            let input = json!(input);
            wrong.push(format!("input {input}\n  rust   {got}\n  python {want}"));
        }
    }
    report(&wrong);
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}

#[test]
fn a_site_has_the_same_platform_and_form() {
    check("platform", |r| {
        json!(limits::platform_of(text(&r[0]), r[1].as_str()))
    });
    check("form_url", |r| {
        json!(limits::form_url(text(&r[0]), r[1].as_str(), text(&r[2])))
    });
    check("captcha", |r| json!(limits::captcha_name(r[0].as_str())));
}

#[test]
fn a_quiet_ends_when_python_ends_it() {
    check("mute", |r| {
        let now: Timestamp = text(&r[1]).parse().unwrap();
        json!(mute::parse(text(&r[0]), now, text(&r[2])).ok().map(iso))
    });
    check("span", |r| {
        json!(mute::span(SignedDuration::from_secs(r[0].as_i64().unwrap())))
    });
}

#[test]
fn the_same_states_wait_for_the_owner() {
    check("needs_human", |r| {
        let of = [Entity::Job, Entity::Application, Entity::Conversation];
        let entity = of.into_iter().find(|e| e.name() == text(&r[0])).unwrap();
        json!(entity.needs_human())
    });
}

#[derive(Default)]
struct Chat {
    sent: RefCell<Vec<Value>>,
    ends: Cell<Option<Edited>>,
    posted: Cell<i64>,
}

impl Chat {
    fn note(&self, what: Value) {
        self.sent.borrow_mut().push(what);
    }
}

impl Notifier for Chat {
    fn send_card(&self, text: &str, _: bool, buttons: &Buttons) -> bool {
        self.note(json!(["send", text, buttons]));
        true
    }

    fn send_file(&self, path: &str, caption: &str) -> bool {
        self.note(json!(["file", path.rsplit('/').next(), caption]));
        true
    }

    fn can_edit(&self) -> bool {
        true
    }

    fn post(&self, text: &str, _: bool, buttons: &Buttons) -> Option<i64> {
        self.note(json!(["post", text, buttons]));
        self.posted.set(self.posted.get() + 1);
        Some(999 + self.posted.get())
    }

    fn edit(&self, id: i64, text: &str, buttons: &Buttons) -> Edited {
        if let Some(end) = self.ends.get() {
            return end;
        }
        self.note(json!(["edit", text, buttons]));
        if (1000..1000 + self.posted.get()).contains(&id) {
            Edited::Done
        } else {
            Edited::Gone
        }
    }

    fn pin(&self, id: i64) -> bool {
        self.note(json!(["pin", id]));
        true
    }
}

/// The home directory of one scenario, removed at the end.
struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn load(conn: &Connection, db: &Map<String, Value>) {
    conn.pragma_update(None, "foreign_keys", false).unwrap(); // the tables come in the order of their names
    for (table, rows) in db {
        for row in rows.as_array().unwrap() {
            let row = row.as_object().unwrap();
            let columns: Vec<&str> = row.keys().map(String::as_str).collect();
            let marks = vec!["?"; row.len()].join(", ");
            let values = row.values().map(|v| match v {
                Value::Null => Sql::Null,
                Value::Number(n) => Sql::Integer(n.as_i64().unwrap()),
                Value::String(s) if s == "@host" => control::hostname().into(),
                Value::String(s) => s.clone().into(),
                v => v.to_string().into(),
            });
            let sql = format!("INSERT INTO {table} ({}) VALUES ({marks})", columns.join(", "));
            conn.execute(&sql, params_from_iter(values)).unwrap();
        }
    }
    conn.pragma_update(None, "foreign_keys", true).unwrap();
}

const TABLES: [(&str, &str); 4] = [
    (
        "jobs",
        "SELECT id, state, protected, data_json, updated_at FROM jobs ORDER BY rowid",
    ),
    (
        "applications",
        "SELECT id, job_id, state, idempotency_key, data_json, created_at, updated_at FROM applications \
         ORDER BY rowid",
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

/// The rows of a table, JSON read.
fn rows(conn: &Connection, sql: &str) -> Vec<Value> {
    let mut q = conn.prepare(sql).unwrap();
    let n = q.column_count();
    let cell = |v: ValueRef| match v {
        ValueRef::Integer(i) => json!(i),
        ValueRef::Null => Value::Null,
        v => match v.as_str().unwrap() {
            s if s.starts_with('{') => serde_json::from_str(s).unwrap(),
            s => json!(s),
        },
    };
    q.query_map([], |r| {
        (0..n)
            .map(|i| Ok(cell(r.get_ref(i)?)))
            .collect::<rusqlite::Result<Value>>()
    })
    .unwrap()
    .map(|r| r.unwrap())
    .collect()
}

struct Env {
    conn: Connection,
    clock: FakeClock,
    cfg: Config,
    chat: Chat,
}

fn config(v: &Value, home: &Path) -> Config {
    let mut cfg = example();
    cfg.home = home.to_owned();
    cfg.settings.timezone = text(&v["timezone"]).to_owned();
    cfg.settings.label = serde_json::from_value(v["label"].clone()).unwrap();
    cfg.policy = serde_json::from_value(v["policy"].clone()).unwrap();
    cfg.filters = serde_json::from_value(v["filters"].clone()).unwrap();
    cfg
}

fn call(e: &Env, call: &Value) -> Result<Value> {
    let Env {
        conn,
        clock,
        cfg,
        chat,
    } = e;
    let int = |i: usize| call[i].as_i64().unwrap();
    let flag = |i: usize| call[i].as_bool().unwrap();
    let list = |i: usize| -> Vec<String> { serde_json::from_value(call[i].clone()).unwrap() };
    chat.sent.borrow_mut().clear();
    Ok(match text(&call[0]) {
        "todo" => {
            let queue = cards::todo_rows(conn, clock, cfg, flag(1))?;
            let ids: Vec<&str> = queue.iter().map(|j| j.id.as_str()).collect();
            let card = cards::todo_card(conn, clock, cfg, "было", Some(("go", 3)), flag(1))?;
            json!([ids, card])
        }
        "summary" => json!(cards::label_summary(conn, clock, cfg, &list(1))?),
        "dashboard" => json!(dashboard::build(conn, cfg, clock)?),
        "refresh" => {
            chat.ends.set(match call[1].as_str() {
                Some("gone") => Some(Edited::Gone),
                Some(_) => Some(Edited::Later),
                None => None,
            });
            let done = dashboard::refresh(conn, cfg, clock, chat)?;
            json!([done, *chat.sent.borrow()])
        }
        "status" => {
            let queue = Queue {
                conn,
                clock,
                cfg: &cfg.settings.queue,
            };
            let tz = &cfg.settings.timezone;
            let snapshot = status::gather(conn, clock, &queue, tz, Path::new("/no/such/file"))?;
            json!(status::render(&snapshot)?)
        }
        "pending" => limits::pending_rows(conn)?
            .iter()
            .map(|p| json!([p.rowid, p.id, p.state, p.company, p.title, p.url]))
            .collect(),
        "funnel" => json!(funnel::render(
            &funnel::funnel(conn)?,
            funnel::submit_unknown(conn)?
        )),
        "cap" => {
            let allows = |id: &String| limits::cap_allows(conn, clock, &cfg.policy, id);
            json!(list(1).iter().map(allows).collect::<Result<Vec<_>>>()?)
        }
        "applied_today" => {
            let sent = |p| limits::applied_today(conn, clock, cfg, p);
            json!([sent("hh")?, sent("greenhouse")?, sent("generic")?])
        }
        "host_paused" => json!(limits::host_paused(conn, clock, text(&call[1]))?),
        "refusal" => json!(limits::note_refusal(conn, clock, text(&call[1]))?),
        "advance" => {
            clock.advance(int(1));
            Value::Null
        }
        "job" => json!(cards::handle_job_action(
            conn,
            clock,
            cfg,
            text(&call[1]),
            int(2)
        )?),
        "undo" => json!(cards::undo_job_action(conn, clock, cfg, text(&call[1]), int(2))?),
        "app" => json!(cards::handle_app_action(conn, clock, text(&call[1]), int(2))?),
        "later" => json!(cards::todo_later(conn, clock, int(1))?),
        "restart" => json!(cards::todo_restart(conn, flag(1))?),
        "auto" => json!(cards::auto_approve(conn, clock, cfg, flag(1))?),
        "cards" => {
            let most = usize::try_from(int(3)).unwrap();
            let sent = cards::send_cards(conn, chat, &list(1), int(2), most)?;
            json!([sent, *chat.sent.borrow()])
        }
        "regate" => {
            let r = funnel::regate(conn, clock, cfg, flag(1))?;
            json!([r.checked, r.skipped, r.reasons])
        }
        "rate" => json!(cards::record_rating(conn, clock, int(1), text(&call[2]))?),
        "rating" => json!(cards::next_rating_card(conn, call[1].as_f64().unwrap())?),
        "app_card" => {
            let sent = cards::send_application_card(conn, chat, text(&call[1]))?;
            json!([sent, *chat.sent.borrow()])
        }
        other => panic!("unknown call {other}"),
    })
}

/// Plays a scenario and returns what differs from Python.
fn play(name: &str, scenario: &Value) -> Vec<String> {
    let home = std::env::temp_dir().join(format!("jobpipe-cards-{}-{name}", std::process::id()));
    std::fs::create_dir_all(home.join("config")).unwrap();
    let home = Home(home);
    let at = home.0.to_str().unwrap().replace('\\', "/");
    let s: Value = serde_json::from_str(&scenario.to_string().replace("@home", &at)).unwrap();
    // JSON is YAML too
    let list = json!({"companies": s["cfg"]["protected"]}).to_string();
    std::fs::write(home.0.join("config/protected.yaml"), list).unwrap();
    for (file, body) in s["files"].as_object().into_iter().flatten() {
        std::fs::write(home.0.join(file), text(body)).unwrap();
    }
    let env = Env {
        conn: memory_db(),
        clock: FakeClock::new(NOW),
        cfg: config(&s["cfg"], &home.0),
        chat: Chat::default(),
    };
    load(&env.conn, s["db"].as_object().unwrap());
    let before = TABLES.map(|(_, sql)| rows(&env.conn, sql));
    let mut wrong = Vec::new();
    let mut compare = |what: String, got: &Value, want: &Value| {
        if got != want {
            wrong.push(format!("{name}: {what}\n  rust   {got}\n  python {want}"));
        }
    };
    for (i, one) in s["calls"].as_array().unwrap().iter().enumerate() {
        let got = call(&env, one).unwrap_or_else(|e| match e {
            Error::InvalidTransition { .. } => json!({"error": "InvalidTransition"}),
            Error::StaleState { .. } => json!({"error": "StaleState"}),
            e => json!({"error": e.to_string()}),
        });
        compare(format!("call {i} {one}"), &got, &s["answers"][i]);
    }
    for ((table, sql), before) in TABLES.iter().zip(&before) {
        let changed = rows(&env.conn, sql).into_iter().filter(|r| !before.contains(r));
        compare(format!("table {table}"), &changed.collect(), &s["left"][*table]);
    }
    let file: Value = read(&home.0.join("config"), "protected.yaml").unwrap();
    // Python leaves the default reason out
    let named = |list: &Value| -> Value {
        let mut list = list.clone();
        for e in list.as_array_mut().unwrap() {
            let e = e.as_object_mut().unwrap();
            e.entry("reason").or_insert_with(|| json!("manual"));
        }
        list
    };
    let (got, want) = (named(&file["companies"]), named(&s["left"]["protected"]));
    compare("protected.yaml".into(), &got, &want);
    wrong
}

#[test]
fn taps_and_texts_are_the_same_on_the_same_database() {
    let mut wrong = Vec::new();
    for part in ["scenarios", "app_cards"] {
        for (i, s) in golden(part).iter().enumerate() {
            wrong.extend(play(&format!("{part}-{i}"), s));
        }
    }
    report(&wrong);
}
