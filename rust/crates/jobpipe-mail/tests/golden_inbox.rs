//! The inbox does what the Python code does with the same mail, answers of the LLM and taps of the owner
//! (`tools/rust_golden_inbox.py`). `JOBPIPE_GOLDEN=/path/big.json cargo test --test golden_inbox` checks a larger file.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::civil::Date;
use jobpipe_apply::kb::{self, Kb};
use jobpipe_collect::collector::Collector;
use jobpipe_core::clock::{Clock, FakeClock, local};
use jobpipe_core::config::{Config, Secrets, example};
use jobpipe_core::control::{self, SideEffects};
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::http::{FakeTransport, Http, HttpCfg, Request, Response, Transport};
use jobpipe_core::notifier::{Buttons, Notifier};
use jobpipe_core::queue::Queue;
use jobpipe_core::{Error, Result};
use jobpipe_mail::calendar::BusyCalendar;
use jobpipe_mail::imap::{Cursor, Fetched, ImapError, Mailbox};
use jobpipe_mail::inbox::{self, Inbox, Outcome};
use jobpipe_mail::message::InMessage;
use jobpipe_mail::smtp::{Outbox, Outgoing, SendError};
use jobpipe_mail::{email_apply, reply};
use jobpipe_services::llm::Router;
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use serde_json::{Map, Value, json};
use sha1::{Digest, Sha1};

const NOW: &str = "2026-11-26T06:00:00Z"; // the tool's NOW
const BUSY: &str = include_str!("../../../../tests/fixtures/mail/busy.ics");

fn golden(key: &str) -> Vec<Value> {
    let raw = match std::env::var("JOBPIPE_GOLDEN") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("../../../../tests/fixtures/rust_golden_inbox.json").to_owned(),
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

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn example_kb() -> Kb {
    kb::load(&repo().join("config.example/kb")).unwrap()
}

#[test]
fn names_and_languages_are_read_alike() {
    check("names", |r| json!(reply::first_name(text(&r[0]))));
    check("langs", |r| json!(reply::lang_of(text(&r[0]))));
}

#[test]
fn a_question_gets_the_same_answer_or_placeholder() {
    let kb = example_kb();
    check("questions", |r| {
        let questions: Vec<String> = serde_json::from_value(r[0].clone()).unwrap();
        let policy = serde_json::from_value(r[1].clone()).unwrap();
        let a = reply::answers_for(&questions, &kb, &policy, r[2].as_str(), text(&r[3]));
        json!([a.fixed, a.holes, a.topics, a.keep])
    });
}

#[test]
fn a_draft_counts_as_unedited_alike() {
    check("clean", |r| json!(inbox::is_clean(text(&r[0]), text(&r[1]))));
}

// --- the world outside

#[derive(Default)]
struct Chat(RefCell<Vec<Value>>);

impl Notifier for Chat {
    fn send_card(&self, text: &str, silent: bool, buttons: &Buttons) -> bool {
        self.0.borrow_mut().push(json!([text, silent, buttons]));
        true
    }
}

/// Gives the LLM's answers of the step in turn and keeps the prompts.
struct Model {
    short: bool,
    answers: RefCell<VecDeque<Value>>,
    prompts: RefCell<Vec<Value>>,
}

impl Transport for Model {
    fn send(&self, r: &Request) -> std::result::Result<Response, String> {
        let messages = &r.body.unwrap()["messages"];
        let prompt = if self.short {
            let parts: Vec<String> = messages
                .as_array()
                .unwrap()
                .iter()
                .map(|m| format!("{}\0{}", text(&m["role"]), text(&m["content"])))
                .collect();
            let sha = Sha1::digest(parts.join("\0").as_bytes());
            json!(sha.iter().map(|b| format!("{b:02x}")).collect::<String>())
        } else {
            messages.clone()
        };
        self.prompts.borrow_mut().push(prompt);
        let Some(answer) = self.answers.borrow_mut().pop_front() else {
            return Err("Python did not ask this".into());
        };
        let status = u16::try_from(answer[0].as_u64().unwrap()).unwrap();
        let body = json!({"choices": [{"message": {"content": answer[1]}}]}).to_string();
        Ok(Response {
            status,
            content_type: "application/json".into(),
            location: None,
            retry_after: None,
            body: Box::new(std::io::Cursor::new(body.into_bytes())),
        })
    }
}

#[derive(Default)]
struct Gmail {
    inbox: RefCell<Vec<Fetched>>,
    sent: RefCell<Vec<Fetched>>,
    drafts: RefCell<Vec<Value>>,
    broken: Cell<bool>,
}

impl Mailbox for &Gmail {
    fn fetch_new(
        &mut self,
        folder: &str,
        cursor: Option<Cursor>,
        _: Date,
        limit: usize,
    ) -> std::result::Result<(Vec<Fetched>, Option<Cursor>), ImapError> {
        let mails = if folder == "sent" { &self.sent } else { &self.inbox };
        let last = cursor.map_or(0, |c| c.last_uid) as usize;
        let new: Vec<Fetched> = mails.borrow().iter().skip(last).take(limit).cloned().collect();
        let cursor = Cursor {
            uidvalidity: 1,
            last_uid: (last + new.len()) as u64,
        };
        Ok((new, Some(cursor)))
    }

    fn recent_by_subject(
        &mut self,
        _: &[&str],
        _: Date,
        _: usize,
    ) -> std::result::Result<Vec<Vec<u8>>, ImapError> {
        unreachable!("the inbox does not search")
    }

    fn append_draft(&mut self, raw: &[u8]) -> std::result::Result<(), ImapError> {
        if self.broken.get() {
            return Err(ImapError("connection reset".into()));
        }
        self.drafts.borrow_mut().push(json!(steady(raw)));
        Ok(())
    }
}

struct Smtp<'a>(&'a str, &'a RefCell<Vec<Value>>);

impl Outbox for Smtp<'_> {
    fn send(&mut self, mail: &Outgoing) -> std::result::Result<Vec<String>, SendError> {
        match self.0 {
            "Unknown" => Err(SendError::Unknown("broken".into())),
            "NotSent" => Err(SendError::NotSent("broken".into())),
            _ => {
                self.1.borrow_mut().push(json!([mail.to, steady(&mail.raw)]));
                Ok(Vec::new())
            }
        }
    }
}

/// Without the date and the random ids.
fn steady(raw: &[u8]) -> String {
    let raw: String = raw.iter().map(|b| *b as char).collect();
    let mut out = String::new();
    let mut skip = false;
    for line in raw.split_inclusive('\n') {
        skip = line.starts_with("Date:")
            || line.starts_with("Message-ID:")
            || skip && line.starts_with([' ', '\t']);
        if !skip {
            out += line;
        }
    }
    // ={15}\d{19}==
    let mut at = 0;
    while let Some(i) = out[at..].find("===============").map(|i| i + at) {
        let mark = out.get(i + 15..i + 36);
        if mark.is_some_and(|m| m.ends_with("==") && m[..19].bytes().all(|b| b.is_ascii_digit())) {
            out.replace_range(i..i + 36, "BOUNDARY");
        }
        at = i + 1;
    }
    out
}

/// The home directory of one scenario, removed at the end.
struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// --- the play

struct World<'a> {
    conn: &'a Connection,
    clock: &'a FakeClock,
    cfg: &'a Config,
    kb: Option<&'a Kb>,
    llm: Option<&'a Router<'a>>,
    chat: &'a Chat,
    gmail: &'a Gmail,
    calendar: &'a BusyCalendar<'a>,
    http: &'a Http<'a>,
    mails: &'a RefCell<Vec<Value>>,
}

fn counts(o: &Outcome) -> Value {
    json!({"fetched": o.fetched, "stored": o.stored, "skipped": o.skipped, "processed": o.processed,
           "categories": o.categories, "drafts": o.drafts, "postings": o.postings, "ghosted": o.ghosted,
           "reminders": o.reminders, "errors": o.errors})
}

impl World<'_> {
    fn conv(&self, rowid: i64) -> Result<Option<String>> {
        let sql = "SELECT id FROM conversations WHERE rowid = ?";
        Ok(self.conn.query_row(sql, [rowid], |r| r.get(0)).optional()?)
    }

    fn step(&self, step: &Value) -> Result<Value> {
        let &Self {
            conn,
            clock,
            cfg,
            kb,
            chat,
            gmail,
            ..
        } = self;
        let int = |i: usize| step[i].as_i64().unwrap();
        let today = local(clock.now(), &cfg.settings.timezone)?.date();
        let queue = Queue {
            conn,
            clock,
            cfg: &cfg.settings.queue,
        };
        let collector = Collector::new(conn, clock, cfg, self.http, chat, today)?;
        let ib = Inbox {
            conn,
            clock,
            cfg,
            kb,
            router: self.llm,
            notifier: chat,
            queue: &queue,
            calendar: self.calendar,
            collector: Some(&collector),
        };
        let connect = || Ok(Box::new(gmail) as Box<dyn Mailbox>);
        let missing = || Error::NotFound("the conversation".into());
        Ok(match text(&step[0]) {
            "mail" => {
                for mail in &step.as_array().unwrap()[1..] {
                    let to = if mail[0] == "sent" {
                        &gmail.sent
                    } else {
                        &gmail.inbox
                    };
                    to.borrow_mut().push(Fetched {
                        raw: text(&mail[1]).as_bytes().to_vec(),
                        thread: mail[2].as_str().map(str::to_owned),
                    });
                }
                counts(&ib.run(Some(&connect))?)
            }
            "run" => counts(&ib.run(None)?),
            "message" => {
                let said = |k: &str| step[1][k].as_str().unwrap_or("").to_owned();
                let mut m = InMessage {
                    channel: said("channel"),
                    ext_id: said("ext_id"),
                    ts: said("ts"),
                    from_addr: said("from_addr"),
                    from_name: said("from_name"),
                    text: said("text"),
                    thread_key: step[1]["thread_key"].as_str().map(str::to_owned),
                    outgoing: step[1]["direction"] == "out",
                    ..InMessage::default()
                };
                let owner = inbox::owner_addresses(cfg, kb);
                json!(inbox::store(conn, clock, cfg, &mut m, &owner, true)?)
            }
            "process" => counts(&ib.process(step[1].as_u64().unwrap() as usize)?),
            "whatsapp" => json!(inbox::whatsapp_inbound(conn, clock, cfg, &queue, text(&step[1]))?),
            "tap" => json!(inbox::message_decision(
                conn,
                clock,
                &queue,
                text(&step[1]),
                int(2),
                cfg
            )?),
            "buttons" => json!(inbox::card_buttons(
                conn,
                &self.conv(int(1))?.ok_or_else(missing)?
            )?),
            "fill" => {
                let pending = inbox::fill_pending(conn, clock)?;
                let (said, buttons) = inbox::fill_next(conn, clock, text(&step[1]))?;
                json!([pending, said, buttons])
            }
            "redraft" => {
                let id = self.conv(int(1))?.unwrap_or_else(|| "gone".into());
                json!(ib.redraft(&id)?)
            }
            "task" => {
                let id = self.conv(int(1))?.ok_or_else(missing)?;
                let sql = "SELECT json_extract(data_json, '$.draft.n') FROM conversations WHERE id = ?";
                let n: i64 = conn.query_row(sql, [&id], |r| r.get(0))?;
                gmail.broken.set(step[2] == true);
                let fx = SideEffects {
                    conn,
                    clock,
                    run_id: None,
                };
                let guard = || control::guard(conn);
                let key = format!("draft:{id}:{n}");
                inbox::put_draft(conn, clock, cfg, kb, chat, &fx, &connect, &guard, &id, &key)?;
                Value::Null
            }
            "send" => {
                let end = text(&step[2]);
                let connect = || match end {
                    "down" => Err(SendError::NotSent("offline".into())),
                    end => Ok(Box::new(Smtp(end, self.mails)) as Box<dyn Outbox>),
                };
                let fx = SideEffects {
                    conn,
                    clock,
                    run_id: None,
                };
                let guard = || control::guard(conn);
                let (kb, app, from) = (example_kb(), text(&step[1]), "alex@example.com");
                let sent = email_apply::send(conn, clock, Some(&kb), chat, &connect, &fx, app, from, &guard)?;
                json!(format!("{sent:?}").to_lowercase())
            }
            "advance" => {
                clock.advance(int(1));
                Value::Null
            }
            "pause" => {
                let on = if step[1] == true { "1" } else { "0" };
                control::set_flag(conn, clock, "paused", on, "owner")?;
                Value::Null
            }
            other => panic!("unknown step {other}"),
        })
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
                Value::String(s) => s.clone().into(),
                v => v.to_string().into(),
            });
            let sql = format!("INSERT INTO {table} ({}) VALUES ({marks})", columns.join(", "));
            conn.execute(&sql, params_from_iter(values)).unwrap();
        }
    }
    conn.pragma_update(None, "foreign_keys", true).unwrap();
}

/// The rows of a table with the columns of Python's rows, JSON read.
fn rows(conn: &Connection, table: &str, want: &Value) -> Value {
    let Some(first) = want.get(0).and_then(Value::as_object) else {
        let n: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        return json!(vec![Value::Null; n as usize]);
    };
    let names: Vec<&str> = first.keys().map(String::as_str).collect();
    let order = if ["control", "side_effects"].contains(&table) {
        "key"
    } else {
        "rowid"
    };
    let sql = format!("SELECT {} FROM {table} ORDER BY {order}", names.join(", "));
    let cell = |name: &str, v: ValueRef| match v {
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Null => Value::Null,
        v if name.ends_with("_json") => {
            let mut data: Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
            // the name of a task is quoted the other way
            if let Some(Value::String(e)) = data.get_mut("error") {
                *e = e.replace("no LLM task \"triage\"", "no LLM task 'triage'");
            }
            data
        }
        v => json!(v.as_str().unwrap()),
    };
    conn.prepare(&sql)
        .unwrap()
        .query_map([], |r| {
            names
                .iter()
                .enumerate()
                .map(|(i, name)| Ok(((*name).to_owned(), cell(name, r.get_ref(i)?))))
                .collect::<rusqlite::Result<Map<_, _>>>()
        })
        .unwrap()
        .map(|r| Value::Object(r.unwrap()))
        .collect()
}

fn config(c: &Value, home: &Path) -> Config {
    let mut cfg = example();
    let read = |v: &Value| serde_json::from_value(v.clone()).unwrap();
    cfg.home = home.to_owned();
    cfg.prompts_dir = repo().join("prompts");
    cfg.settings = serde_json::from_value(json!({"timezone": c["timezone"], "inbox": c["inbox"]})).unwrap();
    cfg.policy = serde_json::from_value(c["policy"].clone()).unwrap();
    let tasks = c["tasks"].as_array().unwrap().iter();
    let tasks: Map<_, _> = tasks
        .map(|t| (text(t).to_owned(), json!({"chain": ["p"]})))
        .collect();
    cfg.llm = read(&json!({
        "providers": {"p": {"base_url": "https://llm.example.com/v1", "key_env": "K", "models": [{"id": "m"}]}},
        "tasks": tasks, "retry_backoff_s": 0}));
    // the defaults of the models, not the example files
    cfg.filters = serde_json::from_value(json!({})).unwrap();
    cfg.protected = serde_json::from_value(json!({})).unwrap();
    let mut secrets = vec![("K", "k")];
    if c["calendar"].is_string() {
        secrets.push(("CALENDAR_ICS_URL", "https://cal.example/s.ics"));
    }
    let secrets = secrets.into_iter().map(|(k, v)| (k.to_owned(), v.to_owned()));
    cfg.secrets = Secrets::new(secrets.collect());
    cfg
}

/// Plays a scenario and returns what differs from Python. The first difference of a step ends it: the rest follows
/// from that.
fn play(name: &str, scenario: &Value, short: bool) -> Vec<String> {
    let home = Home(std::env::temp_dir().join(format!("jobpipe-inbox-{}-{name}", std::process::id())));
    std::fs::create_dir_all(home.0.join("kb")).unwrap();
    for file in std::fs::read_dir(repo().join("config.example/kb")).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), home.0.join("kb").join(file.file_name())).unwrap();
    }
    std::fs::write(home.0.join("cv.pdf"), b"%PDF-1.4 made up").unwrap();
    std::fs::write(
        home.0.join("letter.txt"),
        "I would like to join.\r\nС уважением\n",
    )
    .unwrap();
    let at = home.0.to_str().unwrap().replace('\\', "/");
    let s: Value = serde_json::from_str(&scenario.to_string().replace("@home", &at)).unwrap();

    let (conn, clock) = (memory_db(), FakeClock::new(NOW));
    let (cfg, kb) = (config(&s["cfg"], &home.0), example_kb());
    load(&conn, s["db"].as_object().unwrap());
    let model = Model {
        short,
        answers: RefCell::default(),
        prompts: RefCell::default(),
    };
    let router = Router {
        pii: kb.pii_values(),
        sleep: |_| {},
        ..Router::new(&cfg, &conn, &clock, &model)
    };
    let mut web = FakeTransport::default();
    if s["cfg"]["calendar"] == "busy" {
        web = web.on("cal.example", 200, "text/calendar", BUSY.as_bytes());
    }
    let none = FakeTransport::default();
    let http_cfg = HttpCfg {
        user_agent: "jobpipe".into(),
        min_interval: Duration::ZERO,
        host_intervals: Default::default(),
        timeout: Duration::from_secs(1),
        respect_robots: true,
        retries: 0,
    };
    let (calendar, http) = (BusyCalendar::new(&web), Http::with_sleep(&none, http_cfg, |_| {}));
    let (chat, gmail, mails) = (Chat::default(), Gmail::default(), RefCell::default());
    let world = World {
        conn: &conn,
        clock: &clock,
        cfg: &cfg,
        kb: (s["cfg"]["kb"] == true).then_some(&kb),
        llm: (s["cfg"]["llm"] == true).then_some(&router),
        chat: &chat,
        gmail: &gmail,
        calendar: &calendar,
        http: &http,
        mails: &mails,
    };
    let mut wrong = Vec::new();
    for (i, want) in s["steps"].as_array().unwrap().iter().enumerate() {
        *model.answers.borrow_mut() = want["llm"].as_array().cloned().unwrap_or_default().into();
        let answer = world
            .step(&want["step"])
            .unwrap_or_else(|e| json!({"error": true, "why": e.to_string()}));
        let failed = answer["error"] == true && want["answer"]["error"] == true;
        let mut same = |what: &str, got: Value, want: &Value| {
            let nothing = want.is_null() && got.as_array().is_some_and(Vec::is_empty);
            if got != *want && !nothing {
                wrong.push(format!(
                    "{name}: step {i} {what}\n  rust   {got}\n  python {want}"
                ));
            }
        };
        let left = model.answers.take();
        same("answers of the LLM not asked for", json!(left), &Value::Null);
        same("prompts", model.prompts.take().into(), &want["prompts"]);
        same("sent", chat.0.take().into(), &want["sent"]);
        same("drafts", gmail.drafts.take().into(), &want["drafts"]);
        same("mails", mails.take().into(), &want["mails"]);
        if !failed {
            same("answer", answer, &want["answer"]);
        }
        if !wrong.is_empty() {
            wrong[0] += &format!("\n  step   {}", want["step"]);
            break;
        }
    }
    let file = std::fs::read_to_string(home.0.join("kb/answers.yaml")).unwrap();
    let answers: Vec<&str> = file.lines().skip(17).collect();
    let mut left = s["left"].as_object().unwrap().clone();
    let mut same = |what: &str, got: Value, want: &Value| {
        let (Some(got), Some(want)) = (got.as_array(), want.as_array()) else {
            panic!("{what} is not a list")
        };
        if got.len() != want.len() {
            wrong.push(format!("{name}: {what}: {} rows, not {}", got.len(), want.len()));
        }
        for (g, w) in got.iter().zip(want).filter(|(g, w)| g != w).take(2) {
            wrong.push(format!("{name}: {what}\n  rust   {g}\n  python {w}"));
        }
    };
    same("answers.yaml", json!(answers), &left.remove("answers").unwrap());
    for (table, want) in &left {
        same(table, rows(&conn, table, want), want);
    }
    wrong
}

#[test]
fn the_same_mail_and_taps_leave_the_same_rows_messages_and_prompts() {
    let short = std::env::var_os("JOBPIPE_GOLDEN").is_none();
    let mut wrong = Vec::new();
    for (i, s) in golden("scenarios").iter().enumerate() {
        wrong.extend(play(&i.to_string(), s, short));
    }
    report(&wrong);
}
