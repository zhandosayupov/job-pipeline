//! What the laptop asks of the VM (`tests/test_worker_api.py`, and the API half of `test_userbot.py`,
//! `test_web_scan.py`, `test_apply.py`, `test_inbox_flow.py` and `test_mute.py`). The rules that keep an application or
//! a message from going out twice each have their own test.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jobpipe_apply::apply::{FILL, SUBMIT, schedule};
use jobpipe_bot::http::{Router, Server, ServerCfg};
use jobpipe_bot::worker::{CODE_PENDING, CODE_VALUE, Mail, VIEW_FLAG, WorkerApi, moment};
use jobpipe_collect::hh::{CHATS, RAISE, WEB_SCAN};
use jobpipe_core::clock::{Clock, FakeClock, iso, shift};
use jobpipe_core::config::{Config, Policy, Secrets, example};
use jobpipe_core::control::{SideEffects, get_flag, set_flag};
use jobpipe_core::db;
use jobpipe_core::db::testing::migrate;
use jobpipe_core::events::{create, transition};
use jobpipe_core::notifier::{Buttons, Notifier};
use jobpipe_core::queue::Queue;
use jobpipe_core::states::Entity;
use jobpipe_mail::imap::{Cursor, Fetched, ImapError, Mailbox};
use jobpipe_mail::inbox::{Connect, TG_DRAFT};
use rusqlite::Connection;
use serde_json::{Value, json};

const APP: &str = "app:gh:acme:1";
const KEY: &str = "apply:acme:gh:acme:1";
const TOKEN: &str = "made-up-token";
const DRAFT_KEY: &str = "draft:conv:1";

#[derive(Default)]
struct Chat {
    said: Mutex<Vec<String>>,
    files: Mutex<Vec<String>>,
}

impl Notifier for Chat {
    fn send_card(&self, text: &str, _: bool, _: &Buttons) -> bool {
        self.said.lock().unwrap().push(text.into());
        true
    }

    fn send_file(&self, path: &str, _: &str) -> bool {
        self.files.lock().unwrap().push(path.into());
        true
    }
}

/// The mails in the mailbox, newest first, and how often it was searched.
#[derive(Default)]
struct Letters {
    raw: Mutex<Vec<String>>,
    searches: AtomicUsize,
}

struct Box_(Arc<Letters>);

impl Mailbox for Box_ {
    fn fetch_new(
        &mut self,
        _: &str,
        _: Option<Cursor>,
        _: jiff::civil::Date,
        _: usize,
    ) -> Result<(Vec<Fetched>, Option<Cursor>), ImapError> {
        unreachable!("the API only searches")
    }

    fn recent_by_subject(
        &mut self,
        phrases: &[&str],
        _: jiff::civil::Date,
        _: usize,
    ) -> Result<Vec<Vec<u8>>, ImapError> {
        assert_eq!(
            phrases,
            ["Security code", "verification code", "код подтверждения"]
        );
        self.0.searches.fetch_add(1, SeqCst);
        let raw = self.0.raw.lock().unwrap();
        Ok(raw.iter().map(|m| m.clone().into_bytes()).collect())
    }

    fn append_draft(&mut self, _: &[u8]) -> Result<(), ImapError> {
        unreachable!("the API writes no drafts")
    }
}

struct Env {
    conn: Connection,
    clock: Arc<FakeClock>,
    cfg: Arc<Config>,
    chat: Arc<Chat>,
    letters: Arc<Letters>,
    api: Arc<WorkerApi>,
    home: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// One ready application with its files, in a home folder of its own.
fn env(name: &str) -> Env {
    env_with(name, TOKEN)
}

fn env_with(name: &str, token: &str) -> Env {
    let home = std::env::temp_dir().join(format!("jobpipe-worker-api-{}-{name}", std::process::id()));
    std::fs::create_dir_all(home.join("kb")).unwrap();
    let kb = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config.example/kb");
    for file in std::fs::read_dir(kb).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), home.join("kb").join(file.file_name())).unwrap();
    }
    std::fs::write(home.join("cv.tex"), "TEX").unwrap();
    std::fs::write(home.join("cv.pdf"), "%PDF-1.4 fake").unwrap();
    let mut cfg = example();
    cfg.home = home.clone();
    cfg.db_path = home.join("t.db");
    cfg.policy = Policy::default();
    cfg.secrets = Secrets::new([("WORKER_TOKEN".to_owned(), token.to_owned())].into());
    migrate(&Connection::open(&cfg.db_path).unwrap()).unwrap();
    let (cfg, chat, letters) = (Arc::new(cfg), Arc::<Chat>::default(), Arc::<Letters>::default());
    let clock = Arc::new(FakeClock::new("2026-11-25T10:00:00Z"));
    let found = letters.clone();
    let mail: Arc<Mail> = Arc::new(move |_: &Config, _: Option<&_>| {
        let found = found.clone();
        let connect: Box<Connect<'static>> = Box::new(move || Ok(Box::new(Box_(found.clone()))));
        Some(connect)
    });
    let api = WorkerApi::new(cfg.clone(), clock.clone(), chat.clone(), Some(mail));
    let env = Env {
        conn: db::open(&cfg.db_path).unwrap(),
        clock,
        cfg,
        chat,
        letters,
        api: Arc::new(api),
        home,
    };
    let text = |s: &str| s.to_owned().into();
    let job = [
        ("source", text("greenhouse")),
        ("kind", text("ats")),
        ("company", text("Acme")),
        ("title", text("C++ Engineer")),
        ("url", text("https://job-boards.greenhouse.io/acme/jobs/1")),
        ("country", text("NL")),
    ];
    let clock = &*env.clock;
    create(
        &env.conn,
        clock,
        Entity::Job,
        "gh:acme:1",
        "test",
        &job,
        &json!({"lang": "en"}),
    )
    .unwrap();
    let app = [("job_id", text("gh:acme:1")), ("idempotency_key", text(KEY))];
    let files = json!({"tex": env.home.join("cv.tex"), "pdf": env.home.join("cv.pdf")});
    let data = json!({"approved_cv": true, "artifacts": files});
    create(&env.conn, clock, Entity::Application, APP, "test", &app, &data).unwrap();
    env.go(&["tailoring", "ready"]);
    env
}

impl Env {
    fn go(&self, states: &[&str]) {
        for s in states {
            transition(
                &self.conn,
                &*self.clock,
                Entity::Application,
                APP,
                s,
                None,
                "test",
                None,
            )
            .unwrap();
        }
    }

    fn queue(&self) -> Queue<'_> {
        Queue {
            conn: &self.conn,
            clock: &*self.clock,
            cfg: &self.cfg.settings.queue,
        }
    }

    fn schedule(&self) {
        let (chat, queue) = (&*self.chat, self.queue());
        schedule(&self.conn, &*self.clock, &self.cfg, &queue, chat, 20).unwrap();
    }

    fn flag(&self, key: &str, value: &str) {
        set_flag(&self.conn, &*self.clock, key, value, "owner").unwrap();
    }

    fn enqueue(&self, kind: &str, payload: Value, key: &str) {
        self.queue().enqueue(kind, &payload, Some(key), 0.0).unwrap();
    }

    fn effects(&self) -> SideEffects<'_> {
        SideEffects {
            conn: &self.conn,
            clock: &*self.clock,
            run_id: None,
        }
    }

    fn effect(&self, key: &str) -> Option<String> {
        self.effects().status(key).unwrap()
    }

    fn lease(&self) -> Option<Value> {
        self.api.lease_once("laptop", &[], &[]).unwrap()
    }

    fn draft(&self) -> Option<Value> {
        self.api.lease_once("userbot", &[TG_DRAFT.into()], &[]).unwrap()
    }

    fn result(&self, task: &Value, kind: &str, result: Value) -> Value {
        self.report(
            json!({"task_id": task["task_id"], "kind": kind, "app_id": task["app_id"], "result": result}),
        )
    }

    fn report(&self, payload: Value) -> Value {
        self.api.result(&payload, None).unwrap()
    }

    /// Fills the leased form as the worker does. `inline`: it offers to click in the same page.
    fn fill(&self, inline: bool) -> Value {
        let task = self.lease().unwrap();
        assert_eq!(task["type"], FILL);
        self.api
            .resolve(APP, &fields())
            .unwrap_or_else(|_| panic!("the form is resolved"));
        self.report(
            json!({"task_id": task["task_id"], "kind": "fill", "app_id": APP, "result": {"ok": true},
                           "inline": inline, "worker": "laptop"}),
        )
    }

    /// Up to a submit that waits in the queue.
    fn queued_submit(&self) {
        self.flag("dry_run.greenhouse", "0");
        self.schedule();
        assert_eq!(self.fill(false), json!({"outcome": "submit"}));
    }

    fn one<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        self.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn state(&self) -> String {
        self.one("SELECT state FROM applications")
    }

    fn task_status(&self, id: &Value) -> String {
        let sql = "SELECT status FROM tasks WHERE id = ?";
        self.conn.query_row(sql, [id.as_i64()], |r| r.get(0)).unwrap()
    }

    fn told(&self, part: &str) -> usize {
        let said = self.chat.said.lock().unwrap();
        said.iter().filter(|m| m.contains(part)).count()
    }

    fn said(&self) -> usize {
        self.chat.said.lock().unwrap().len()
    }

    fn heartbeat(&self, info: Value) -> Value {
        self.api.heartbeat("laptop", &info).unwrap()
    }

    /// The submit of `url` was clicked now and the site wants a code.
    fn wants_code(&self, url: &str) {
        let clicked = self.clock.now().to_string();
        self.heartbeat(
            json!({"captcha": url, "state": "waiting for the e-mailed code (x)", "code_since": clicked}),
        );
    }

    /// A mail that arrived `ago` seconds before now.
    fn mailed(&self, ago: f64, subject: &str, body: &str) {
        let at = shift(self.clock.now(), -ago).strftime("%a, %d %b %Y %H:%M:%S +0000");
        let raw = format!(
            "From: Greenhouse <noreply@greenhouse.example>\nSubject: {subject}\nDate: {at}\n\
             Content-Type: text/plain; charset=utf-8\n\n{body}\n"
        );
        self.letters.raw.lock().unwrap().insert(0, raw);
    }

    fn code(&self) -> Option<String> {
        self.api.take_code().unwrap()
    }

    /// A conversation with an approved draft, and the task to save it.
    fn approved_draft(&self) {
        let draft = json!({"draft": {"text": "Two weeks after signing the offer.",
                                     "reply_to": {"thread_key": "4242"}}});
        let now = iso(self.clock.now());
        let sql = "INSERT INTO conversations(id, channel, state, data_json, created_at, updated_at) \
                   VALUES ('conv:1', 'telegram', 'approved', ?, ?, ?)";
        self.conn.execute(sql, [&draft.to_string(), &now, &now]).unwrap();
        self.enqueue(TG_DRAFT, json!({"conv_id": "conv:1", "key": DRAFT_KEY}), "tg:1");
    }

    fn serve(&self) -> Server {
        let router = self.api.clone().routes(Router::default());
        let cfg = ServerCfg {
            threads: 3,
            ..ServerCfg::default()
        };
        Server::start(("127.0.0.1", 0), cfg, router).unwrap()
    }

    fn lease_seconds(&self) -> i64 {
        self.cfg.settings.queue.lease_seconds
    }
}

fn fields() -> Value {
    json!([{"key": "#e", "label": "Email", "kind": "email", "required": true},
           {"key": "#cv", "label": "Resume", "kind": "file", "required": true}])
}

fn send(server: &Server, method: &str, path: &str, kind: &str, token: &str, body: &[u8]) -> TcpStream {
    let mut s = TcpStream::connect(server.addr()).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: {kind}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(&[head.as_bytes(), body].concat()).unwrap();
    s
}

/// (status, body)
fn call(server: &Server, method: &str, path: &str, body: &Value) -> (u16, String) {
    let body = body.to_string();
    answer(send(
        server,
        method,
        path,
        "application/json",
        TOKEN,
        body.as_bytes(),
    ))
}

fn answer(mut s: TcpStream) -> (u16, String) {
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    (head[9..12].parse().unwrap(), body.to_owned())
}

fn parsed(answer: (u16, String)) -> Value {
    assert_eq!(answer.0, 200, "{}", answer.1);
    serde_json::from_str(&answer.1).unwrap()
}

fn form(parts: &[(&str, &str)]) -> String {
    let part = |(name, data): &(&str, &str)| {
        format!("--b1\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{data}\r\n")
    };
    parts.iter().map(part).collect::<String>() + "--b1--\r\n"
}

fn post_form(server: &Server, parts: &[(&str, &str)]) -> (u16, String) {
    let kind = "multipart/form-data; boundary=b1";
    let body = form(parts);
    answer(send(
        server,
        "POST",
        "/worker/result",
        kind,
        TOKEN,
        body.as_bytes(),
    ))
}

// --- HTTP ------------------------------------------------------------------------------------------------------

#[test]
fn routes_require_the_token() {
    let env = env("token");
    let server = env.serve();
    for (method, path) in [
        ("POST", "/worker/heartbeat"),
        ("POST", "/worker/inbound"),
        ("POST", "/worker/resolve"),
        ("POST", "/worker/result"),
        ("GET", "/worker/lease?wait=0"),
        ("GET", "/worker/code"),
        ("GET", "/worker/artifact/app:gh:acme:1/tex"),
    ] {
        for token in ["", "nope"] {
            let got = answer(send(&server, method, path, "application/json", token, b"{}"));
            assert_eq!(got.0, 401, "{method} {path}");
        }
    }
    assert_eq!(env.one::<i64>("SELECT COUNT(*) FROM workers"), 0);
}

#[test]
fn no_routes_without_a_token() {
    let env = env_with("no-token", "");
    let server = env.serve();
    let got = answer(send(
        &server,
        "POST",
        "/worker/heartbeat",
        "application/json",
        "",
        b"{}",
    ));
    assert_eq!(got.0, 404);
}

#[test]
fn a_full_round_over_http() {
    let env = env("round");
    env.schedule();
    let server = env.serve();
    let hb = json!({"worker": "laptop", "info": {"ready": true}});
    assert_eq!(
        parsed(call(&server, "POST", "/worker/heartbeat", &hb)),
        json!({"paused": false, "view": false, "mute": false})
    );
    let lease = "/worker/lease?worker=laptop&wait=0";
    let task = parsed(call(&server, "GET", lease, &json!({})))["task"].clone();
    assert_eq!(
        (&task["type"], &task["platform"]),
        (&json!(FILL), &json!("greenhouse"))
    );
    let ask = json!({"app_id": APP, "fields": fields()});
    let res = parsed(call(&server, "POST", "/worker/resolve", &ask));
    let answers = res["answers"].as_array().unwrap();
    assert!(
        answers
            .iter()
            .any(|a| a["key"] == "#e" && a["value"] == "alex@example.com")
    );
    assert!(res["hash"].is_string());
    let file = |name| {
        call(
            &server,
            "GET",
            &format!("/worker/artifact/{APP}/{name}"),
            &json!({}),
        )
    };
    assert_eq!(file("tex"), (200, "TEX".into()));
    assert_eq!((file("letter").0, file("cv.pdf").0), (404, 404));

    let payload = json!({"task_id": task["task_id"], "kind": "fill", "app_id": APP, "result": {"ok": true}});
    let out = post_form(&server, &[("json", &payload.to_string()), ("screenshot", "PNG")]);
    assert_eq!(parsed(out), json!({"outcome": "dry_run"})); // dry run is on by default
    assert_eq!(
        parsed(call(&server, "GET", lease, &json!({}))),
        json!({"task": null})
    );
    assert_eq!(env.state(), "awaiting_approval");
    let secs = env.clock.now().as_second();
    let shot = env.home.join(format!("artifacts/app_gh_acme_1/fill-{secs}.png"));
    assert_eq!(std::fs::read(&shot).unwrap(), b"PNG");
    assert_eq!(*env.chat.files.lock().unwrap(), [shot.to_str().unwrap()]);
    assert_eq!(env.one::<String>("SELECT id FROM workers"), "laptop");
}

#[test]
fn a_result_needs_its_json_first_and_stays_in_its_folder() {
    let env = env("paths");
    let server = env.serve();
    assert_eq!(post_form(&server, &[("screenshot", "PNG")]).0, 400);
    // what the worker calls the screenshot is not believed, and its ids do not leave the folder
    let payload = json!({"task_id": 1, "kind": "../x", "app_id": "../../up", "result": {}});
    post_form(&server, &[("json", &payload.to_string()), ("screenshot", "PNG")]);
    let secs = env.clock.now().as_second();
    let kept = env.home.join(format!("artifacts/_.._up/_x-{secs}.png"));
    assert!(kept.exists());
}

#[test]
fn without_a_knowledge_base_the_worker_is_told_to_wait() {
    let env = env("no-kb");
    std::fs::remove_dir_all(env.home.join("kb")).unwrap();
    let server = env.serve();
    let ask = json!({"app_id": APP, "fields": fields()});
    let got = call(&server, "POST", "/worker/resolve", &ask);
    assert_eq!(got, (503, "knowledge base not available".into()));
}

#[test]
fn a_long_poll_waits_for_a_task_and_ends_when_the_server_stops() {
    let env = env("poll");
    let server = env.serve();
    let poll = || {
        send(
            &server,
            "GET",
            "/worker/lease?wait=25",
            "application/json",
            TOKEN,
            b"",
        )
    };
    let started = Instant::now();
    let waiting = poll();
    std::thread::sleep(Duration::from_millis(300));
    env.enqueue(CHATS, json!({"platform": "hh"}), "chats:1"); // while it waits
    assert_eq!(parsed(answer(waiting))["task"]["type"], CHATS);
    assert!(started.elapsed() < Duration::from_secs(10));

    let waiting = poll();
    std::thread::sleep(Duration::from_millis(300));
    let stopping = Instant::now();
    server.stop(Duration::from_secs(15));
    assert!(stopping.elapsed() < Duration::from_secs(10));
    assert_eq!(parsed(answer(waiting)), json!({"task": null}));
}

#[test]
fn a_worker_that_hung_up_gets_no_task() {
    let env = env("hung-up");
    let server = env.serve();
    let gone = send(
        &server,
        "GET",
        "/worker/lease?wait=25",
        "application/json",
        TOKEN,
        b"",
    );
    std::thread::sleep(Duration::from_millis(300));
    drop(gone);
    env.enqueue(CHATS, json!({"platform": "hh"}), "chats:1");
    std::thread::sleep(Duration::from_millis(2500)); // two looks later
    assert_eq!(env.one::<String>("SELECT status FROM tasks"), "pending");
}

// --- the heartbeat ---------------------------------------------------------------------------------------------

#[test]
fn a_paused_lease_returns_nothing_and_a_captcha_is_told_once() {
    let env = env("paused");
    env.schedule();
    env.flag("paused", "1");
    assert_eq!(env.lease(), None);
    assert_eq!(env.heartbeat(json!({"captcha": "https://x/1"}))["paused"], true);
    env.heartbeat(json!({"captcha": "https://x/1"}));
    assert_eq!(env.told("капчу"), 1);
    env.flag("paused", "0");
    assert!(env.lease().is_some());
}

#[test]
fn view_and_mute_reach_the_worker() {
    let env = env("mute");
    assert_eq!(
        env.heartbeat(json!({})),
        json!({"paused": false, "view": false, "mute": false})
    );
    env.flag(VIEW_FLAG, "1");
    env.flag("mute.until", &iso(shift(env.clock.now(), 3600.0)));
    assert_eq!(
        env.heartbeat(json!({})),
        json!({"paused": false, "view": true, "mute": true})
    );
    env.clock.advance(3601);
    assert_eq!(env.heartbeat(json!({}))["mute"], false);
}

#[test]
fn the_alert_after_the_click_is_its_own_message_and_names_the_captcha() {
    let env = env("captcha");
    env.heartbeat(json!({"captcha": "https://x/job", "captcha_kind": "recaptcha",
                         "state": "waiting for the owner to solve a captcha"}));
    assert_eq!(env.told("(Google reCAPTCHA)"), 1);
    assert_eq!(env.told("реши проверку там, задача продолжится"), 1);
    let after = json!({"captcha": "https://x/job", "captcha_kind": "hcaptcha",
                       "state": "waiting for the owner to solve a captcha (hcaptcha, after the click)"});
    env.heartbeat(after.clone()); // the same job: the fill's alert does not silence this one
    assert_eq!(env.told("после «Отправить» (hCaptcha)"), 1);
    env.heartbeat(after);
    assert_eq!(env.said(), 2);
}

// --- the code from the mail ------------------------------------------------------------------------------------

#[test]
fn only_a_code_mailed_after_the_click_is_typed_and_only_once() {
    let env = env("code");
    env.heartbeat(json!({"captcha": "https://x/job", "state": "waiting for the owner to solve a captcha"}));
    env.wants_code("https://x/job");
    assert_eq!(env.told("Нужен код из письма"), 1); // not silenced by the captcha above
    let subject = "Security code for your application to Acme";
    env.mailed(120.0, subject, "Your security code is 11112222.");
    assert_eq!(env.code(), None); // sent before the click: another application's
    assert_eq!(env.told("найден в почте"), 0);
    env.clock.advance(16);
    env.mailed(0.0, "Welcome to Acme", "We saved your profile for you.");
    assert_eq!(env.code(), None);
    env.clock.advance(16);
    env.mailed(
        0.0,
        subject,
        "Copy and paste this code into the security code field: 5652 9053",
    );
    assert_eq!(env.code().as_deref(), Some("56529053"));
    assert_eq!(env.code(), None);
    assert_eq!(env.told("Код 56529053 найден в почте"), 1);
    // the next click is a new prompt: the mailbox is searched again
    env.clock.advance(600);
    env.wants_code("https://x/job2");
    env.clock.advance(16);
    env.mailed(0.0, subject, "Your security code is 33334444.");
    assert_eq!(env.code().as_deref(), Some("33334444"));
}

#[test]
fn the_clocks_may_differ_by_half_a_minute() {
    let env = env("skew");
    let subject = "Your verification code";
    env.wants_code("https://x/job");
    env.mailed(31.0, subject, "Your security code is 11112222.");
    assert_eq!(env.code(), None);
    env.clock.advance(6);
    env.mailed(35.0, subject, "Your security code is 33334444."); // 29 s before the click
    assert_eq!(env.code().as_deref(), Some("33334444"));
}

#[test]
fn a_mail_nobody_can_read_does_not_hide_the_code() {
    let env = env("odd-mail");
    env.wants_code("https://x/job");
    env.mailed(0.0, "Security code", "Your security code is 11112222.");
    let odd =
        "Subject: Security code\nDate: Fri, 31 Dec 9999 23:59:59 -1200\n\nYour security code is 99998888.";
    env.letters.raw.lock().unwrap().insert(0, odd.into());
    assert_eq!(env.code().as_deref(), Some("11112222"));
}

#[test]
fn a_code_that_was_offered_is_not_offered_again() {
    let env = env("offered");
    env.wants_code("https://x/job");
    env.mailed(0.0, "Security code", "Your security code is 11112222.");
    assert_eq!(env.code().as_deref(), Some("11112222"));
    env.flag(CODE_PENDING, "https://x/job"); // the form still waits: the code did not fit
    env.clock.advance(60);
    assert_eq!(env.code(), None);
    env.flag(CODE_VALUE, "33334444"); // the owner sends another
    assert_eq!(env.code().as_deref(), Some("33334444"));
    assert_eq!(env.told("найден в почте"), 1);
}

#[test]
fn the_mailbox_is_searched_every_five_seconds_and_only_for_a_prompt() {
    let env = env("searches");
    assert_eq!(env.code(), None);
    assert_eq!(env.letters.searches.load(SeqCst), 0);
    env.wants_code("https://x/job");
    for _ in 0..12 {
        assert_eq!(env.code(), None);
        env.clock.advance(1);
    }
    let searches = env.letters.searches.load(SeqCst);
    assert!((2..=3).contains(&searches), "{searches}");
}

#[test]
fn a_moment_is_the_same_in_every_shape() {
    let at = |s| moment(s).unwrap();
    assert_eq!(at("2026-12-01T13:32:00.000000Z"), at("2026-12-01T13:32:00Z"));
    assert!(at("2026-12-01T13:32:00Z") < at("2026-12-01T13:32:00.000001+00:00"));
    assert_eq!(moment("not a time"), None);
}

// --- at most once ----------------------------------------------------------------------------------------------

#[test]
fn a_submit_whose_lease_ran_out_is_never_handed_out_again() {
    let env = env("lost");
    env.queued_submit();
    assert_eq!(env.lease().unwrap()["type"], SUBMIT); // the worker takes it...
    env.clock.advance(env.lease_seconds() + 5); // ...and dies after the click
    assert_eq!(env.lease(), None);
    assert_eq!(env.state(), "submit_unknown");
    assert_eq!(env.effect(KEY).as_deref(), Some("unknown"));
    assert_eq!(env.told("Воркер пропал"), 1);
    env.clock.advance(env.lease_seconds() + 5);
    assert_eq!(env.lease(), None);
}

#[test]
fn a_fill_that_keeps_killing_the_worker_puts_its_application_back() {
    let env = env("dead-fill");
    env.schedule();
    for _ in 0..env.cfg.settings.queue.max_reclaims {
        assert!(env.lease().is_some());
        env.clock.advance(env.lease_seconds() + 1);
    }
    assert_eq!(env.lease(), None);
    assert_eq!(env.state(), "ready");
}

#[test]
fn a_stale_fill_result_ends_its_task() {
    let env = env("stale-fill");
    env.schedule();
    let task = env.lease().unwrap();
    env.go(&["awaiting_approval"]);
    assert_eq!(
        env.result(&task, "fill", json!({"ok": true})),
        json!({"outcome": "stale"})
    );
    assert_eq!(env.state(), "awaiting_approval");
    assert_eq!(env.task_status(&task["task_id"]), "done");
}

#[test]
fn a_submit_result_that_comes_twice_changes_nothing() {
    let env = env("stale-submit");
    env.queued_submit();
    let task = env.lease().unwrap();
    let sent = json!({"clicked": true, "confirmed": true});
    assert_eq!(
        env.result(&task, "submit", sent.clone()),
        json!({"outcome": "applied"})
    );
    assert_eq!(env.effect(KEY).as_deref(), Some("done"));
    env.enqueue(SUBMIT, json!({"app_id": APP}), "again");
    let again = env.lease().unwrap();
    assert_eq!(env.result(&again, "submit", sent), json!({"outcome": "stale"}));
    assert_eq!(
        (env.state(), env.effect(KEY).as_deref()),
        ("applied".into(), Some("done"))
    );
    assert_eq!(env.task_status(&again["task_id"]), "done");
    let late: String = env.one("SELECT data_json FROM events WHERE kind = 'late_result'");
    assert_eq!(
        serde_json::from_str::<Value>(&late).unwrap(),
        json!({"kind": "submit", "clicked": true, "confirmed": true, "error": ""})
    );
}

#[test]
fn a_submit_result_nobody_reserved_is_stale() {
    let env = env("unreserved");
    let r = json!({"clicked": false, "error": "the submit button could not be clicked"});
    let task = json!({"task_id": 999, "app_id": APP});
    assert_eq!(env.result(&task, "submit", r), json!({"outcome": "stale"}));
    assert_eq!(env.state(), "ready");
}

/// ADR 0035: the fill's answer carries the submit, and the worker clicks in the page it filled.
#[test]
fn an_approved_fill_is_submitted_in_the_same_page() {
    let env = env("inline");
    env.flag("dry_run.greenhouse", "0");
    env.schedule();
    let out = env.fill(true);
    let submit = &out["submit"];
    assert_eq!(
        (&out["outcome"], &submit["type"]),
        (&json!("submit"), &json!(SUBMIT))
    );
    assert_eq!(env.task_status(&submit["task_id"]), "running");
    assert_eq!(env.lease(), None); // it is this worker's
    let done = env.result(submit, "submit", json!({"clicked": true, "confirmed": true}));
    assert_eq!(done, json!({"outcome": "applied"}));
    assert_eq!(
        env.one::<i64>("SELECT COUNT(*) FROM tasks WHERE status != 'done'"),
        0
    );
}

#[test]
fn a_fill_that_needs_the_owner_carries_no_submit() {
    let env = env("inline-dry");
    env.schedule(); // dry run
    assert_eq!(env.fill(true), json!({"outcome": "dry_run"}));
}

#[test]
fn an_inline_submit_waits_for_one_that_may_ask_for_a_code() {
    for (platform, waits) in [("workable", true), ("ashby", false), ("lever", false)] {
        let env = env(&format!("inline-{platform}"));
        env.enqueue(
            SUBMIT,
            json!({"app_id": "app:other", "platform": platform}),
            "other",
        );
        assert_eq!(env.lease().unwrap()["app_id"], "app:other");
        env.flag("dry_run.greenhouse", "0");
        env.schedule();
        let out = env.fill(true);
        assert_eq!(out["outcome"], "submit");
        assert_eq!(out.get("submit").is_none(), waits, "{platform}");
    }
}

#[test]
fn one_submit_runs_at_a_time_except_where_no_code_is_mailed() {
    let env = env("single");
    for (key, platform) in [
        ("1", "greenhouse"),
        ("2", "workable"),
        ("3", "ashby"),
        ("4", "lever"),
    ] {
        env.enqueue(SUBMIT, json!({"app_id": key, "platform": platform}), key);
    }
    let first = env.lease().unwrap();
    assert_eq!(first["app_id"], "1");
    let side_by_side: Vec<Value> = std::iter::from_fn(|| env.lease())
        .map(|t| t["app_id"].clone())
        .collect();
    assert_eq!(side_by_side, ["3", "4"]);
    env.queue().complete(first["task_id"].as_i64().unwrap()).unwrap();
    assert_eq!(env.lease().unwrap()["app_id"], "2");
}

#[test]
fn a_draft_is_reserved_before_it_is_handed_out() {
    let env = env("draft");
    env.approved_draft();
    assert_eq!(env.lease(), None); // not the browser worker's
    let task = env.draft().unwrap();
    assert_eq!(
        task,
        json!({"task_id": task["task_id"], "type": TG_DRAFT, "app_id": "conv:1", "key": DRAFT_KEY,
               "chat_id": "4242", "text": "Two weeks after signing the offer."})
    );
    assert_eq!(env.effect(DRAFT_KEY).as_deref(), Some("planned"));
    assert_eq!(env.draft(), None);
    let saved = env.result(&task, "tg_draft", json!({"key": DRAFT_KEY, "ok": true}));
    assert_eq!(saved, json!({"outcome": "done"}));
    assert_eq!(env.effect(DRAFT_KEY).as_deref(), Some("done"));
    env.enqueue(
        TG_DRAFT,
        json!({"conv_id": "conv:1", "key": DRAFT_KEY}),
        "tg:again",
    );
    assert_eq!(env.draft(), None); // it is in the chat already
    assert_eq!(env.effect(DRAFT_KEY).as_deref(), Some("done"));
}

#[test]
fn a_draft_the_userbot_never_reported_is_left_to_the_owner() {
    let env = env("draft-lost");
    env.approved_draft();
    let task = env.draft().unwrap();
    env.clock.advance(env.lease_seconds() + 5);
    assert_eq!(env.draft(), None);
    assert_eq!(env.effect(DRAFT_KEY).as_deref(), Some("unknown"));
    assert_eq!(env.told("Userbot пропал"), 1);
    assert_eq!(env.task_status(&task["task_id"]), "done");
}

#[test]
fn a_draft_that_may_not_be_saved_is_unknown() {
    let env = env("draft-failed");
    env.approved_draft();
    let task = env.draft().unwrap();
    let failed = json!({"key": DRAFT_KEY, "ok": false, "error": "FloodWaitError"});
    assert_eq!(
        env.result(&task, "tg_draft", failed),
        json!({"outcome": "unknown"})
    );
    assert_eq!(env.told("мог не сохраниться: FloodWaitError"), 1);
}

// --- messages, hh ----------------------------------------------------------------------------------------------

#[test]
fn messages_of_telegram_are_stored_once_and_triaged() {
    let env = env("inbound");
    let first = json!({"chat_id": 4242, "msg_id": 1, "out": false, "from_id": 4242, "from_name": "Olga",
                       "username": "olga_hr", "text": "Hi! We have a C++ role.", "ts": "2026-11-26T09:00:00Z"});
    let same = json!({"chat_id": 4242, "msg_id": 1, "out": false, "text": "duplicate"});
    let odd = json!({"text": "no id"}); // it must not hold up the others
    assert_eq!(
        env.api.inbound(&[first, odd, same]).unwrap(),
        json!({"stored": 1})
    );
    let sql =
        "SELECT channel || '|' || ext_id || '|' || thread_key || '|' || from_addr || '|' || ts FROM messages";
    assert_eq!(
        env.one::<String>(sql),
        "telegram|4242:1|4242|@olga_hr|2026-11-26T09:00:00Z"
    );
    let waiting = "SELECT COUNT(*) FROM tasks WHERE type = 'inbox.process' AND status = 'pending'";
    assert_eq!(env.one::<i64>(waiting), 1);
}

#[test]
fn hh_chats_are_stored_and_a_sign_out_is_told() {
    let env = env("chats");
    env.enqueue(CHATS, json!({"platform": "hh"}), "chats:1");
    let task = env.lease().unwrap();
    let message =
        json!({"channel": "hh", "chat_id": 9, "msg_id": 2, "company": "Acme", "text": "Здравствуйте!"});
    let out = env.result(&task, "chats", json!({"chats": 1, "messages": [message]}));
    assert_eq!(out, json!({"outcome": "ok", "stored": 1}));
    let sql = "SELECT from_addr || '|' || from_name || '|' || thread_key FROM messages";
    assert_eq!(env.one::<String>(sql), "hh:Acme|Acme|hh:9");
    env.enqueue(CHATS, json!({"platform": "hh"}), "chats:2");
    let task = env.lease().unwrap();
    env.result(
        &task,
        "chats",
        json!({"chats": 0, "messages": [], "error": "sign in to hh needed"}),
    );
    assert_eq!(env.said(), 1);
}

#[test]
fn a_raise_is_done_only_when_the_worker_says_so() {
    let env = env("raise");
    for (key, result, want) in [
        ("r1", json!({"raised": 2}), "done"),
        ("r2", json!({"raised": 0}), "done"),
        (
            "r3",
            json!({"raised": null, "error": "the page closed"}),
            "unknown",
        ),
    ] {
        env.effects().plan(key, "hh_raise", &json!({})).unwrap();
        env.enqueue(RAISE, json!({"platform": "hh", "key": key}), key);
        let task = env.lease().unwrap();
        let mut result = result;
        result["key"] = key.into();
        assert_eq!(env.result(&task, "raise", result), json!({"outcome": "ok"}));
        assert_eq!(env.effect(key).as_deref(), Some(want));
    }
    // a look that found nothing free is no news
    assert_eq!(
        env.one::<i64>("SELECT COUNT(*) FROM events WHERE kind = 'raised'"),
        2
    );
}

#[test]
fn a_scan_goes_to_the_browser_worker_and_its_pages_become_jobs() {
    let env = env("scan");
    let state = json!({"vacancySearchResult": {"vacancies": [
        {"vacancyId": 101, "name": "C++ Developer", "company": {"visibleName": "Acme"},
         "links": {"desktop": "https://hh.kz/vacancy/101?query=c"}},
        {"vacancyId": 102, "name": "Java Developer", "company": {"name": "Beta"}}]}});
    let state = state.to_string().replace('"', "&quot;");
    let html = format!("<template id=\"HH-Lux-InitialState\">{state}</template>");
    let scan = json!({"source": "hh", "platform": "hh", "urls": ["u"]});
    env.enqueue(WEB_SCAN, scan.clone(), "k");
    let task = env.lease().unwrap();
    assert_eq!((&task["type"], &task["urls"]), (&json!(WEB_SCAN), &json!(["u"])));
    let pages = json!({"source": "hh", "pages": [{"url": "https://hh.kz/s", "html": html}]});
    let report = json!({"task_id": task["task_id"], "app_id": "scan:hh", "kind": "scan", "result": pages});
    assert_eq!(env.report(report)["outcome"], "ok");
    assert_eq!(env.one::<i64>("SELECT COUNT(*) FROM jobs WHERE source = 'hh'"), 2);
    assert_eq!(env.lease(), None);
    // a captcha is reported, not bypassed
    env.enqueue(WEB_SCAN, scan, "k2");
    let task = env.lease().unwrap();
    let pages =
        json!({"source": "hh", "pages": [{"url": "u", "error": "captcha or bot check: left for the owner"}]});
    let report = json!({"task_id": task["task_id"], "app_id": "scan:hh", "kind": "scan", "result": pages});
    assert_eq!(env.report(report), json!({"outcome": "blocked", "new": 0}));
}

#[test]
fn a_worker_takes_only_the_types_and_platforms_it_names() {
    let env = env("types");
    env.enqueue(CHATS, json!({"platform": "hh"}), "1");
    env.enqueue("inbox.process", json!({}), "2"); // the VM's own
    let lease = |types: &[&str], platforms: &[&str]| {
        let own = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        env.api.lease_once("w", &own(types), &own(platforms)).unwrap()
    };
    assert_eq!(lease(&[RAISE], &[]), None);
    assert_eq!(lease(&[], &["greenhouse"]), None);
    assert!(lease(&["inbox.process"], &["hh"]).is_some_and(|t| t["type"] == CHATS));
    assert_eq!(lease(&["inbox.process"], &[]), None);
}

#[test]
fn the_flags_of_a_prompt_are_gone_once_its_code_is_taken() {
    let env = env("flags");
    env.wants_code("https://x/job");
    let flag = |k| get_flag(&env.conn, k).unwrap().unwrap_or_default();
    assert_eq!(flag(CODE_PENDING), "https://x/job");
    env.flag(CODE_VALUE, "56529053"); // the owner sends it
    assert_eq!(env.code().as_deref(), Some("56529053"));
    assert_eq!((flag(CODE_PENDING), flag(CODE_VALUE)), ("".into(), "".into()));
}
