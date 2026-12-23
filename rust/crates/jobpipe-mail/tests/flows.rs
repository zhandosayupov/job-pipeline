//! The Python tests of the flows: `test_inbox_flow.py`, the replies of `test_triage_reply.py`, and the parts of
//! `test_s7.py` and `test_email_apply.py` that need a database. Tasks are run by hand: the runner is not in this crate.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use jiff::civil::{Date, date};
use jobpipe_apply::kb::{self, Kb};
use jobpipe_collect::collector::Collector;
use jobpipe_core::clock::{Clock, FakeClock, iso, local};
use jobpipe_core::config::{Config, Policy, Secrets, example};
use jobpipe_core::control::{self, SideEffects};
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::events::{create, transition};
use jobpipe_core::http::{FakeTransport, Http, HttpCfg, Request, Response, Transport};
use jobpipe_core::notifier::{Buttons, Notifier};
use jobpipe_core::queue::Queue;
use jobpipe_core::states::Entity;
use jobpipe_mail::calendar::BusyCalendar;
use jobpipe_mail::email_apply::{self, Sent};
use jobpipe_mail::imap::{Cursor, Fetched, ImapError, Mailbox};
use jobpipe_mail::inbox::{self, Inbox, Outcome};
use jobpipe_mail::mail::{BODY_CHARS, parse_email};
use jobpipe_mail::message::InMessage;
use jobpipe_mail::reply::{self, Draft, Incoming, SLOT_HOLE};
use jobpipe_mail::smtp::{Outbox, Outgoing, SendError};
use jobpipe_services::llm::Router;
use jobpipe_services::remind::remind;
use rusqlite::Connection;
use serde_json::{Value, json};

const TZ: &str = "Asia/Almaty";
const NOW: &str = "2026-11-26T06:00:00Z";
const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;
const SALARY: &str = "[[ВПИШИ: зарплатные ожидания]]";

fn repo(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..").join(path)
}

fn fixture(name: &str) -> String {
    let raw = std::fs::read(repo("tests/fixtures/mail").join(name)).unwrap();
    String::from_utf8(raw).unwrap()
}

fn mail(name: &str) -> InMessage {
    let now = NOW.parse().unwrap();
    parse_email(fixture(name).as_bytes(), None, BODY_CHARS, now).unwrap()
}

fn example_kb() -> Kb {
    kb::load(&repo("config.example/kb")).unwrap()
}

fn list(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

/// A mail with plain text.
fn letter(from: &str, subject: &str, id: &str, body: &str) -> String {
    format!(
        "From: {from}\r\nTo: alex@example.com\r\nSubject: {subject}\r\nMessage-ID: <{id}>\r\n\
         Date: Thu, 26 Nov 2026 06:00:00 +0000\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
    )
}

#[derive(Default)]
struct Chat(RefCell<Vec<(String, Buttons)>>);

impl Notifier for Chat {
    fn send_card(&self, text: &str, _: bool, buttons: &Buttons) -> bool {
        self.0.borrow_mut().push((text.to_owned(), buttons.clone()));
        true
    }
}

impl Chat {
    fn cards(&self) -> Vec<(String, Buttons)> {
        let sent = self.0.borrow();
        sent.iter().filter(|(_, b)| !b.is_empty()).cloned().collect()
    }

    fn said(&self, what: &str) -> bool {
        self.0.borrow().iter().any(|(t, _)| t.contains(what))
    }

    fn last(&self) -> String {
        self.0.borrow().last().unwrap().0.clone()
    }
}

fn has(buttons: &Buttons, data: &str) -> bool {
    buttons.iter().flatten().any(|(_, d)| d.starts_with(data))
}

#[derive(Default)]
struct Gmail {
    inbox: RefCell<Vec<Fetched>>,
    sent: RefCell<Vec<Fetched>>,
    drafts: RefCell<Vec<String>>,
    broken: Cell<bool>,
}

impl Mailbox for &Gmail {
    fn fetch_new(
        &mut self,
        folder: &str,
        cursor: Option<Cursor>,
        _: Date,
        limit: usize,
    ) -> Result<(Vec<Fetched>, Option<Cursor>), ImapError> {
        let mails = if folder == "sent" { &self.sent } else { &self.inbox };
        let last = cursor.map_or(0, |c| c.last_uid) as usize;
        let new: Vec<Fetched> = mails.borrow().iter().skip(last).take(limit).cloned().collect();
        let last_uid = (last + new.len()) as u64;
        Ok((
            new,
            Some(Cursor {
                uidvalidity: 1,
                last_uid,
            }),
        ))
    }

    fn recent_by_subject(&mut self, _: &[&str], _: Date, _: usize) -> Result<Vec<Vec<u8>>, ImapError> {
        unreachable!("the inbox does not search")
    }

    fn append_draft(&mut self, raw: &[u8]) -> Result<(), ImapError> {
        if self.broken.get() {
            return Err(ImapError("connection reset".into()));
        }
        let raw = String::from_utf8(raw.to_vec()).unwrap();
        self.drafts.borrow_mut().push(raw);
        Ok(())
    }
}

/// An LLM with fixed answers for triage and for replies. The last reply is given again and again.
#[derive(Default)]
struct Model {
    triage: String,
    replies: Vec<String>,
    prompts: RefCell<Vec<String>>,
}

impl Transport for Model {
    fn send(&self, r: &Request) -> Result<Response, String> {
        let prompt = r.body.unwrap()["messages"].to_string();
        let said = if prompt.contains("You draft a short, polite reply") {
            let mut asked = self.prompts.borrow_mut();
            asked.push(prompt);
            match self.replies.get(asked.len() - 1).or(self.replies.last()) {
                Some(reply) => json!({"reply": reply}).to_string(),
                None => return Err("no more answers".into()),
            }
        } else {
            self.triage.clone()
        };
        let body = json!({"choices": [{"message": {"content": said}}]}).to_string();
        Ok(Response {
            status: 200,
            content_type: "application/json".into(),
            location: None,
            retry_after: None,
            body: Box::new(std::io::Cursor::new(body.into_bytes())),
        })
    }
}

struct Env {
    conn: Connection,
    clock: FakeClock,
    cfg: Config,
    kb: Kb,
    chat: Chat,
    gmail: Gmail,
    web: FakeTransport,
    model: Option<Model>,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.cfg.home); // a run may write protected.yaml
    }
}

const TO_SUBMIT: [&str; 4] = ["tailoring", "ready", "filling", "submitting"];

impl Env {
    fn new() -> Self {
        static MADE: AtomicUsize = AtomicUsize::new(0);
        let n = MADE.fetch_add(1, Ordering::Relaxed);
        let mut cfg = example();
        cfg.home = std::env::temp_dir().join(format!("jobpipe-flows-{}-{n}", std::process::id()));
        cfg.settings = serde_json::from_value(json!({"timezone": TZ})).unwrap();
        cfg.policy = Policy::default();
        cfg.prompts_dir = repo("prompts");
        cfg.llm = serde_json::from_value(json!({
            "providers": {"p": {"base_url": "https://llm.example.com/v1", "key_env": "K", "models": [{"id": "m"}]}},
            "tasks": {"triage": {"chain": ["p"]}, "reply": {"chain": ["p"]}}, "retry_backoff_s": 0}))
        .unwrap();
        let secrets = [("K", "k"), ("CALENDAR_ICS_URL", "https://cal.example/s.ics")];
        let secrets = secrets.map(|(k, v)| (k.to_owned(), v.to_owned()));
        cfg.secrets = Secrets::new(HashMap::from(secrets));
        Self {
            conn: memory_db(),
            clock: FakeClock::new(NOW),
            cfg,
            kb: example_kb(),
            chat: Chat::default(),
            gmail: Gmail::default(),
            web: FakeTransport::default(),
            model: None,
        }
    }

    /// With one application, sent to Acme.
    fn acme() -> Self {
        let env = Self::new();
        env.app("acme", "Acme", "C++ Engineer", "DE", "applied");
        env
    }

    fn app(&self, id: &str, company: &str, title: &str, country: &str, state: &str) -> String {
        let (conn, clock) = (&self.conn, &self.clock);
        let (job, app) = (format!("gh:{id}"), format!("app:{id}"));
        let key = format!("apply:{id}");
        let url = format!("https://example.com/{id}");
        let columns = [
            ("source", "greenhouse".to_owned().into()),
            ("kind", "ats".to_owned().into()),
            ("company", company.to_owned().into()),
            ("title", title.to_owned().into()),
            ("url", url.into()),
            ("country", country.to_owned().into()),
        ];
        create(conn, clock, Entity::Job, &job, "system", &columns, &json!({})).unwrap();
        let columns = [("job_id", job.into()), ("idempotency_key", key.clone().into())];
        create(
            conn,
            clock,
            Entity::Application,
            &app,
            "system",
            &columns,
            &json!({}),
        )
        .unwrap();
        let last = (state != "submitting").then_some(state);
        for to in TO_SUBMIT.into_iter().chain(last) {
            transition(conn, clock, Entity::Application, &app, to, None, "system", None).unwrap();
        }
        if state == "submit_unknown" {
            self.fx().plan(&key, "apply", &json!({})).unwrap();
            self.fx().mark(&key, "unknown").unwrap();
        }
        app
    }

    fn fx(&self) -> SideEffects<'_> {
        SideEffects {
            conn: &self.conn,
            clock: &self.clock,
            run_id: None,
        }
    }

    fn queue(&self) -> Queue<'_> {
        Queue {
            conn: &self.conn,
            clock: &self.clock,
            cfg: &self.cfg.settings.queue,
        }
    }

    fn mail(&self, raw: &str, thread: &str) {
        self.gmail.inbox.borrow_mut().push(Fetched {
            raw: raw.as_bytes().to_vec(),
            thread: Some(thread.into()),
        });
    }

    fn with<T>(&self, f: impl FnOnce(&Inbox) -> T) -> T {
        let (conn, clock, cfg) = (&self.conn, &self.clock, &self.cfg);
        let none = FakeTransport::default();
        let http = HttpCfg {
            user_agent: "jobpipe".into(),
            min_interval: Duration::ZERO,
            host_intervals: HashMap::new(),
            timeout: Duration::from_secs(1),
            respect_robots: true,
            retries: 0,
        };
        let http = Http::with_sleep(&none, http, |_| {});
        let today = local(clock.now(), TZ).unwrap().date();
        let collector = Collector::new(conn, clock, cfg, &http, &self.chat, today).unwrap();
        let router = self.model.as_ref().map(|m| Router {
            sleep: |_| {},
            ..Router::new(cfg, conn, clock, m)
        });
        f(&Inbox {
            conn,
            clock,
            cfg,
            kb: Some(&self.kb),
            router: router.as_ref(),
            notifier: &self.chat,
            queue: &self.queue(),
            calendar: &BusyCalendar::new(&self.web),
            collector: Some(&collector),
        })
    }

    fn run(&self) -> Outcome {
        self.with(|ib| ib.run(Some(&|| Ok(Box::new(&self.gmail)))))
            .unwrap()
    }

    /// Runs the waiting tasks of the inbox once. Returns how many there were.
    fn tasks(&self) -> usize {
        let sql = "SELECT id, type, payload_json FROM tasks WHERE status = 'pending' AND type LIKE 'inbox.%'";
        let mut q = self.conn.prepare(sql).unwrap();
        let tasks: Vec<(i64, String, String)> = q
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for (id, kind, payload) in &tasks {
            let payload: Value = serde_json::from_str(payload).unwrap();
            let conv = payload["conv_id"].as_str().unwrap_or("");
            match kind.as_str() {
                inbox::PROCESS => {
                    self.with(|ib| ib.process(100)).unwrap();
                }
                inbox::REPLY => assert!(self.with(|ib| ib.redraft(conv)).unwrap()),
                _ => self.put(conv, payload["key"].as_str().unwrap()),
            }
            let sql = "UPDATE tasks SET status = 'done' WHERE id = ?";
            self.conn.execute(sql, [id]).unwrap();
        }
        tasks.len()
    }

    fn put(&self, conv: &str, key: &str) {
        let connect = || Ok(Box::new(&self.gmail) as Box<dyn Mailbox>);
        let guard = || control::guard(&self.conn);
        let (conn, clock, cfg, kb, fx) = (&self.conn, &self.clock, &self.cfg, Some(&self.kb), self.fx());
        inbox::put_draft(conn, clock, cfg, kb, &self.chat, &fx, &connect, &guard, conv, key).unwrap();
    }

    fn tap(&self, action: &str, rowid: i64) -> String {
        inbox::message_decision(&self.conn, &self.clock, &self.queue(), action, rowid, &self.cfg).unwrap()
    }

    fn fill(&self, text: &str) -> (String, Option<Buttons>) {
        inbox::fill_next(&self.conn, &self.clock, text).unwrap()
    }

    fn pending(&self) -> bool {
        inbox::fill_pending(&self.conn, &self.clock).unwrap()
    }

    fn whatsapp(&self, raw: &str) -> String {
        inbox::whatsapp_inbound(&self.conn, &self.clock, &self.cfg, &self.queue(), raw).unwrap()
    }

    fn remind(&self) -> usize {
        remind(&self.conn, &self.clock, TZ, &self.chat).unwrap()
    }

    fn text(&self, sql: &str) -> String {
        self.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn state(&self, app: &str) -> String {
        self.text(&format!("SELECT state FROM applications WHERE id = '{app}'"))
    }

    /// (rowid, id, state) of the conversation of a thread.
    fn conv(&self, thread: &str) -> (i64, String, String) {
        let sql = "SELECT rowid, id, state FROM conversations WHERE id = \
                   (SELECT conversation_id FROM messages WHERE thread_key = ?)";
        self.conn
            .query_row(sql, [thread], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
    }
}

// --- test_inbox_flow.py

#[test]
fn a_full_round() {
    let e = Env::new();
    let acme = e.app("acme", "Acme", "C++ Engineer", "DE", "submit_unknown");
    let beta = e.app("beta", "Beta Corp", "Backend Engineer", "DE", "applied");
    let gamma = e.app("gamma", "Gamma", "Backend Developer", "KZ", "applied");
    for (name, thread) in [
        ("ack_greenhouse", "T1"),
        ("screening", "T2"),
        ("rejection", "T3"),
        ("invite_ru", "T4"),
        ("hh_alert", "T5"),
        ("personal", "T6"),
    ] {
        e.mail(&fixture(&format!("{name}.eml")), thread);
    }
    let res = e.run();

    // the personal mail is not stored
    assert_eq!((res.fetched, res.stored, res.skipped), (6, 5, 1));
    assert_eq!(
        e.count("SELECT COUNT(*) FROM messages WHERE subject LIKE 'Dinner%'"),
        0
    );
    let categories = json!({"ack": 1, "screening_question": 1, "rejection": 1, "invite": 1, "job_alert": 1});
    assert_eq!(json!(res.categories), categories);

    // the ack confirmed the unknown submit, the questions moved it on
    assert_eq!(e.state(&acme), "screening");
    assert_eq!(e.fx().status("apply:acme").unwrap().as_deref(), Some("done"));
    assert_eq!(e.state(&beta), "rejected");
    assert_eq!(e.state(&gamma), "interview");

    let jobs = e.text(
        "SELECT group_concat(id || '=' || company, ' ') FROM (SELECT * FROM jobs WHERE source = 'hh_email' ORDER BY id)",
    );
    assert_eq!(
        jobs,
        "hh_email:100000001=Delta Systems hh_email:100000002=Epsilon Trading"
    );

    assert_eq!(res.drafts, 2);
    let cards = e.chat.cards();
    assert_eq!(cards.len(), 2);
    let (card, buttons) = cards.iter().find(|(t, _)| t.contains("Acme")).unwrap();
    assert!(card.contains(SALARY));
    assert!(card.contains("Two weeks after signing the offer."));
    assert!(card.contains("I would need visa sponsorship")); // the job is in Germany
    let (other, _) = cards.iter().find(|(t, _)| t.contains("Gamma")).unwrap();
    assert!(other.contains("Здравствуйте, Мария!") && other.contains(SLOT_HOLE));
    assert!(
        !e.chat.said("отказ"),
        "rejections go to the digest, not one by one"
    );

    let (rowid, id, state) = e.conv("T2");
    assert_eq!(state, "draft_ready");
    let ok = ("📥 В черновики Gmail".to_owned(), format!("m:ok:{rowid}"));
    assert_eq!(buttons[0][0], ok);

    // one draft in Gmail, in the thread
    assert!(e.tap("ok", rowid).contains("Gmail"));
    assert_eq!(e.conv("T2").2, "approved");
    assert!(e.tap("ok", rowid).contains("устарел"), "a double tap");
    assert_eq!(e.tasks(), 1);
    let draft = e.gmail.drafts.borrow()[0].clone();
    assert!(draft.contains("In-Reply-To: <scr-1@acme.example>\r\n"));
    assert!(draft.contains("To: jane@acme.example\r\n"));
    assert!(draft.contains("From: Alex Example <alex@example.com>\r\n"));
    assert_eq!(e.tasks(), 0);
    e.put(&id, &format!("draft:{id}:1")); // a stray second task
    assert_eq!(e.gmail.drafts.borrow().len(), 1, "the key holds");

    // the owner fills the placeholder and sends it: an edited draft
    let body = e
        .text("SELECT json_extract(data_json, '$.draft.text') FROM conversations WHERE state = 'approved'")
        .replace(SALARY, "My expectation is 5000 EUR gross.");
    e.gmail.sent.borrow_mut().push(Fetched {
        raw: fixture("owner_reply.eml")
            .replace("BODY_PLACEHOLDER", &body)
            .into_bytes(),
        thread: Some("T2".into()),
    });
    e.run();
    assert_eq!(e.conv("T2").2, "waiting");
    assert_eq!(inbox::clean_approvals(&e.conn).unwrap(), (0, 1));

    // a new mail in the thread opens it again
    let next = fixture("screening.eml")
        .replace("<scr-1@acme.example>", "<scr-2@acme.example>")
        .replace(
            "What is your notice period?",
            "Could you also share your GitHub profile?",
        );
    e.mail(&next, "T2");
    e.run();
    assert_eq!(e.conv("T2").2, "draft_ready");
    assert_eq!(e.state(&acme), "screening", "never backwards");
}

#[test]
fn a_draft_is_made_again_or_declined() {
    let e = Env::acme();
    e.mail(&fixture("screening.eml"), "T2");
    e.run();
    let (rowid, ..) = e.conv("T2");
    assert!(e.tap("redo", rowid).contains("Переделаю"));
    assert_eq!(e.conv("T2").2, "triaged");
    assert_eq!(e.tasks(), 1);
    assert_eq!(e.conv("T2").2, "draft_ready");
    assert_eq!(
        e.count("SELECT json_extract(data_json, '$.drafts') FROM conversations"),
        2
    );
    assert!(e.tap("no", rowid).contains("без ответа"));
    assert_eq!(e.conv("T2").2, "waiting");
}

#[test]
fn a_failed_append_is_unknown_and_never_tried_again() {
    let e = Env::acme();
    e.mail(&fixture("screening.eml"), "T2");
    e.run();
    let (rowid, id, _) = e.conv("T2");
    e.tap("ok", rowid);
    e.gmail.broken.set(true);
    e.tasks();
    let key = format!("draft:{id}:1");
    assert_eq!(e.fx().status(&key).unwrap().as_deref(), Some("unknown"));
    assert!(e.chat.said("мог не создаться"));
    e.gmail.broken.set(false);
    e.put(&id, &key);
    assert!(e.gmail.drafts.borrow().is_empty());
}

#[test]
fn a_draft_that_fails_the_truth_gate_cannot_be_approved() {
    let mut e = Env::acme();
    let triage = json!({"category": "screening_question", "questions": ["What is your notice period?"]});
    e.model = Some(Model {
        triage: triage.to_string(),
        replies: list(&["Hello Jane, I led 40 engineers at Google."]),
        ..Model::default()
    });
    e.mail(&fixture("screening.eml"), "T2");
    e.run();
    let (card, buttons) = &e.chat.cards()[0];
    assert!(card.contains("⛔ Проверка правды"));
    assert!(!has(buttons, "m:ok"));
    assert!(e.tap("ok", e.conv("T2").0).contains("нельзя одобрить"));
}

#[test]
fn a_noreply_sender_gets_a_draft_to_copy() {
    let e = Env::acme();
    e.mail(
        &fixture("screening.eml").replace("jane@acme.example", "no-reply@acme.example"),
        "T9",
    );
    e.run();
    assert!(!has(&e.chat.cards()[0].1, "m:ok"));
    assert!(e.chat.said("no-reply"));
}

#[test]
fn silence_is_ghosting_and_a_paused_run_does_nothing() {
    let e = Env::new();
    let acme = e.app("acme", "Acme", "C++ Engineer", "DE", "submit_unknown");
    let beta = e.app("beta", "Beta Corp", "Backend Engineer", "DE", "applied");
    e.app("gamma", "Gamma", "Backend Developer", "KZ", "applied");
    e.clock.advance(22 * DAY);
    assert_eq!(e.run().ghosted, 2);
    assert_eq!(e.state(&beta), "ghosted");
    assert_eq!(e.state(&acme), "submit_unknown", "it was not applied");
    e.mail(&fixture("rejection.eml"), "T3"); // late
    e.run();
    assert_eq!(e.state(&beta), "rejected");
    control::set_flag(&e.conn, &e.clock, "paused", "1", "owner").unwrap();
    e.mail(&fixture("screening.eml"), "T2");
    assert_eq!(e.run(), Outcome::default());
}

#[test]
fn a_company_with_two_applications_is_ambiguous_until_the_title_decides() {
    let e = Env::acme();
    e.app("acme2", "Acme", "Data Engineer", "DE", "applied");
    let mut m = mail("screening.eml");
    let link = |m: &InMessage| inbox::link_application(&e.conn, m).unwrap();
    assert_eq!(link(&m), (Some("app:acme".into()), false));
    m.subject = "Your application at Acme".into();
    m.text = "Hello, a few questions?".into();
    assert!(link(&m).1);
}

#[test]
fn a_telegram_chat_from_the_question_to_the_sent_answer() {
    let e = Env::new();
    let say = |id: u32, text: &str, outgoing: bool| {
        let mut m = InMessage {
            channel: "telegram".into(),
            ext_id: format!("4242:{id}"),
            ts: iso(e.clock.now()),
            from_addr: "@olga_hr".into(),
            from_name: "Olga".into(),
            text: text.into(),
            thread_key: Some("4242".into()),
            outgoing,
            ..InMessage::default()
        };
        let owner = inbox::owner_addresses(&e.cfg, Some(&e.kb));
        let id = inbox::store(&e.conn, &e.clock, &e.cfg, &mut m, &owner, true).unwrap();
        e.with(|ib| ib.process(100)).unwrap();
        id.is_some()
    };
    let hi = "Hi! We have a C++ role at Zeta Labs. What is your notice period?";
    assert!(say(1, hi, false));
    assert!(!say(1, "duplicate", false));
    let (rowid, id, state) = e.conv("4242");
    assert_eq!(state, "draft_ready");
    assert_eq!(e.chat.cards()[0].1[0][0].0, "📝 Черновиком в Telegram");
    e.tap("ok", rowid);
    assert_eq!(e.tasks(), 0, "the draft is not for the VM");
    let task = "SELECT type || ' ' || idempotency_key || ' ' || status FROM tasks";
    assert_eq!(e.text(task), format!("{} draft:{id}:1 pending", inbox::TG_DRAFT));
    let text = e.text("SELECT json_extract(data_json, '$.draft.text') FROM conversations");
    assert!(text.contains("Two weeks after signing the offer."));
    // the owner's own message closes the loop
    assert!(say(2, &text, true));
    assert_eq!(e.conv("4242").2, "waiting");
    assert_eq!(inbox::clean_approvals(&e.conn).unwrap(), (1, 1));
}

#[test]
fn unedited_means_no_placeholder_and_almost_the_same_text() {
    assert!(inbox::is_clean("Hello Jane,\nThanks!", "Hello  Jane, thanks!"));
    assert!(!inbox::is_clean("Hi [[ВПИШИ: x]]", "Hi 5"));
    let sent = "Hello Jane, Tuesday is better for me.";
    assert!(!inbox::is_clean("Hello Jane, I can talk on Monday.", sent));
}

#[test]
fn notifications_of_a_platform_are_not_passed_on() {
    let e = Env::acme();
    let text = "An employer viewed your resume for the vacancy Backend Developer.";
    e.mail(
        &letter(
            "hh.ru <noreply@hh.ru>",
            "Your resume was viewed",
            "n1@hh.ru",
            text,
        ),
        "TH",
    );
    assert_eq!(e.run().categories["other"], 1);
    assert!(!e.chat.said("не разобрал"));
}

#[test]
fn a_linkedin_alert_becomes_postings() {
    let e = Env::acme();
    let text = format!(
        "Your job alert for c++ developer in Netherlands\n\n\
         Senior C++ Engineer\nAcme Trading\nAmsterdam, North Holland, Netherlands\n\
         View job: https://www.linkedin.com/comm/jobs/view/4490224835/?trackingId=AAAA&trk={}\n\n\
         Low Latency Developer (Remote)\nBeta Labs\nNetherlands\n\
         View job: https://www.linkedin.com/comm/jobs/view/4490222951/?trackingId=CCCC\n",
        "x".repeat(900)
    );
    let from = "LinkedIn Job Alerts <jobalerts-noreply@linkedin.com>";
    e.mail(
        &letter(from, "2 new jobs for c++ developer", "li-1@linkedin.com", &text),
        "TL",
    );
    assert_eq!(e.run().categories["job_alert"], 1);
    let first = "SELECT company || '|' || title || '|' || location || '|' || url FROM jobs \
                 WHERE id = 'linkedin_email:4490224835'";
    assert_eq!(
        e.text(first),
        "Acme Trading|Senior C++ Engineer|Amsterdam, North Holland, Netherlands|\
         https://www.linkedin.com/jobs/view/4490224835/"
    );
    assert_eq!(
        e.count("SELECT COUNT(*) FROM jobs WHERE id = 'linkedin_email:4490222951'"),
        1
    );
    assert!(!e.text("SELECT body FROM messages").contains("trackingId"));
}

#[test]
fn a_lookalike_of_linkedin_is_not_linkedin() {
    let fake = InMessage {
        from_addr: "jobs@notlinkedin.com".into(),
        text: "Job\nCo\nCity\nView job: https://www.linkedin.com/jobs/view/1/".into(),
        ..InMessage::default()
    };
    assert_eq!(inbox::alert_postings(&fake).len(), 0);
}

// --- the replies of test_triage_reply.py

const QUESTIONS: [&str; 3] = [
    "What are your salary expectations?",
    "What is your notice period?",
    "Will you now or in the future require visa sponsorship?",
];

#[test]
fn sensitive_questions_get_the_owners_words_or_a_placeholder() {
    let (kb, policy) = (example_kb(), Policy::default());
    let ask = |q: &[&str], country, lang| reply::answers_for(&list(q), &kb, &policy, country, lang);
    let a = ask(&QUESTIONS, Some("DE"), "en");
    let fixed: HashMap<_, _> = a.fixed.into_iter().collect();
    assert_eq!(fixed[QUESTIONS[1]], "Two weeks after signing the offer.");
    assert_eq!(
        fixed[QUESTIONS[2]],
        "I would need visa sponsorship to work in this location."
    );
    assert!(!fixed.contains_key(QUESTIONS[0]));
    assert_eq!(a.holes, [SALARY]);
    for topic in ["compensation", "notice_period", "visa"] {
        assert!(a.topics.contains(topic));
    }
    assert!(a.keep.is_empty(), "the salary is asked every time");
    let kz = ask(&QUESTIONS[2..], Some("KZ"), "ru");
    assert_eq!(
        kz.fixed[0].1,
        "Виза или спонсорство для работы в этой стране мне не нужны."
    );
    let unknown = ask(&QUESTIONS[2..], None, "en");
    assert_eq!(unknown.holes, ["[[ВПИШИ: виза/разрешение на работу]]"]);
}

/// A draft for screening.eml. Without replies there is no LLM. Returns the prompts, too.
fn draft(replies: &[&str]) -> (Draft, Vec<String>) {
    let mut e = Env::new();
    e.model = Some(Model {
        replies: list(replies),
        ..Model::default()
    });
    let (m, questions) = (mail("screening.eml"), list(&QUESTIONS));
    let about = Incoming {
        message: &m.text,
        subject: &m.subject,
        to_name: "Jane Recruiter",
        category: "screening_question",
        questions: &questions,
        topics: &BTreeSet::new(),
        company: Some("Acme"),
        job_title: Some("C++ Engineer"),
        job_country: Some("DE"),
        slots: &[],
    };
    let d = e.with(|ib| {
        let router = ib.router.filter(|_| !replies.is_empty());
        reply::build(&e.kb, &e.cfg.policy, router, &about, date(2026, 11, 26)).unwrap()
    });
    let asked = e.model.take().unwrap().prompts.take();
    (d, asked)
}

#[test]
fn a_draft_keeps_the_fixed_answers_when_the_llm_drops_them() {
    let (d, asked) = draft(&[
        "Hello Jane,\n\nThank you for reaching out about the C++ Engineer role at Acme.\n\nBest regards,\nAlex Example",
    ]);
    assert!(d.generated && d.ok());
    assert!(d.text.contains(SALARY));
    assert!(
        d.text.find("Two weeks after signing the offer.").unwrap() < d.text.find("Best regards").unwrap(),
        "above the signature"
    );
    assert!(asked[0].contains(SALARY));
}

#[test]
fn an_invented_claim_gets_one_more_try() {
    let bad = "Hello Jane,\n\nI have 9 years of Rust at Google.\n\nBest regards,\nAlex Example";
    let (d, asked) = draft(&[bad]);
    assert!(!d.ok());
    assert_eq!(asked.len(), 2);
    assert!(asked[1].contains("DO NOT mention"));
    let good = "Hello Jane,\n\nThank you for the questions.\n\nBest regards,\nAlex Example";
    assert!(draft(&[bad, good]).0.ok());
}

/// invite_ru.eml with no LLM that answers.
fn invite(router: Option<&Router>, questions: &[&str], slots: &[&str]) -> Draft {
    let m = mail("invite_ru.eml");
    let about = Incoming {
        message: &m.text,
        subject: &m.subject,
        to_name: "Мария",
        category: "invite",
        questions: &list(questions),
        topics: &BTreeSet::new(),
        company: Some("Gamma"),
        job_title: Some("Backend Developer"),
        job_country: Some("KZ"),
        slots: &list(slots),
    };
    let today = date(2026, 11, 26);
    reply::build(&example_kb(), &Policy::default(), router, &about, today).unwrap()
}

#[test]
fn without_an_llm_there_is_a_template() {
    let (d, _) = draft(&[]);
    assert!(!d.generated && d.ok() && d.text.starts_with("Hello Jane,"));
    let mut e = Env::new();
    e.model = Some(Model::default()); // answers nothing
    let when = "Когда вам удобно созвониться на этой неделе?";
    let d = e.with(|ib| invite(ib.router, &[when], &[]));
    assert!(d.lang == "ru" && d.text.starts_with("Здравствуйте, Мария!"));
    assert_eq!(d.placeholders, [SLOT_HOLE]);
    assert!(d.text.contains("С уважением,\nAlex Example"));
    assert!(d.notes.iter().any(|n| n.contains("LLM недоступен")));
}

#[test]
fn a_mailbox_of_a_team_has_no_first_name() {
    assert_eq!(reply::first_name("Jane Recruiter"), "Jane");
    assert_eq!(reply::first_name("Acme Talent Team"), "");
    assert_eq!(reply::first_name("no-reply"), "");
}

// --- test_s7.py

#[test]
fn free_times_take_the_place_of_the_placeholder() {
    let d = invite(None, &[], &["Пт 27 ноя 14:00–15:00 Алматы"]);
    assert!(d.placeholders.is_empty() && d.ok());
    let want = "Мне удобно в любое из этих окон:\n- Пт 27 ноя 14:00–15:00 Алматы";
    assert!(d.text.contains(want));
}

#[test]
fn an_interview_is_recorded_and_reminded_of_once() {
    let e = Env::acme();
    e.mail(&fixture("invite_ics.eml"), "T1");
    e.run();
    assert_eq!(e.state("app:acme"), "interview");
    assert!(e.chat.said("14:00 (Алматы)") && e.chat.said("https://meet.google.com/"));
    let stale = e.text("SELECT data_json FROM conversations");
    e.clock.advance(4 * DAY + 4 * HOUR); // 23 hours before
    control::set_flag(&e.conn, &e.clock, "paused", "1", "owner").unwrap();
    assert_eq!(e.remind(), 0, "paused");
    control::set_flag(&e.conn, &e.clock, "paused", "0", "owner").unwrap();
    assert_eq!(e.remind(), 1, "not lost");
    assert!(e.chat.last().contains("завтра"));
    assert_eq!(e.remind(), 0);
    // a second run that read the row before the first
    e.conn
        .execute("UPDATE conversations SET data_json = ?", [stale])
        .unwrap();
    assert_eq!(e.remind(), 0, "the key holds");
    e.clock.advance(22 * HOUR + 15 * 60); // 45 minutes before
    assert_eq!(e.remind(), 1);
    assert!(e.chat.last().contains("через час") && e.chat.last().contains("C++ Engineer"));
    e.clock.advance(2 * HOUR);
    assert_eq!(e.remind(), 0);
}

#[test]
fn the_draft_for_an_invitation_offers_free_times() {
    let mut e = Env::acme();
    let ics = fixture("busy.ics");
    e.web = FakeTransport::default().on("cal.example", 200, "text/calendar", ics.as_bytes());
    let text = "We would like to invite you to an interview. Or book here: https://calendly.com/acme/45";
    e.mail(
        &letter(
            "Jane <jane@acme.example>",
            "Acme C++ Engineer",
            "i2@acme.example",
            text,
        ),
        "T2",
    );
    e.run();
    let (card, _) = &e.chat.cards()[0];
    assert!(card.contains("I am available at any of these times:") && card.contains("(Berlin)"));
    assert!(card.contains("📅 Ссылка для записи") && card.contains("calendly.com/acme/45"));
    assert!(!card.contains(SLOT_HOLE));
}

#[test]
fn a_pasted_whatsapp_message_ends_in_a_link() {
    let e = Env::acme();
    assert!(e.whatsapp("+7 701 123 45 67").contains("Формат"));
    let raw = "+7 701 123 45 67 Olga\nHi! Acme here about the C++ Engineer role. What is your notice period?";
    assert!(e.whatsapp(raw).contains("Принял"));
    assert!(e.whatsapp(raw).contains("уже было"));
    assert_eq!(e.tasks(), 1);
    let linked = "SELECT channel || ' ' || application_id FROM conversations";
    assert_eq!(e.text(linked), "whatsapp app:acme");
    assert_eq!(e.chat.cards()[0].1[0][0].0, "💬 Ссылка для WhatsApp");
    let said = e.tap("ok", e.count("SELECT rowid FROM conversations"));
    assert!(said.contains("https://wa.me/77011234567?text=") && said.contains("Two%20weeks"));
    assert_eq!(e.text("SELECT state FROM conversations"), "waiting");
    assert_eq!(e.state("app:acme"), "screening");
}

#[test]
fn a_placeholder_is_filled_from_telegram() {
    let e = Env::acme();
    e.mail(&fixture("screening.eml"), "T3");
    e.run();
    let (rowid, ..) = e.conv("T3");
    assert!(has(&e.chat.cards()[0].1, &format!("m:fill:{rowid}")));
    let (mut text, mut buttons) = (String::new(), None);
    while !text.contains("Всё заполнено") {
        let asked = e.tap("fill", rowid);
        assert!(e.pending());
        let salary = asked.contains("зарплатные ожидания");
        assert!(salary || asked.contains("удобное время"));
        (text, buttons) = e.fill(if salary {
            "5000 EUR gross per month."
        } else {
            "Tuesday afternoon works."
        });
    }
    assert!(text.contains("5000 EUR gross per month.") && !e.pending());
    assert!(!has(&buttons.unwrap(), "m:fill"));
    e.tap("ok", rowid);
    e.tasks();
    assert!(e.gmail.drafts.borrow()[0].contains("5000 EUR gross per month."));
}

#[test]
fn a_filled_answer_can_be_kept() {
    let e = Env::acme();
    let kb_dir = e.cfg.home.join("kb");
    std::fs::create_dir_all(&kb_dir).unwrap();
    for file in std::fs::read_dir(repo("config.example/kb")).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), kb_dir.join(file.file_name())).unwrap();
    }
    let question = "Why are you leaving your current job?";
    e.mail(
        &letter(
            "Jane <jane@acme.example>",
            "Acme C++ Engineer",
            "k1@acme.example",
            question,
        ),
        "T9",
    );
    e.run();
    let (rowid, ..) = e.conv("T9");
    assert_eq!(e.tap("save", rowid), "Запоминать нечего.");
    assert!(e.tap("fill", rowid).contains("причина ухода"));
    let answer = "I want to work closer to the hardware.";
    assert!(has(&e.fill(answer).1.unwrap(), &format!("m:save:{rowid}")));
    assert!(e.tap("save", rowid).contains("💾 Запомнил"));
    assert_eq!(e.tap("save", rowid), "Запоминать нечего.");
    let kb = kb::load(&kb_dir).unwrap();
    assert_eq!(kb.answer_for(question).unwrap().answer, answer);
    assert_eq!(e.conv("T9").2, "draft_ready", "the draft still waits");
}

#[test]
fn a_request_to_fill_expires() {
    let e = Env::acme();
    e.mail(&fixture("screening.eml"), "T3");
    e.run();
    e.tap("fill", e.conv("T3").0);
    assert!(e.pending());
    e.clock.advance(11 * 60);
    assert!(!e.pending());
    assert!(e.fill("late text").0.contains("истёк"));
}

// --- test_email_apply.py

#[derive(Default)]
struct Smtp {
    sent: RefCell<Vec<Outgoing>>,
    fails: Option<fn(String) -> SendError>,
}

impl Outbox for &Smtp {
    fn send(&mut self, mail: &Outgoing) -> Result<Vec<String>, SendError> {
        if let Some(fails) = self.fails {
            return Err(fails("connection reset".into()));
        }
        self.sent.borrow_mut().push(mail.clone());
        Ok(Vec::new())
    }
}

/// An application by e-mail that is ready to go: its key is reserved.
fn by_mail(e: &Env, id: &str) -> String {
    let app = e.app(id, &format!("Acme {id}"), "C++ Engineer", "DE", "submitting");
    let extra = json!({"extra": {"apply_email": "jobs@acme.example", "email_plain": true}}).to_string();
    let job = "UPDATE jobs SET source = 'hn', url = 'https://news.ycombinator.com/item?id=1', data_json = ? WHERE id = ?";
    e.conn.execute(job, [extra, format!("gh:{id}")]).unwrap();
    let dir = std::env::temp_dir();
    let (cv, text) = (
        dir.join(format!("jobpipe-cv-{id}.pdf")),
        dir.join(format!("jobpipe-{id}.txt")),
    );
    std::fs::write(&cv, b"%PDF-1.4 fake").unwrap();
    std::fs::write(&text, "I would like to join Acme.").unwrap();
    let files = json!({"artifacts": {"pdf": cv, "letter": text}}).to_string();
    let sql = "UPDATE applications SET data_json = ? WHERE id = ?";
    e.conn.execute(sql, [&files, &app]).unwrap();
    e.fx().plan(&format!("apply:{id}"), "submit", &json!({})).unwrap();
    app
}

fn send(e: &Env, smtp: &Smtp, app: &str) -> Sent {
    let connect = || Ok(Box::new(smtp) as Box<dyn Outbox>);
    let guard = || control::guard(&e.conn);
    let (fx, from) = (e.fx(), "me@example.com");
    email_apply::send(
        &e.conn,
        &e.clock,
        Some(&e.kb),
        &e.chat,
        &connect,
        &fx,
        app,
        from,
        &guard,
    )
    .unwrap()
}

#[test]
fn one_letter_with_the_cv() {
    let e = Env::new();
    let app = by_mail(&e, "one");
    let smtp = Smtp::default();
    assert_eq!(send(&e, &smtp, &app), Sent::Applied);
    assert_eq!(e.state(&app), "applied");
    assert_eq!(send(&e, &smtp, &app), Sent::Skipped);
    let sent = smtp.sent.borrow();
    assert_eq!(sent.len(), 1, "never twice");
    assert_eq!(sent[0].to, ["jobs@acme.example"]);
    let raw = String::from_utf8(sent[0].raw.clone()).unwrap();
    let subject = raw.lines().find(|l| l.starts_with("Subject:")).unwrap();
    assert!(subject.contains("Hacker News"));
    assert_eq!(raw.matches("Content-Type: application/pdf").count(), 1);
    assert!(raw.contains("I would like to join Acme."));
}

#[test]
fn an_address_is_written_to_once_and_a_lost_mail_is_not_sent_again() {
    for (id, fails) in [
        ("lost", SendError::Unknown as fn(String) -> SendError),
        ("refused", SendError::NotSent),
    ] {
        let e = Env::new();
        let (a, b) = (by_mail(&e, id), by_mail(&e, &format!("{id}2")));
        let broken = Smtp {
            fails: Some(fails),
            ..Smtp::default()
        };
        assert_eq!(send(&e, &broken, &a), Sent::Unknown);
        assert_eq!(e.state(&a), "submit_unknown");
        let smtp = Smtp::default();
        assert_eq!(send(&e, &smtp, &a), Sent::Skipped);
        assert_eq!(send(&e, &smtp, &b), Sent::Failed, "the same address");
        assert_eq!(e.state(&b), "apply_failed");
        assert!(smtp.sent.borrow().is_empty());
    }
}

#[test]
fn without_a_knowledge_base_the_application_is_released() {
    let e = Env::new();
    let app = by_mail(&e, "nokb");
    let smtp = Smtp::default();
    let connect = || Ok(Box::new(&smtp) as Box<dyn Outbox>);
    let guard = || control::guard(&e.conn);
    let fx = e.fx();
    let from = "";
    let sent = email_apply::send(
        &e.conn, &e.clock, None, &e.chat, &connect, &fx, &app, from, &guard,
    );
    assert_eq!(sent.unwrap(), Sent::Failed);
    assert_eq!(e.state(&app), "apply_failed");
    assert!(smtp.sent.borrow().is_empty());
}

#[test]
fn nothing_is_sent_while_paused() {
    let e = Env::new();
    let app = by_mail(&e, "paused");
    control::set_flag(&e.conn, &e.clock, "paused", "1", "owner").unwrap();
    let smtp = Smtp::default();
    let connect = || Ok(Box::new(&smtp) as Box<dyn Outbox>);
    let guard = || control::guard(&e.conn);
    let fx = e.fx();
    let from = "me@example.com";
    let sent = email_apply::send(
        &e.conn,
        &e.clock,
        Some(&e.kb),
        &e.chat,
        &connect,
        &fx,
        &app,
        from,
        &guard,
    );
    assert!(sent.is_err() && smtp.sent.borrow().is_empty());
    assert_eq!(e.state(&app), "submitting");
    assert_eq!(e.fx().status("email:jobs@acme.example").unwrap(), None);
}
