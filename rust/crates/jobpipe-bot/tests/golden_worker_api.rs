//! The same requests to the Rust server and to `api/worker.py` give the same answers, messages, tables and pictures
//! (`tools/rust_golden_worker_api.py`). `JOBPIPE_GOLDEN=/path/big.json cargo test --test golden_worker_api` checks a
//! larger file.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jobpipe_apply::apply::schedule;
use jobpipe_apply::pending::owner_decision;
use jobpipe_bot::http::{Router, Server, ServerCfg};
use jobpipe_bot::worker::{Mail, WorkerApi, moment};
use jobpipe_core::clock::{FakeClock, iso};
use jobpipe_core::config::{Config, Secrets, example};
use jobpipe_core::control::{SideEffects, set_flag};
use jobpipe_core::db::testing::migrate;
use jobpipe_core::notifier::{Buttons, Notifier};
use jobpipe_core::queue::Queue;
use jobpipe_core::{Error, Result, db};
use jobpipe_mail::imap::{Cursor, Fetched, ImapError, Mailbox};
use jobpipe_mail::inbox::Connect;
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{Connection, params_from_iter};
use serde_json::{Value, json};

const NOW: &str = "2026-11-26T06:00:00Z"; // the tool's NOW
const TOKEN: &str = "made-up-token";
const TABLES: [(&str, &str); 11] = [
    (
        "jobs",
        "SELECT id, state, source, company, title, url, location, country, posted_at, drop_rule, duplicate_of, \
         last_seen, updated_at FROM jobs ORDER BY rowid",
    ),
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
    (
        "workers",
        "SELECT id, last_seen, info_json FROM workers ORDER BY id",
    ),
    (
        "conversations",
        "SELECT id, application_id, channel, state, data_json, created_at, updated_at FROM conversations \
         ORDER BY rowid",
    ),
    (
        "messages",
        "SELECT id, conversation_id, channel, direction, ext_id, thread_key, from_addr, from_name, subject, ts, \
         category, body, data_json, created_at, processed_at FROM messages ORDER BY rowid",
    ),
    (
        "source_runs",
        "SELECT source, started_at, finished_at, status, fetched, new, kept, dropped, closed, error \
         FROM source_runs ORDER BY id",
    ),
];

/// What was sent and asked since the last call, and what is in the mailbox: null, "broken" or a list of mails.
#[derive(Default)]
struct World {
    sent: Mutex<Vec<Value>>,
    mails: Mutex<Value>,
}

struct Chat(Arc<World>);

impl Notifier for Chat {
    fn send_card(&self, text: &str, _: bool, buttons: &Buttons) -> bool {
        self.0.sent.lock().unwrap().push(json!(["send", text, buttons]));
        true
    }

    fn send_file(&self, path: &str, caption: &str) -> bool {
        let name = path.rsplit('/').next();
        self.0.sent.lock().unwrap().push(json!(["file", name, caption]));
        true
    }
}

struct Letters(Arc<World>);

impl Mailbox for Letters {
    fn fetch_new(
        &mut self,
        _: &str,
        _: Option<Cursor>,
        _: jiff::civil::Date,
        _: usize,
    ) -> std::result::Result<(Vec<Fetched>, Option<Cursor>), ImapError> {
        unreachable!("the API only searches")
    }

    fn recent_by_subject(
        &mut self,
        phrases: &[&str],
        since: jiff::civil::Date,
        limit: usize,
    ) -> std::result::Result<Vec<Vec<u8>>, ImapError> {
        let asked = json!(["asked", phrases, since.to_string(), limit]);
        self.0.sent.lock().unwrap().push(asked);
        let mails: Vec<String> = serde_json::from_value(self.0.mails.lock().unwrap().clone()).unwrap();
        Ok(mails.into_iter().map(String::into_bytes).collect())
    }

    fn append_draft(&mut self, _: &[u8]) -> std::result::Result<(), ImapError> {
        unreachable!("the API writes no drafts")
    }
}

fn mail(world: &Arc<World>) -> Arc<Mail> {
    let world = world.clone();
    Arc::new(move |_: &Config, _: Option<&_>| {
        let mails = world.mails.lock().unwrap().clone();
        let world = world.clone();
        let connect: Box<Connect<'static>> = Box::new(move || match world.mails.lock().unwrap().as_str() {
            Some(_) => Err(Error::Invalid("no connection".into())),
            None => Ok(Box::new(Letters(world.clone()))),
        });
        (!mails.is_null()).then_some(connect)
    })
}

struct Walk {
    conn: Connection,
    clock: Arc<FakeClock>,
    cfg: Arc<Config>,
    world: Arc<World>,
    server: Server,
    forms: Vec<Value>,
}

impl Walk {
    /// A form is written as its number.
    fn with_form(&self, mut v: Value, at: &str) -> Value {
        if let Some(i) = v.pointer(at).and_then(Value::as_u64) {
            *v.pointer_mut(at).unwrap() = self.forms[usize::try_from(i).unwrap()].clone();
        }
        v
    }

    fn request(&self, call: &Value) -> Value {
        let (mut body, mut kind) = (Vec::new(), "application/json");
        let given = &call[3];
        if let Some(parts) = given["form"].as_array() {
            kind = "multipart/form-data; boundary=x1y2";
            for part in parts {
                let name = part[0].as_str().unwrap();
                let (file, data) = if name == "json" {
                    let v = self.with_form(part[1].clone(), "/result/new_fields");
                    ("", v.to_string())
                } else {
                    ("; filename=\"shot.png\"", part[1].as_str().unwrap().to_owned())
                };
                write!(
                    body,
                    "--x1y2\r\nContent-Disposition: form-data; name=\"{name}\"{file}\r\n\r\n{data}\r\n"
                )
                .unwrap();
            }
            body.extend(b"--x1y2--\r\n");
        } else if let Some(raw) = given["raw"].as_str() {
            body.extend(raw.as_bytes());
        } else if !given.is_null() {
            let v = self.with_form(given["json"].clone(), "/fields");
            body.extend(v.to_string().as_bytes());
        }
        let (method, path) = (call[1].as_str().unwrap(), call[2].as_str().unwrap());
        let token = call[4].as_str().unwrap_or(TOKEN);
        let mut s = TcpStream::connect(self.server.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n\
             Content-Type: {kind}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        s.write_all(&[head.as_bytes(), &body].concat()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let raw = String::from_utf8(raw).unwrap();
        let (head, text) = raw.split_once("\r\n\r\n").unwrap();
        let status: u16 = head[9..12].parse().unwrap();
        if head.contains("application/json") {
            return json!([status, serde_json::from_str::<Value>(text).unwrap()]);
        }
        json!([status, text])
    }

    fn here(&self, call: &Value) -> Result<Value> {
        let (conn, clock) = (&self.conn, &*self.clock);
        let queue = Queue {
            conn,
            clock,
            cfg: &self.cfg.settings.queue,
        };
        let text = |i: usize| call[i].as_str().unwrap();
        let int = |i: usize| call[i].as_i64().unwrap();
        Ok(match text(0) {
            "http" => self.request(call),
            "advance" => {
                clock.advance(int(1));
                Value::Null
            }
            "schedule" => {
                let chat = Chat(self.world.clone());
                json!(schedule(conn, clock, &self.cfg, &queue, &chat, 20)?)
            }
            "flag" => json!(set_flag(conn, clock, text(1), text(2), "owner")?),
            "decide" => json!(owner_decision(conn, clock, &queue, text(1), int(2))?),
            "enqueue" => json!(queue.enqueue(text(1), &call[2], Some(text(3)), 0.0)?.0),
            "raise" => {
                let key = text(1);
                let effects = SideEffects {
                    conn,
                    clock,
                    run_id: None,
                };
                let planned = effects.plan(key, "hh_raise", &json!({"at": key}))?;
                let payload = json!({"platform": "hh", "key": key});
                json!([planned, queue.enqueue("hh.raise", &payload, Some(key), 0.0)?.0])
            }
            "mail" => {
                *self.world.mails.lock().unwrap() = call[1].clone();
                Value::Null
            }
            "kb" => {
                let (old, new) = if call[1] == true {
                    ("off", "kb")
                } else {
                    ("kb", "off")
                };
                let _ = std::fs::rename(self.cfg.home.join(old), self.cfg.home.join(new));
                Value::Null
            }
            other => panic!("unknown call {other}"),
        })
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

fn load(conn: &Connection, tables: &Value) {
    conn.pragma_update(None, "foreign_keys", false).unwrap(); // the tables come in the order of their names
    for (table, rows) in tables.as_object().unwrap() {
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
        let home = std::env::temp_dir().join(format!("jobpipe-worker-walk-{}-{name}", std::process::id()));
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

    /// (path, size) of every stored picture.
    fn pictures(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for dir in std::fs::read_dir(self.0.join("artifacts")).into_iter().flatten() {
            for file in std::fs::read_dir(dir.unwrap().path()).unwrap() {
                let file = file.unwrap();
                let path = file.path().strip_prefix(&self.0).unwrap().to_owned();
                out.push((path, file.metadata().unwrap().len()));
            }
        }
        out.sort();
        out.iter().map(|(p, n)| json!([p, n])).collect()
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
    cfg.db_path = home.0.join("t.db");
    cfg.settings = Default::default();
    cfg.settings.timezone = walk["cfg"]["timezone"].as_str().unwrap().to_owned();
    cfg.policy = serde_json::from_value(walk["cfg"]["policy"].clone()).unwrap();
    cfg.filters = Default::default();
    cfg.protected = Default::default();
    cfg.sources = Default::default();
    cfg.secrets = Secrets::new([("WORKER_TOKEN".to_owned(), TOKEN.to_owned())].into());
    let cfg = Arc::new(cfg);
    migrate(&Connection::open(&cfg.db_path).unwrap()).unwrap();
    let conn = db::open(&cfg.db_path).unwrap();
    load(&conn, &walk["db"]);
    let (world, clock) = (Arc::new(World::default()), Arc::new(FakeClock::new(NOW)));
    let api = WorkerApi::new(
        cfg.clone(),
        clock.clone(),
        Arc::new(Chat(world.clone())),
        Some(mail(&world)),
    );
    let router = Arc::new(api).routes(Router::default());
    let few = ServerCfg {
        threads: 2,
        ..ServerCfg::default()
    };
    let w = Walk {
        conn,
        clock,
        cfg,
        world,
        server: Server::start(("127.0.0.1", 0), few, router).unwrap(),
        forms: forms.to_vec(),
    };
    let wrong = w.differs(name, &walk, &home);
    w.server.stop(Duration::from_secs(5));
    wrong
}

impl Walk {
    fn differs(&self, name: usize, walk: &Value, home: &Home) -> Option<String> {
        let calls = walk["calls"].as_array().unwrap();
        for (i, call) in calls.iter().enumerate() {
            self.clock.advance(1);
            let got = self.here(call).unwrap_or_else(|e| match e {
                Error::InvalidTransition(_) => json!({"error": "InvalidTransition"}),
                Error::StaleState(_) => json!({"error": "StaleState"}),
                Error::NotFound(_) => json!({"error": "NotFound"}),
                Error::Paused => json!({"error": "Paused"}),
                e => json!({"error": e.to_string()}),
            });
            let mut answer = vec![got];
            answer.append(&mut self.world.sent.lock().unwrap());
            let (got, want) = (Value::from(answer), &walk["answers"][i]);
            if got != *want {
                return Some(format!(
                    "walk {name}, call {i} {call}\n  rust   {got}\n  python {want}"
                ));
            }
        }
        let tables = TABLES.map(|(table, sql)| (table, rows(&self.conn, sql)));
        for (table, got) in tables.into_iter().chain([("files", home.pictures())]) {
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
}

fn golden() -> Value {
    let raw = match std::env::var("JOBPIPE_GOLDEN") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("../../../../tests/fixtures/rust_golden_worker_api.json").to_owned(),
    };
    serde_json::from_str(&raw).unwrap()
}

#[test]
fn a_walk_over_http_ends_where_python_ends_it() {
    let golden = golden();
    let list = |key: &str| golden[key].as_array().unwrap();
    assert!(!list("walks").is_empty());
    let walks: Vec<_> = list("walks").iter().enumerate().collect();
    let wrong: Vec<String> = std::thread::scope(|s| {
        let parts = walks.chunks(walks.len().div_ceil(4)).map(|part| {
            let forms = list("forms");
            s.spawn(move || {
                part.iter()
                    .filter_map(|(i, w)| go(*i, w, forms))
                    .collect::<Vec<_>>()
            })
        });
        let parts: Vec<_> = parts.collect();
        parts.into_iter().flat_map(|p| p.join().unwrap()).collect()
    });
    let first = wrong[..wrong.len().min(5)].join("\n");
    assert!(wrong.is_empty(), "{} walks differ:\n{first}", wrong.len());
}

#[test]
fn times_are_read_as_python_reads_them() {
    for case in golden()["moments"].as_array().unwrap() {
        let got = moment(case[0].as_str().unwrap()).map(iso);
        assert_eq!(json!(got), case[1], "{}", case[0]);
    }
}
