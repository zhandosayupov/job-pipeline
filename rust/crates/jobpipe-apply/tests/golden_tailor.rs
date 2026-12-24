//! The CV tailoring behaves as in the Python code (`tools/rust_golden_tailor.py`), but for one thing: a letter the truth
//! gate refused is not written to `letter.txt`.
//! `JOBPIPE_GOLDEN=/path/big.json cargo test --test golden_tailor` checks a larger file.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::Path;

use jobpipe_apply::kb::{Fact, Kb, Profile, Role};
use jobpipe_apply::tailor::{TailorPlan, clean_plan, cv_diff, fallback_plan, run};
use jobpipe_core::clock::FakeClock;
use jobpipe_core::config::{LlmConfig, Secrets, example};
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::http::{Request, Response, Transport};
use jobpipe_core::notifier::Recording;
use jobpipe_services::llm::{Router, parse};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const NOW: &str = "2026-12-23T06:00:00Z"; // the tool's NOW
const PLAN: [&str; 5] = ["job", "headline", "skills", "roles", "facts"];
const LETTER: [&str; 5] = ["job", "language", "matches", "gaps", "facts"];
const LLM: &str = "
breaker_threshold: 1000
providers: {p: {base_url: 'https://llm.example.com', key_env: K, model: m}}
tasks: {tailor: {chain: [p]}, cover_letter: {chain: [p]}}
";

fn golden(key: &str) -> Vec<Value> {
    let raw = match std::env::var("JOBPIPE_GOLDEN") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("../../../../tests/fixtures/rust_golden_tailor.json").to_owned(),
    };
    let mut all: Value = serde_json::from_str(&raw).unwrap();
    match all[key].take() {
        Value::Array(rows) if !rows.is_empty() => rows,
        _ => panic!("no cases under {key}"),
    }
}

/// Both from a little before the place where they part.
fn parted(got: &Value, want: &Value) -> String {
    let (got, want) = (got.to_string(), want.to_string());
    let same = got.chars().zip(want.chars()).take_while(|(a, b)| a == b).count();
    let from = |s: &str| {
        s.chars()
            .skip(same.saturating_sub(80))
            .take(300)
            .collect::<String>()
    };
    format!("\n  rust   {}\n  python {}", from(&got), from(&want))
}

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
            wrong.push(format!("{:.600}{}", json!(input).to_string(), parted(&got, want)));
        }
    }
    report(&wrong);
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}

/// From the text, not a parsed value: the skill groups are in the owner's order.
fn kb(v: &Value) -> Kb {
    #[derive(Deserialize)]
    struct File {
        profile: Profile,
        roles: Vec<Role>,
        facts: Vec<Fact>,
    }
    let f: File = serde_json::from_str(text(v)).unwrap();
    Kb {
        profile: f.profile,
        roles: f.roles,
        facts: f.facts,
        answers: Vec::new(),
    }
}

#[test]
fn plans_are_the_same() {
    check("fallback", |r| {
        json!(fallback_plan(
            &kb(&r[0]),
            text(&r[1]),
            r[2].as_u64().unwrap() as usize
        ))
    });
    check("clean", |r| {
        let plan: TailorPlan = parse(&r[1].to_string()).unwrap();
        json!(clean_plan(&kb(&r[0]), plan, text(&r[2])))
    });
}

#[test]
fn the_diff_is_that_of_difflib() {
    check("diff", |r| {
        let kb = Kb {
            facts: serde_json::from_value(r[0].clone()).unwrap(),
            profile: serde_json::from_value(json!({"name": "x"})).unwrap(),
            roles: Vec::new(),
            answers: Vec::new(),
        };
        let chosen: Vec<&str> = r[1].as_array().unwrap().iter().map(text).collect();
        json!(cv_diff(&kb, &chosen))
    });
}

/// Gives the replies in turn; null: HTTP 400. Keeps what was asked.
struct Script {
    replies: RefCell<VecDeque<Value>>,
    seen: RefCell<Vec<String>>,
}

impl Transport for Script {
    fn send(&self, r: &Request) -> Result<Response, String> {
        let asked = &r.body.unwrap()["messages"][0]["content"];
        self.seen.borrow_mut().push(text(asked).to_owned());
        let reply = self.replies.borrow_mut().pop_front().ok_or("no more replies")?;
        let (status, body) = if reply.is_null() {
            (400, json!({"error": {"message": "down"}}))
        } else {
            (
                200,
                json!({"choices": [{"message": {"content": reply.to_string()}}]}),
            )
        };
        Ok(Response {
            status,
            content_type: "application/json".into(),
            location: None,
            retry_after: None,
            body: Box::new(std::io::Cursor::new(body.to_string())),
        })
    }
}

fn rows(conn: &Connection, sql: &str) -> Value {
    let mut q = conn.prepare(sql).unwrap();
    let names: Vec<String> = q.column_names().map(str::to_owned).collect();
    let row = |r: &rusqlite::Row| {
        let mut out = Map::new();
        for (i, name) in names.iter().enumerate() {
            let v = match r.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Text(t) if name.ends_with("_json") => serde_json::from_slice(t).unwrap(),
                ValueRef::Text(t) => json!(std::str::from_utf8(t).unwrap()),
                other => panic!("{other:?}"),
            };
            out.insert(name.clone(), v);
        }
        Ok(Value::Object(out))
    };
    q.query_map([], row).unwrap().map(Result::unwrap).collect()
}

fn files(root: &Path, dir: &Path, out: &mut Map<String, Value>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files(root, &path, out);
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let hex = |b: &[u8]| {
            Sha256::digest(b)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let tex = path.extension().is_some_and(|e| e == "tex");
        let content = if tex {
            hex(&bytes)
        } else {
            String::from_utf8(bytes).unwrap()
        };
        let name = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
        out.insert(name, content.into());
    }
}

/// Python's answers in the form of those here: the JSON columns parsed, the calls as the prompts of this test, and the
/// refused letters gone.
fn python(case: &Value) -> Value {
    let mut want = case.clone();
    for table in want["left"].as_object_mut().unwrap().values_mut() {
        for row in table.as_array_mut().unwrap() {
            if let Some(raw) = row["data_json"].as_str() {
                row["data_json"] = serde_json::from_str(raw).unwrap();
            }
        }
    }
    let mut refused = Vec::new();
    for r in want["results"].as_array_mut().unwrap() {
        if r[1] == false {
            refused.extend(r[4].as_object_mut().unwrap().remove("letter"));
        }
    }
    for path in &refused {
        let name = text(path).strip_prefix("@home/").unwrap().to_owned();
        assert!(want["files"].as_object_mut().unwrap().remove(&name).is_some());
    }
    for app in want["left"]["applications"].as_array_mut().unwrap() {
        if let Some(made) = app["data_json"]
            .get_mut("artifacts")
            .and_then(Value::as_object_mut)
        {
            made.retain(|_, path| !refused.contains(path));
        }
    }
    for call in want["calls"].as_array_mut().unwrap() {
        let names = if call[0] == "tailor" { PLAN } else { LETTER };
        let vars: Vec<&str> = names.iter().map(|n| text(&call[1][n])).collect();
        *call = json!(format!("{}|{}|", text(&call[0]), vars.join("|")));
    }
    for buttons in want["buttons"].as_array_mut().unwrap() {
        if buttons.is_null() {
            *buttons = json!([]);
        }
    }
    want
}

#[test]
fn whole_runs_are_the_same() {
    let mut wrong = Vec::new();
    for (i, case) in golden("runs").iter().enumerate() {
        let mut cfg = example();
        let home = std::env::temp_dir().join(format!("jobpipe-tailor-{i}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for (task, names) in [("tailor", PLAN), ("cover_letter", LETTER)] {
            let dir = home.join("prompts").join(task);
            std::fs::create_dir_all(&dir).unwrap();
            let vars = names.map(|n| format!("{{{{{n}}}}}")).join("|");
            std::fs::write(dir.join("v1.md"), format!("## user\n{task}|{vars}|")).unwrap();
        }
        cfg.home = home.clone();
        cfg.db_path = home.join("data").join("t.db");
        cfg.prompts_dir = home.join("prompts");
        cfg.policy = serde_json::from_value(case["policy"].clone()).unwrap();
        cfg.settings.tailor.llm_plan = case["llm_plan"] == true;
        cfg.llm = serde_yaml_ng::from_str::<LlmConfig>(LLM).unwrap();
        cfg.secrets = Secrets::new([("K".to_owned(), "k".to_owned())].into());

        let (conn, log, clock) = (memory_db(), memory_db(), FakeClock::new(NOW));
        for (n, j) in case["jobs"].as_array().unwrap().iter().enumerate() {
            let col = |name: &str| j[name].as_str();
            conn.execute(
                "INSERT INTO jobs(id, state, company, title, location, url, source, kind, data_json, created_at, \
                 updated_at) VALUES (?, ?, ?, ?, ?, ?, 'greenhouse', 'ats', ?, '', '')",
                params![
                    col("id"),
                    col("state"),
                    col("company"),
                    col("title"),
                    col("location"),
                    col("url"),
                    j["data"].to_string()
                ],
            )
            .unwrap();
            let Some(state) = col("app") else { continue };
            let mut data = j["app_data"].clone();
            if state == "blocked" {
                data["blocked"] = json!(["tech: Rust"]);
            }
            let id = text(&j["id"]);
            conn.execute(
                "INSERT INTO applications(id, job_id, state, idempotency_key, data_json, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![
                    format!("app:{id}"),
                    id,
                    if state == "blocked" { "draft" } else { state },
                    id,
                    data.to_string(),
                    format!("2026-12-0{}", n + 1),
                    "2026-12-23T06:00:00.000Z"
                ],
            )
            .unwrap();
        }
        let web = Script {
            replies: RefCell::new(case["replies"].as_array().unwrap().iter().cloned().collect()),
            seen: RefCell::default(),
        };
        let mut router = Router::new(&cfg, &log, &clock, &web); // its own rows are not compared
        router.sleep = |_| ();
        let chat = Recording::default();
        let limit = case["limit"].as_u64().unwrap() as usize;
        let done = run(&conn, &clock, &cfg, &kb(&case["kb"]), &router, &chat, limit).unwrap();
        let mut made = Map::new();
        files(&home, &home.join("data"), &mut made);
        let results: Vec<Value> = done
            .iter()
            .map(|r| json!([r.app_id, r.ok, r.blocked, r.notes, r.artifacts, r.llm_unavailable]))
            .collect();
        let got = json!({
            "results": results,
            "calls": *web.seen.borrow(),
            "messages": *chat.messages.borrow(),
            "buttons": *chat.buttons.borrow(),
            "sent": *chat.files.borrow(),
            "files": made,
            "left": {
                "applications": rows(&conn, "SELECT id, state, data_json FROM applications ORDER BY id"),
                "events": rows(&conn, "SELECT ts, entity, entity_id, kind, actor, from_state, to_state, data_json \
                                       FROM events ORDER BY id"),
            },
        });
        std::fs::remove_dir_all(&home).unwrap();
        let got: Value =
            serde_json::from_str(&got.to_string().replace(home.to_str().unwrap(), "@home")).unwrap();
        let want = python(case);
        for (part, got) in got.as_object().unwrap() {
            if *got != want[part] {
                wrong.push(format!("run {i}: {part}{}", parted(got, &want[part])));
            }
        }
    }
    report(&wrong);
}
