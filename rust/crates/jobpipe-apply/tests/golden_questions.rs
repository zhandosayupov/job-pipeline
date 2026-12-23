//! The form questions behave as in the Python code (`tools/rust_golden_questions.py`).
//! `JOBPIPE_GOLDEN=/path/big.json cargo test --test golden_questions` checks a larger file.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::path::{Path, PathBuf};

use jobpipe_apply::kb;
use jobpipe_apply::questions as q;
use jobpipe_core::Result;
use jobpipe_core::clock::{Clock, FakeClock, parse_iso};
use jobpipe_core::config::{Config, Policy, QueueCfg, Secrets, example};
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::http::FakeTransport;
use jobpipe_core::queue::Queue;
use jobpipe_services::llm::{LlmError, Router};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

const NOW: &str = "2026-12-23T06:00:00Z"; // the tool's NOW
const KB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../config.example/kb");
const BATCH: [&str; 3] = ["saved", "facts", "questions"];
const ONE: [&str; 4] = ["question", "company", "language", "facts"];

fn golden(key: &str) -> Vec<Value> {
    let raw = match std::env::var("JOBPIPE_GOLDEN") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("../../../../tests/fixtures/rust_golden_questions.json").to_owned(),
    };
    let mut all: Value = serde_json::from_str(&raw).unwrap();
    match all[key].take() {
        Value::Array(rows) if !rows.is_empty() => rows,
        _ => panic!("no cases under {key}"),
    }
}

fn report(wrong: &[String]) {
    let first = wrong[..wrong.len().min(5)].join("\n");
    assert!(wrong.is_empty(), "{} differences:\n{first}", wrong.len());
}

/// Both texts from a little before the place where they part.
fn parted(got: &Value, want: &Value) -> String {
    let (got, want) = (got.to_string(), want.to_string());
    let same = got.chars().zip(want.chars()).take_while(|(a, b)| a == b).count();
    let from = |s: &str| {
        s.chars()
            .skip(same.saturating_sub(60))
            .take(260)
            .collect::<String>()
    };
    format!("\n  rust   {}\n  python {}", from(&got), from(&want))
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}

/// A JOBPIPE_HOME with the example's facts and these answers; it is removed at the end.
struct Home(Config);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0.home);
    }
}

fn home(name: &str, answers: Option<&str>) -> Home {
    let mut cfg = example();
    cfg.home = std::env::temp_dir().join(format!("jobpipe-questions-{name}-{}", std::process::id()));
    cfg.policy = Policy::default();
    cfg.settings.queue = QueueCfg::default();
    let _ = std::fs::remove_dir_all(&cfg.home);
    std::fs::create_dir_all(cfg.home.join("kb")).unwrap();
    for file in ["facts.yaml", "profile.yaml"] {
        std::fs::copy(Path::new(KB).join(file), cfg.home.join("kb").join(file)).unwrap();
    }
    if let Some(answers) = answers {
        std::fs::write(answers_file(&cfg), answers).unwrap();
    }
    // the prompts here hold their variables and nothing else
    for (task, names) in [("form_answer_batch", &BATCH[..]), ("form_answer", &ONE)] {
        let dir = cfg.home.join("prompts").join(task);
        std::fs::create_dir_all(&dir).unwrap();
        let vars: Vec<String> = names.iter().map(|n| format!("{{{{{n}}}}}")).collect();
        std::fs::write(dir.join("v1.md"), format!("## user\n|{}|", vars.join("|"))).unwrap();
    }
    cfg.prompts_dir = cfg.home.join("prompts");
    cfg.secrets = Secrets::new([("GEMINI_API_KEY".to_owned(), "k".to_owned())].into());
    cfg.llm.personal_on_training_providers = true;
    Home(cfg)
}

fn answers_file(cfg: &Config) -> PathBuf {
    cfg.home.join("kb").join("answers.yaml")
}

fn read(cfg: &Config) -> Option<String> {
    std::fs::read_to_string(answers_file(cfg)).ok()
}

#[test]
fn patterns_are_the_same() {
    let mut wrong = Vec::new();
    for row in golden("patterns") {
        let got = q::pattern_for(text(&row[0]), row[1].as_str());
        if got != text(&row[2]) {
            wrong.push(format!("{row}\n  rust {got}"));
        }
        // the owner's file is read by both: the pattern has to compile here too
        if jobpipe_core::pystr::PyRegex::new(&got, true).is_err() {
            wrong.push(format!("{got} does not compile"));
        }
    }
    for row in golden("work") {
        if q::is_work_item(text(&row[0])) != row[1] {
            wrong.push(row.to_string());
        }
    }
    report(&wrong);
}

/// Python leaves these plain, and serde_yaml would read them as numbers.
fn differs_on_purpose(answer: &str) -> bool {
    !matches!(
        serde_yaml_ng::from_str(answer),
        Ok(serde_yaml_ng::Value::String(_))
    )
}

#[test]
fn the_owners_file_is_the_same() {
    let mut wrong = Vec::new();
    for (i, row) in golden("files").iter().enumerate() {
        let home = home(&format!("file{i}"), row[0].as_str());
        let cfg = &home.0;
        let want = &row[3];
        let mut texts = Vec::new();
        let same = |got: Option<String>, want: &Value, odd: &[&str]| {
            // the quotes of ours are taken off before the comparison
            let plain = |mut s: String| {
                for a in odd {
                    s = s.replace(&format!("answer: '{a}'\n"), &format!("answer: {a}\n"));
                }
                s
            };
            got.map(plain) == want.as_str().map(|w| plain(w.to_owned()))
        };
        let mut odd: Vec<&str> = Vec::new();
        for (item, want) in row[1]
            .as_array()
            .unwrap()
            .iter()
            .zip(want["texts"].as_array().unwrap())
        {
            let saved = q::save_answer(cfg, text(&item[0]), text(&item[1]), text(&item[2]));
            if saved.is_ok() && differs_on_purpose(text(&item[2])) {
                odd.push(text(&item[2]));
            }
            let (want, failed) = if want.is_array() {
                (&want[1], true)
            } else {
                (want, false)
            };
            if saved.is_err() != failed || !same(read(cfg), want, &odd) {
                let parted = parted(&json!(read(cfg)), want);
                texts.push(format!("{item} {saved:?}{parted}"));
            }
        }
        let held = kb::load(&cfg.home.join("kb")).map_or(json!("error"), |kb| {
            kb.answers
                .iter()
                .map(|a| json!([a.question_patterns, a.answer]))
                .collect()
        });
        if held != want["held"] {
            texts.push(format!("holds{}", parted(&held, &want["held"])));
        }
        let dropped = q::remove_answer(cfg, text(&row[2])).map_or(json!("error"), Value::Bool);
        // the last answer gone, Python cannot load the empty `answers:` it leaves; here it is an empty list
        let emptied = dropped == true && want["left"].as_str().is_some_and(|t| t.ends_with("answers:\n"));
        if (dropped != want["removed"] && !emptied) || !same(read(cfg), &want["left"], &odd) {
            let parted = parted(&json!(read(cfg)), &want["left"]);
            texts.push(format!("drop {}: {dropped}{parted}", row[2]));
        }
        wrong.extend(texts.into_iter().map(|t| format!("file {i}: {t}")));
    }
    report(&wrong);
}

fn rows(conn: &Connection, sql: &str) -> Value {
    let mut q = conn.prepare(sql).unwrap();
    let names: Vec<String> = q.column_names().map(str::to_owned).collect();
    let row = |r: &rusqlite::Row| {
        let cell = |(i, name): (usize, &String)| {
            let v = match r.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Text(t) => json!(std::str::from_utf8(t).unwrap()),
                other => panic!("{other:?}"),
            };
            Ok((name.clone(), v))
        };
        names
            .iter()
            .enumerate()
            .map(cell)
            .collect::<rusqlite::Result<Map<_, _>>>()
    };
    let all = q.query_map([], row).unwrap();
    all.map(|r| Value::Object(r.unwrap())).collect()
}

/// The JSON columns compare as parsed.
fn parsed(mut left: Value) -> Value {
    for table in left.as_object_mut().unwrap().values_mut() {
        for row in table.as_array_mut().unwrap() {
            for (name, cell) in row.as_object_mut().unwrap() {
                if let (true, Some(raw)) = (name.ends_with("_json"), cell.as_str()) {
                    *cell = serde_json::from_str(raw).unwrap();
                }
            }
        }
    }
    left
}

struct World<'a> {
    conn: &'a Connection,
    clock: &'a FakeClock,
    cfg: &'a Config,
}

impl World<'_> {
    /// Runs `f` with an LLM that gives this reply, or without a key when it is null. Returns its answer and the
    /// variables of every call, joined.
    fn ask<T>(&self, reply: &Value, f: impl FnOnce(&Router) -> T) -> (T, Vec<String>) {
        let body = json!({"choices": [{"message": {"content": reply.to_string()}}]}).to_string();
        let web = FakeTransport::default().on("", 200, "application/json", body.as_bytes());
        let no_key = Secrets::default();
        let log = memory_db(); // the router's own rows are not compared, nor do its limits stop a call
        let mut router = Router::new(self.cfg, &log, self.clock, &web);
        if reply.is_null() {
            router.secrets = &no_key;
        }
        let out = f(&router);
        let content = |sent: &String| {
            let body: Value = serde_json::from_str(sent).unwrap();
            let message = body["messages"].as_array().unwrap().last().unwrap();
            text(&message["content"]).to_owned()
        };
        let seen = web.seen.borrow().iter().map(content).collect();
        (out, seen)
    }

    fn call(&self, op: &Value) -> Result<Value> {
        let World { conn, clock, cfg } = *self;
        let id = || op[1].as_i64().unwrap();
        let kb = kb::load(&cfg.home.join("kb"))?;
        Ok(match text(&op[0]) {
            "record" => {
                let fields = op[3].as_array().unwrap();
                json!(q::record(conn, clock, text(&op[1]), op[2].as_str(), fields)?)
            }
            "sweep" => json!(q::sweep(conn, clock, cfg, &kb)?),
            "auto" => {
                let (out, seen) = self.ask(&op[1], |r| {
                    q::auto_answer(conn, clock, cfg, Some(r), &kb, q::AUTO_LIMIT)
                });
                json!([out?, seen])
            }
            name @ ("llm" | "llm_task") => {
                let (out, seen) = self.ask(&op[2], |r| {
                    if name == "llm" {
                        q::llm_answer(conn, clock, cfg, id(), r, &kb, false)
                    } else {
                        q::run_llm_task(conn, clock, cfg, id(), r, &kb)
                    }
                });
                match out {
                    Ok(note) => json!([note, seen]),
                    Err(LlmError::Other(e)) => return Err(e),
                    Err(_) => json!(["unavailable", seen]),
                }
            }
            "card" => json!(q::next_card(conn, clock, cfg, text(&op[1]))?),
            "answer" => json!(q::answer(conn, clock, cfg, id(), text(&op[2]), op[3] == true)?),
            "answer_selection" => json!(q::answer_selection(conn, clock, cfg, id())?),
            "undo" => json!(q::undo(conn, clock, cfg, id())?),
            "toggle" => json!(q::toggle(conn, clock, id(), op[2].as_i64().unwrap())?),
            "later" => json!(q::later(conn, clock, id())?),
            "skip" => json!(q::skip(conn, clock, id())?),
            "ask_text" => json!(q::ask_text(conn, clock, id())?),
            "awaiting_text" => json!(q::awaiting_text(conn)?),
            "untried" => json!(q::untried(conn)?),
            "nudge_due" => json!(q::nudge_due(conn, clock)?),
            "open" => json!([q::open_ids(conn, None)?, q::open_ids(conn, Some(clock))?]),
            "queue_llm" => {
                let queue = Queue {
                    conn,
                    clock,
                    cfg: &cfg.settings.queue,
                };
                q::queue_llm_task(conn, &queue, id())?;
                json!(q::queue_llm(conn, clock, id())?)
            }
            other => panic!("{other}"),
        })
    }
}

/// The variables Python gave, in the form of the prompts here.
fn python_prompts(op: &Value, answer: &Value) -> Value {
    let mut answer = answer.clone();
    if matches!(text(&op[0]), "auto" | "llm" | "llm_task")
        && op.as_array().unwrap().last() == Some(&Value::Null)
    {
        answer[1] = json!([]); // no key: nothing was sent
    }
    if let Some(seen) = answer.get_mut(1).and_then(Value::as_array_mut) {
        for call in seen.iter_mut().filter(|c| c[1].is_object()) {
            let names = if call[0] == "form_answer" {
                &ONE[..]
            } else {
                &BATCH
            };
            let vars: Vec<&str> = names.iter().map(|n| text(&call[1][n])).collect();
            *call = json!(format!("|{}|", vars.join("|")));
        }
    }
    answer
}

#[test]
fn whole_stories_end_the_same() {
    let mut wrong = Vec::new();
    for (i, story) in golden("scenarios").iter().enumerate() {
        let home = home(&format!("story{i}"), story["answers"].as_str());
        let (conn, clock) = (memory_db(), FakeClock::new(NOW));
        for a in story["apps"].as_array().unwrap() {
            let id = text(&a["id"]);
            conn.execute(
                "INSERT INTO jobs(id, state, company, source, created_at, updated_at) VALUES (?, 'x', ?, ?, '', '')",
                params![format!("j{id}"), text(&a["company"]), text(&a["source"])],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO applications(id, job_id, state, idempotency_key, data_json, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, '', '')",
                params![id, format!("j{id}"), text(&a["state"]), id, story["data"].to_string()],
            )
            .unwrap();
        }
        let world = World {
            conn: &conn,
            clock: &clock,
            cfg: &home.0,
        };
        let before = wrong.len();
        for step in story["ops"].as_array().unwrap() {
            let at = parse_iso(text(&step[0])).unwrap();
            clock.advance(at.duration_since(clock.now()).as_secs());
            let got = world.call(&step[1]).unwrap_or(json!("error"));
            let want = python_prompts(&step[1], &step[2]);
            if got != want {
                wrong.push(format!(
                    "story {i}: {:.300}{}",
                    step[1].to_string(),
                    parted(&got, &want)
                ));
                break; // what follows depends on it
            }
        }
        if wrong.len() > before {
            continue;
        }
        let left = json!({
            "questions": rows(&conn, "SELECT * FROM questions ORDER BY id"),
            "applications": rows(&conn, "SELECT id, state, data_json FROM applications ORDER BY id"),
            "control": rows(&conn, "SELECT key, value FROM control ORDER BY key"),
            "tasks": rows(&conn, "SELECT type, payload_json, max_attempts, idempotency_key FROM tasks ORDER BY id"),
            "events": rows(&conn, "SELECT ts, entity, entity_id, kind, actor, from_state, to_state, data_json \
                                   FROM events ORDER BY id"),
        });
        let (left, want) = (parsed(left), parsed(story["left"].clone()));
        for (table, want) in want.as_object().unwrap() {
            if left[table] != *want {
                wrong.push(format!("story {i}: {table}{}", parted(&left[table], want)));
            }
        }
        if json!(read(&home.0)) != story["file"] {
            let parted = parted(&json!(read(&home.0)), &story["file"]);
            wrong.push(format!("story {i}: file{parted}"));
        }
    }
    report(&wrong);
}
