//! The Python tests of the tailoring step (`test_tailor.py`); those of the knowledge base, the truth gate and the
//! rendering stand with their modules.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::Path;

use jobpipe_apply::cards::handle_app_action;
use jobpipe_apply::kb::{self, Kb};
use jobpipe_apply::tailor::{self, PlanBullet, Requirement, TailorPlan, TailorResult};
use jobpipe_core::clock::FakeClock;
use jobpipe_core::config::{Config, Policy, Secrets, example};
use jobpipe_core::control::set_flag;
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::http::{Request, Response, Transport};
use jobpipe_core::notifier::Recording;
use jobpipe_services::llm::Router;
use rusqlite::Connection;
use serde_json::{Value, json};

const KB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../config.example/kb");
const GOOD_LETTER: &str = "I would like to join IMC as a C++ Engineer. At SearchCo I cut ranking p99 latency by 35%. \
                           I have not used Rust in production yet.";
const BAD_LETTER: &str = "I spent 9 years at Google building Rust systems that served 10 billion users.";

/// Gives the plan to the task that asks for one and the letters in turn; without them, HTTP 400.
struct Llm {
    plan: Option<TailorPlan>,
    letters: RefCell<VecDeque<&'static str>>,
    seen: RefCell<Vec<(&'static str, String)>>,
}

impl Transport for Llm {
    fn send(&self, r: &Request) -> Result<Response, String> {
        let asked = r.body.unwrap()["messages"].to_string();
        let task = if asked.contains("\\\"letter\\\"") {
            "letter"
        } else {
            "plan"
        };
        self.seen.borrow_mut().push((task, asked));
        let reply = match task {
            "plan" => self.plan.as_ref().map(|p| json!(p)),
            _ => self
                .letters
                .borrow_mut()
                .pop_front()
                .map(|l| json!({"letter": l})),
        };
        let (status, body) = match reply {
            Some(r) => (200, json!({"choices": [{"message": {"content": r.to_string()}}]})),
            None => (400, json!({"error": {"message": "down"}})),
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

fn llm(plan: Option<TailorPlan>, letters: &[&'static str]) -> Llm {
    Llm {
        plan,
        letters: RefCell::new(letters.iter().copied().collect()),
        seen: RefCell::default(),
    }
}

fn bullet(id: &str, phrasing: i64) -> PlanBullet {
    PlanBullet {
        fact_id: id.into(),
        phrasing,
    }
}

fn good_plan() -> TailorPlan {
    TailorPlan {
        variant: "hft".into(),
        summary: "C++ engineer who cut ranking p99 latency by 35%.".into(),
        bullets: ["searchco-latency", "searchco-index", "lab-sim"]
            .map(|id| bullet(id, 0))
            .into(),
        skills_order: vec!["C++".into()],
        requirements: vec![Requirement {
            requirement: "low latency C++".into(),
            fact_ids: vec!["searchco-latency".into()],
        }],
        gaps: vec!["Rust".into()],
    }
}

struct Env {
    conn: Connection,
    clock: FakeClock,
    cfg: Config,
    kb: Kb,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.cfg.home);
    }
}

fn env(name: &str) -> Env {
    let mut cfg = example();
    cfg.home = std::env::temp_dir().join(format!("jobpipe-t-{name}-{}", std::process::id()));
    cfg.db_path = cfg.home.join("data").join("t.db");
    cfg.policy = Policy::default();
    cfg.secrets = Secrets::new([("GEMINI_API_KEY".to_owned(), "k".to_owned())].into());
    cfg.llm.personal_on_training_providers = true;
    let conn = memory_db();
    let posting = json!({"description": "Low latency C++ for market making. Rust is a plus.", "lang": "en"});
    conn.execute(
        "INSERT INTO jobs(id, state, source, kind, company, title, url, data_json, created_at, updated_at) VALUES \
         ('gh:imc:1', 'shortlisted', 'greenhouse', 'ats', 'IMC', 'C++ Engineer', 'https://example.com/1', ?, '', '')",
        [posting.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO applications(id, job_id, state, idempotency_key, data_json, created_at, updated_at) VALUES \
         ('app:gh:imc:1', 'gh:imc:1', 'draft', 'apply:imc:gh:imc:1', '{\"manual\": false}', '', '')",
        [],
    )
    .unwrap();
    Env {
        conn,
        clock: FakeClock::new("2026-11-26T06:00:00Z"),
        cfg,
        kb: kb::load(Path::new(KB)).unwrap(),
    }
}

impl Env {
    fn run(&self, web: &Llm, chat: &Recording) -> Vec<TailorResult> {
        let log = memory_db(); // each run meets a fresh quota
        let mut router = Router::new(&self.cfg, &log, &self.clock, web);
        router.sleep = |_| ();
        tailor::run(&self.conn, &self.clock, &self.cfg, &self.kb, &router, chat, 10).unwrap()
    }

    fn one(&self, web: &Llm, chat: &Recording) -> TailorResult {
        let mut done = self.run(web, chat);
        assert_eq!(done.len(), 1);
        done.remove(0)
    }

    fn app(&self) -> (String, Value) {
        let sql = "SELECT state, data_json FROM applications";
        let (state, raw): (String, String) = self
            .conn
            .query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        (state, serde_json::from_str(&raw).unwrap())
    }
}

fn json_file(path: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn first_button(chat: &Recording) -> String {
    chat.buttons.borrow().last().unwrap()[0][0].1.clone()
}

#[test]
fn clean_plan_drops_unknown_and_falls_back() {
    let e = env("clean");
    let plan = TailorPlan {
        bullets: vec![bullet("nope", 0), bullet("lab-sim", 9)],
        skills_order: vec!["Go".into(), "Cobol".into()],
        ..TailorPlan::default()
    };
    let (plan, notes) = tailor::clean_plan(&e.kb, plan, "C++ low latency trading search engineer");
    assert!(plan.bullets.len() >= 3 && notes.iter().any(|n| n.contains("несуществующий")));
    assert!(plan.bullets.iter().all(|b| e.kb.fact(&b.fact_id).is_some()));
    assert_eq!(plan.skills_order, ["Go"]);
}

#[test]
fn fallback_plan_prefers_overlap() {
    let text = "Market making C++ low latency, order book, OpenMP";
    let plan = tailor::fallback_plan(&env("overlap").kb, text, 2);
    assert_eq!(plan.bullets[0].fact_id, "lab-sim");
}

#[test]
fn ready_with_artifacts_and_a_card() {
    let (e, chat) = (env("ready"), Recording::default());
    let done = e.one(&llm(Some(good_plan()), &[GOOD_LETTER]), &chat);
    let mut made: Vec<&str> = done.artifacts.keys().copied().collect();
    made.sort_unstable();
    assert!(done.ok);
    assert_eq!(made, ["letter", "plan", "tex"]);
    let (state, data) = e.app();
    let dir = e.cfg.data_dir().join("artifacts").join("app_gh_imc_1");
    assert_eq!(state, "ready");
    assert_eq!(data["artifacts"]["tex"], json!(dir.join("cv.tex")));
    assert_eq!(
        std::fs::read_to_string(dir.join("letter.txt")).unwrap(),
        GOOD_LETTER
    );
    let plan = json_file(&done.artifacts["plan"]);
    assert_eq!(plan["summary"], good_plan().summary);
    assert!(!plan["diff"].as_array().unwrap().is_empty());
    assert!(chat.files.borrow()[0].0.ends_with("cv.tex"));
    assert!(chat.messages.borrow().last().unwrap().contains("Письмо:"));
    assert!(first_button(&chat).starts_with("a:ok:"));
}

#[test]
fn an_application_left_in_tailoring_by_a_killed_run_is_taken_again() {
    let (e, chat) = (env("stuck"), Recording::default());
    let left = |at: &str| {
        let sql = "UPDATE applications SET state = 'tailoring', updated_at = ?";
        e.conn.execute(sql, [at]).unwrap();
    };
    left("2026-11-26T05:30:00.000000Z");
    assert!(e.run(&llm(Some(good_plan()), &[GOOD_LETTER]), &chat).is_empty()); // may still be running
    assert_eq!(e.app().0, "tailoring");
    left("2026-11-26T04:59:00.000000Z");
    assert!(e.one(&llm(Some(good_plan()), &[GOOD_LETTER]), &chat).ok);
    assert_eq!(e.app().0, "ready");
}

#[test]
fn an_unbacked_summary_is_replaced_by_the_headline() {
    let e = env("summary");
    let plan = TailorPlan {
        summary: "Ten years of Rust at Google.".into(),
        ..good_plan()
    };
    let done = e.one(&llm(Some(plan), &[GOOD_LETTER]), &Recording::default());
    assert!(done.ok && done.notes.iter().any(|n| n.contains("summary заменён")));
    assert_eq!(
        json_file(&done.artifacts["plan"])["summary"],
        e.kb.profile.headline
    );
}

#[test]
fn a_bad_letter_is_retried_then_blocked_and_not_picked_again() {
    let (e, chat) = (env("blocked"), Recording::default());
    let web = llm(Some(good_plan()), &[BAD_LETTER, BAD_LETTER]);
    let done = e.one(&web, &chat);
    assert!(!done.ok && done.blocked.iter().any(|b| b.contains("employer")));
    {
        let seen = web.seen.borrow();
        let asked: Vec<&String> = seen
            .iter()
            .filter(|(t, _)| *t == "letter")
            .map(|(_, a)| a)
            .collect();
        assert_eq!(asked.len(), 2);
        assert!(!asked[0].contains("DO NOT mention:") && asked[1].contains("DO NOT mention:"));
    }
    // the refused text is in no file and in no message
    let dir = e.cfg.data_dir().join("artifacts").join("app_gh_imc_1");
    for f in std::fs::read_dir(dir).unwrap() {
        assert!(
            !std::fs::read_to_string(f.unwrap().path())
                .unwrap()
                .contains(BAD_LETTER)
        );
    }
    assert!(!chat.messages.borrow().iter().any(|m| m.contains(BAD_LETTER)));
    let (state, data) = e.app();
    assert_eq!(state, "draft");
    assert!(!data["blocked"].as_array().unwrap().is_empty() && data["blocked_notified"] == true);
    assert!(chat.messages.borrow().last().unwrap().contains("Проверка правды"));
    assert!(first_button(&chat).starts_with("a:redo:"));
    assert_eq!(e.run(&llm(Some(good_plan()), &[GOOD_LETTER]), &chat), []);
}

#[test]
fn a_letter_is_fixed_on_the_retry() {
    let web = llm(Some(good_plan()), &[BAD_LETTER, GOOD_LETTER]);
    assert!(env("retry").one(&web, &Recording::default()).ok);
}

#[test]
fn without_an_llm_the_plan_is_deterministic_but_the_letter_waits() {
    let (e, chat) = (env("down"), Recording::default());
    assert_eq!(e.run(&llm(None, &[]), &chat), []); // quietly back to draft
    let (state, data) = e.app();
    assert_eq!(state, "draft");
    assert!(data.get("blocked").is_none() && chat.messages.borrow().is_empty());
    let done = e.one(&llm(None, &[GOOD_LETTER]), &chat);
    assert!(done.ok && done.notes.iter().any(|n| n.contains("детерминированный план")));
}

#[test]
fn the_buttons_of_the_card() {
    let e = env("buttons");
    e.one(&llm(Some(good_plan()), &[GOOD_LETTER]), &Recording::default());
    let id: i64 = e
        .conn
        .query_row("SELECT rowid FROM applications", [], |r| r.get(0))
        .unwrap();
    let press = |action| handle_app_action(&e.conn, &e.clock, action, id).unwrap();
    assert!(press("ok").contains("одобрены"));
    assert_eq!(e.app().1["approved_cv"], true);
    assert!(press("redo").contains("Переделаю"));
    let (state, data) = e.app();
    assert!(state == "draft" && data.get("approved_cv").is_none());
    assert!(press("cancel").contains("отменена"));
    assert_eq!(e.app().0, "withdrawn");
    assert!(press("cancel").contains("уже withdrawn"));
}

#[test]
fn the_plan_of_the_llm_can_be_switched_off_to_save_quota() {
    let mut e = env("off");
    e.cfg.settings.tailor.llm_plan = false;
    let web = llm(Some(good_plan()), &[GOOD_LETTER]);
    assert!(e.one(&web, &Recording::default()).ok);
    let asked: Vec<&str> = web.seen.borrow().iter().map(|(t, _)| *t).collect();
    assert_eq!(asked, ["letter"]);
}

#[test]
fn a_pause_and_a_failure_leave_the_draft() {
    let (e, chat) = (env("pause"), Recording::default());
    let web = llm(Some(good_plan()), &[GOOD_LETTER]);
    set_flag(&e.conn, &e.clock, "paused", "1", "test").unwrap();
    assert_eq!(e.run(&web, &chat), []);
    assert!(web.seen.borrow().is_empty());
    set_flag(&e.conn, &e.clock, "paused", "0", "test").unwrap();
    std::fs::create_dir_all(&e.cfg.home).unwrap();
    std::fs::write(e.cfg.data_dir(), "not a folder").unwrap();
    assert_eq!(e.run(&web, &chat), []);
    assert_eq!(e.app().0, "draft");
    assert!(chat.messages.borrow()[0].starts_with("Тейлоринг IMC — C++ Engineer упал: "));
}
