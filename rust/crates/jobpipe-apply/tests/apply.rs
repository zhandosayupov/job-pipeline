//! The VM side of applying, from a ready application to its outcome (`tests/test_apply.py`, `tests/test_failures.py`
//! and the scheduling half of `tests/test_email_apply.py`). The worker is a pair of functions here: what it scans and
//! what it reports.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::path::{Path, PathBuf};

use jobpipe_apply::app_data::{self, AppData};
use jobpipe_apply::apply::{
    EMAIL, FILL, FillResult, Report, SUBMIT, SubmitResult, facts_for, on_fill_result, on_submit_result,
    resolve_for, schedule,
};
use jobpipe_apply::forms::FormField;
use jobpipe_apply::kb::{self, Kb};
use jobpipe_apply::limits::{host_paused, note_refusal, pending_rows, pending_screenshot};
use jobpipe_apply::pending::{
    answer_questions, owner_decision, pending_action, pending_card, refill_answerable,
};
use jobpipe_apply::policy::Route;
use jobpipe_apply::questions::record;
use jobpipe_apply::setbacks::{
    heal_lost_fills, heal_lost_submits, requeue_failed, submit_lost, worker_broken,
};
use jobpipe_core::clock::{Clock, FakeClock, iso};
use jobpipe_core::config::{Config, Interrupted, Policy, Secrets, example};
use jobpipe_core::control::{SideEffects, get_flag, set_flag};
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::events::{create, transition};
use jobpipe_core::http::FakeTransport;
use jobpipe_core::notifier::Recording;
use jobpipe_core::queue::{Queue, Want};
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result};
use jobpipe_services::failures::stuck_sites;
use jobpipe_services::llm::Router;
use rusqlite::Connection;
use serde_json::{Value, json};

const APP: &str = "app:gh:acme:1";
const KEY: &str = "apply:acme:gh:acme:1";
const HOST: &str = "job-boards.greenhouse.io";

/// What the worker scans in `tests/fixtures/forms/greenhouse_like.html`.
fn form() -> Vec<FormField> {
    fields(json!([
        {"key": "#first_name", "label": "First Name", "required": true},
        {"key": "#last_name", "label": "Last Name", "required": true},
        {"key": "#email", "label": "Email", "kind": "email", "required": true},
        {"key": "#phone", "label": "Phone", "kind": "tel"},
        {"key": "#resume", "label": "Resume/CV", "kind": "file", "required": true},
        {"key": "#cover_letter_text", "label": "Cover Letter", "kind": "textarea"},
        {"key": "#q_auth", "label": "Are you legally authorized to work in the Netherlands?", "kind": "select",
         "required": true, "options": ["Yes", "No"]},
        {"key": "#q_spons", "label": "Will you now or in the future require sponsorship for employment visa status?",
         "kind": "select", "required": true, "options": ["Yes", "No"]},
        {"key": "#q_notice", "label": "What is your notice period?", "required": true},
        {"key": "[name=\"relocation\"]", "label": "Relocation", "kind": "radio", "options": ["Yes", "No"]},
        {"key": "#q_hear", "label": "How did you hear about us?"}
    ]))
}

fn fields(v: Value) -> Vec<FormField> {
    serde_json::from_value(v).unwrap()
}

/// The form with one more required text question.
fn form_with(label: &str) -> Vec<FormField> {
    let mut form = form();
    form.extend(fields(
        json!([{"key": "#q_more", "label": label, "required": true}]),
    ));
    form
}

const SALARY: &str = "What are your salary expectations?";

struct Env {
    conn: Connection,
    clock: FakeClock,
    cfg: Config,
    kb: Kb,
    chat: Recording,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// One ready application with its files. `name` keeps the folders of the tests apart.
fn env(name: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("jobpipe-apply-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cv.pdf"), "%PDF-1.4 fake").unwrap();
    std::fs::write(dir.join("letter.txt"), "I would like to join Acme.").unwrap();
    let kb_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config.example/kb");
    let mut cfg = example();
    cfg.policy = Policy::default();
    let env = Env {
        conn: memory_db(),
        clock: FakeClock::new("2026-11-25T10:00:00Z"),
        cfg,
        kb: kb::load(&kb_dir).unwrap(),
        chat: Recording::default(),
        dir,
    };
    let url = "https://job-boards.greenhouse.io/acme/jobs/1";
    env.job("gh:acme:1", "greenhouse", "Acme", url, json!({"lang": "en"}));
    env.conn.execute("UPDATE jobs SET country = 'NL'", []).unwrap();
    env.app(APP, "gh:acme:1", KEY, env.files());
    env
}

fn moved(conn: &Connection, clock: &dyn Clock, app: &str, to: &str, actor: &str, data: Option<&Value>) {
    transition(conn, clock, Entity::Application, app, to, None, actor, data).unwrap();
}

impl Env {
    fn files(&self) -> Value {
        let at = |name| self.dir.join(name).to_str().unwrap().to_owned();
        json!({"approved_cv": true, "artifacts": {"pdf": at("cv.pdf"), "letter": at("letter.txt")}})
    }

    fn job(&self, id: &str, source: &str, company: &str, url: &str, data: Value) {
        let columns = [
            ("source", source.to_owned().into()),
            ("kind", "ats".to_owned().into()),
            ("company", company.to_owned().into()),
            ("title", "C++ Engineer".to_owned().into()),
            ("url", url.to_owned().into()),
        ];
        create(&self.conn, &self.clock, Entity::Job, id, "test", &columns, &data).unwrap();
        for s in ["prefiltered", "labeled", "shortlisted"] {
            transition(&self.conn, &self.clock, Entity::Job, id, s, None, "test", None).unwrap();
        }
    }

    /// A ready application.
    fn app(&self, id: &str, job: &str, key: &str, data: Value) {
        let columns = [
            ("job_id", job.to_owned().into()),
            ("idempotency_key", key.to_owned().into()),
        ];
        create(
            &self.conn,
            &self.clock,
            Entity::Application,
            id,
            "test",
            &columns,
            &data,
        )
        .unwrap();
        self.go(id, &["tailoring", "ready"]);
    }

    fn go(&self, app: &str, states: &[&str]) {
        for s in states {
            moved(&self.conn, &self.clock, app, s, "test", None);
        }
    }

    fn fail(&self, app: &str, error: &str) {
        let data = json!({"error": error});
        moved(
            &self.conn,
            &self.clock,
            app,
            "apply_failed",
            "worker",
            Some(&data),
        );
    }

    fn queue(&self) -> Queue<'_> {
        Queue {
            conn: &self.conn,
            clock: &self.clock,
            cfg: &self.cfg.settings.queue,
        }
    }

    fn schedule(&self) -> Vec<String> {
        schedule(&self.conn, &self.clock, &self.cfg, &self.queue(), &self.chat, 20).unwrap()
    }

    fn lease(&self, kind: &str) -> Option<jobpipe_core::queue::Task> {
        let want = Want {
            types: &[kind],
            ..Want::default()
        };
        self.queue().lease("w", &want).unwrap()
    }

    /// Takes and finishes the next task of a kind.
    fn finish(&self, kind: &str) -> Value {
        let task = self.lease(kind).unwrap();
        self.queue().complete(task.id).unwrap();
        task.payload
    }

    fn filled(&self, app: &str, r: &FillResult) -> Option<Route> {
        let (cfg, queue) = (&self.cfg, self.queue());
        on_fill_result(&self.conn, &self.clock, cfg, &queue, &self.chat, app, r).unwrap()
    }

    /// The worker takes the fill task, scans the form and fills it.
    fn fill(&self, form: &[FormField]) -> Option<Route> {
        assert_eq!(self.finish(FILL)["app_id"], APP);
        resolve_for(&self.conn, &self.clock, &self.cfg, &self.kb, APP, form).unwrap();
        let shot = Some("/shots/fill.png".to_owned());
        self.filled(
            APP,
            &FillResult {
                ok: true,
                report: Report {
                    screenshot: shot,
                    ..Report::default()
                },
            },
        )
    }

    fn submitted(&self, r: &SubmitResult) -> Result<&'static str> {
        on_submit_result(
            &self.conn,
            &self.clock,
            &self.cfg,
            Some(&self.kb),
            &self.chat,
            APP,
            r,
        )
    }

    /// The worker takes the submit task and fills the form again; a changed one it does not send.
    fn submit(&self, form: &[FormField], r: &SubmitResult) -> &'static str {
        let task = self.finish(SUBMIT);
        let res = resolve_for(&self.conn, &self.clock, &self.cfg, &self.kb, APP, form).unwrap();
        if task["manifest_hash"] != res.manifest_hash().as_str() {
            let changed = SubmitResult {
                changed: true,
                new_fields: form.to_vec(),
                ..SubmitResult::default()
            };
            return self.submitted(&changed).unwrap();
        }
        self.submitted(r).unwrap()
    }

    /// Up to a submit that waits in the queue.
    fn queued_submit(&self) {
        self.flag("dry_run.greenhouse", "0");
        self.schedule();
        assert_eq!(self.fill(&form()), Some(Route::Submit));
    }

    fn flag(&self, key: &str, value: &str) {
        set_flag(&self.conn, &self.clock, key, value, "owner").unwrap();
    }

    fn one<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        self.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn state_of(&self, app: &str) -> String {
        let sql = "SELECT state FROM applications WHERE id = ?";
        self.conn.query_row(sql, [app], |r| r.get(0)).unwrap()
    }

    fn state(&self) -> String {
        self.state_of(APP)
    }

    fn data(&self) -> AppData {
        app_data::load(&self.conn, APP).unwrap()
    }

    fn change(&self, f: impl FnOnce(&mut AppData)) {
        let mut data = self.data();
        f(&mut data);
        app_data::save(&self.conn, APP, &data).unwrap();
    }

    fn effects(&self) -> SideEffects<'_> {
        SideEffects {
            conn: &self.conn,
            clock: &self.clock,
            run_id: None,
        }
    }

    fn reserved(&self) -> Option<String> {
        self.effects().status(KEY).unwrap()
    }

    /// The data of the last move of the application to a state.
    fn event(&self, to: &str) -> Value {
        let sql =
            "SELECT data_json FROM events WHERE entity_id = ? AND to_state = ? ORDER BY id DESC LIMIT 1";
        let raw: String = self.conn.query_row(sql, [APP, to], |r| r.get(0)).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn rowid(&self) -> i64 {
        self.one("SELECT rowid FROM applications WHERE id = 'app:gh:acme:1'")
    }

    fn decide(&self, action: &str) -> String {
        owner_decision(&self.conn, &self.clock, &self.queue(), action, self.rowid()).unwrap()
    }

    fn tap(&self, action: &str) -> String {
        pending_action(&self.conn, &self.clock, &self.queue(), action, self.rowid()).unwrap()
    }

    fn told(&self, part: &str) -> usize {
        self.chat
            .messages
            .borrow()
            .iter()
            .filter(|m| m.contains(part))
            .count()
    }

    fn said(&self) -> usize {
        self.chat.messages.borrow().len()
    }

    fn last(&self) -> String {
        self.chat.messages.borrow().last().cloned().unwrap_or_default()
    }
}

fn went_wrong(set: impl FnOnce(&mut Report)) -> Report {
    let mut report = Report::default();
    set(&mut report);
    report
}

fn no_fill(set: impl FnOnce(&mut Report)) -> FillResult {
    FillResult {
        ok: false,
        report: went_wrong(set),
    }
}

fn no_click(set: impl FnOnce(&mut Report)) -> SubmitResult {
    SubmitResult {
        report: went_wrong(set),
        ..SubmitResult::default()
    }
}

fn captcha(kind: Option<&str>) -> Report {
    Report {
        captcha: true,
        captcha_kind: kind.map(str::to_owned),
        error: Some("captcha or bot check".into()),
        ..Report::default()
    }
}

fn clicked(confirmed: bool) -> SubmitResult {
    SubmitResult {
        clicked: true,
        confirmed,
        ..SubmitResult::default()
    }
}

// --- schedule --------------------------------------------------------------------------------------------------

#[test]
fn a_ready_application_goes_to_the_worker_once() {
    let mut e = env("once");
    assert_eq!(e.schedule(), [APP]);
    assert_eq!(e.state(), "filling");
    assert_eq!(e.queue().counts().unwrap()["pending"], 1);
    assert!(e.schedule().is_empty());

    e = env("unapproved");
    e.change(|d| d.set_approved_cv(false));
    assert!(e.schedule().is_empty() && e.state() == "ready");
    e.cfg.policy.require_cv_approval = false;
    e.flag("paused", "1");
    assert!(e.schedule().is_empty());
    e.flag("paused", "0");
    assert_eq!(e.schedule(), [APP]);
}

#[test]
fn any_site_goes_to_the_generic_applier_unless_it_is_switched_off() {
    let set = "UPDATE jobs SET url = 'https://careers.acme.example/1', source = 'hn'";
    let e = env("generic");
    e.conn.execute(set, []).unwrap();
    assert_eq!(e.schedule(), [APP]);
    assert_eq!(
        (e.told("Подай вручную"), e.data().platform()),
        (0, Some("generic"))
    );

    let mut e = env("no-generic");
    e.conn.execute(set, []).unwrap();
    e.cfg.policy.apply_platforms.retain(|p| p != "generic");
    assert!(e.schedule().is_empty() && e.schedule().is_empty());
    assert_eq!((e.told("Подай вручную"), e.state().as_str()), (1, "ready"));
}

#[test]
fn an_application_without_a_pdf_goes_back_to_tailoring() {
    let e = env("no-pdf");
    e.change(|d| d.set_artifacts(json!({"tex": "/x/cv.tex"})));
    assert!(e.schedule().is_empty());
    assert_eq!(e.state(), "draft");
}

#[test]
fn skipped_applications_do_not_block_the_rest() {
    let e = env("skipped");
    for i in 10..13 {
        let (job, app) = (format!("gh:acme:{i}"), format!("app:gh:acme:{i}"));
        e.job(
            &job,
            "greenhouse",
            "Acme",
            &format!("https://boards.greenhouse.io/acme/jobs/{i}"),
            json!({}),
        );
        let mut data = e.files();
        data["deferred_until"] = "2999-01-01T00:00:00Z".into();
        e.app(&app, &job, &format!("k{i}"), data);
    }
    let old = "UPDATE applications SET updated_at = '2000-01-01' WHERE id != 'app:gh:acme:1'";
    e.conn.execute(old, []).unwrap();
    let sent = schedule(&e.conn, &e.clock, &e.cfg, &e.queue(), &e.chat, 2).unwrap();
    assert_eq!(sent, [APP]);
}

#[test]
fn a_host_that_refused_three_times_is_left_alone_for_a_day() {
    let e = env("host");
    let note = || note_refusal(&e.conn, &e.clock, HOST).unwrap();
    let paused = || host_paused(&e.conn, &e.clock, HOST).unwrap();
    assert_eq!((note(), note()), (1, 2));
    assert!(!paused());
    assert_eq!(note(), 3);
    assert!(paused() && e.schedule().is_empty() && e.state() == "ready");
    e.clock.advance(25 * 3600);
    assert!(!paused());
    assert_eq!(note(), 1);
    assert_eq!(e.schedule(), [APP]);
}

#[test]
fn nothing_new_goes_to_a_site_where_everything_fails_the_same_way() {
    let mut e = env("stuck");
    for i in 0..5 {
        let (job, app) = (format!("s:{i}"), format!("app:s:{i}"));
        e.job(
            &job,
            "x",
            &format!("C{i}"),
            &format!("https://x.example/{i}"),
            json!({}),
        );
        e.app(&app, &job, &format!("s{i}"), json!({"platform": "greenhouse"}));
        e.go(&app, &["filling"]);
        e.fail(&app, "captcha or bot check");
    }
    assert!(e.schedule().is_empty() && e.schedule().is_empty());
    assert_eq!((e.state().as_str(), e.said()), ("ready", 1));
    assert!(e.last().contains("⏸ greenhouse: 5 заявок"));
    e.cfg.policy.pause_site_after_failures = None;
    assert_eq!(e.schedule(), [APP]);
}

#[test]
fn a_site_whose_wait_is_over_gets_one_application_at_a_time() {
    let mut e = env("probe");
    e.cfg.policy.company_caps.clear();
    for i in 0..7 {
        let (job, app) = (format!("s:{i}"), format!("app:s:{i}"));
        let data = json!({"platform": "greenhouse", "approved_cv": true, "artifacts": {"pdf": "x"}});
        let url = format!("https://boards.greenhouse.io/c{i}/jobs/1");
        e.job(&job, "x", &format!("C{i}"), &url, json!({}));
        e.app(&app, &job, &format!("s{i}"), data);
        if i < 5 {
            e.go(&app, &["filling"]);
            e.fail(&app, "captcha or bot check");
        }
    }
    assert!(e.schedule().is_empty());
    e.clock.advance(25 * 3600);
    let first = e.schedule();
    assert_eq!(first.len(), 1);
    assert!(e.schedule().is_empty(), "its result is not known yet");
    e.go(&first[0], &["submitting", "applied"]);
    assert_eq!(e.schedule().len(), 2, "it works: the rest go");
}

#[test]
fn a_telegram_post_without_a_link_goes_straight_to_the_owner() {
    let post = |name, data: Value| {
        let e = env(name);
        let sql = "UPDATE jobs SET url = 'https://t.me/ch/5', source = 'telegram', data_json = ?";
        e.conn.execute(sql, [data.to_string()]).unwrap();
        let sent = e.schedule();
        (e, sent)
    };
    let linked = json!({"extra": {"links": ["https://acme.example/apply"]}});
    for (name, data) in [("tg-link", linked), ("tg-old", json!({}))] {
        let (e, sent) = post(name, data);
        assert_eq!((sent, e.state().as_str()), (vec![APP.to_owned()], "filling"));
    }
    let (e, sent) = post("tg-none", json!({"extra": {"links": []}}));
    assert!(sent.is_empty() && e.data().owner_manual() && e.said() == 0);
    assert_eq!(
        (e.state().as_str(), e.one("SELECT count(*) FROM tasks")),
        ("apply_failed", 0)
    );
    let waits = pending_rows(&e.conn).unwrap();
    assert_eq!(waits[0].url.as_deref(), Some("https://t.me/ch/5"));
    assert_eq!(requeue_failed(&e.conn, &e.clock, &e.cfg, true).unwrap(), 0);
}

// --- fill, decide, submit --------------------------------------------------------------------------------------

#[test]
fn a_dry_run_is_reported_once_and_never_submitted() {
    let e = env("dry");
    e.schedule();
    assert_eq!(e.fill(&form()), Some(Route::DryRun));
    assert_eq!(e.state(), "awaiting_approval");
    assert!(e.last().contains("DRY RUN") && e.last().contains("Resume/CV: [файл CV]"));
    assert_eq!(
        e.chat.files.borrow()[0],
        ("/shots/fill.png".into(), "Скриншот формы".into())
    );
    assert!(
        e.chat.buttons.borrow().last().unwrap()[0][0]
            .0
            .contains("Понятно")
    );
    assert!(e.decide("dry").contains("dry run") && e.state() == "ready");
    assert!(e.schedule().is_empty());
    e.flag("dry_run.greenhouse", "0");
    assert_eq!(e.schedule(), [APP]);
}

#[test]
fn it_is_submitted_when_every_check_passes() {
    let e = env("auto");
    e.queued_submit();
    assert_eq!(
        (e.state().as_str(), e.reserved().as_deref()),
        ("submitting", Some("planned"))
    );
    assert_eq!(e.submit(&form(), &clicked(true)), "applied");
    assert_eq!(
        (e.state().as_str(), e.reserved().as_deref()),
        ("applied", Some("done"))
    );
    assert!(e.last().contains("✅ Отправлено"));
    // the same result posted again moves nothing
    assert!(matches!(e.submitted(&clicked(true)), Err(Error::StaleState(_))));
    assert_eq!(
        (e.state().as_str(), e.reserved().as_deref()),
        ("applied", Some("done"))
    );
}

#[test]
fn a_result_without_a_reservation_is_only_stale() {
    let e = env("no-reservation");
    let late = e.submitted(&no_click(|r| r.error = Some("not clicked".into())));
    assert!(matches!(late, Err(Error::StaleState(_))) && e.state() == "ready");
}

#[test]
fn no_confirmation_means_unknown_and_the_owner_checks() {
    let e = env("unknown");
    e.queued_submit();
    assert_eq!(e.submit(&form(), &clicked(false)), "unknown");
    assert_eq!(
        (e.state().as_str(), e.reserved().as_deref()),
        ("submit_unknown", Some("unknown"))
    );
    assert!(e.last().contains(&format!("effects resolve {KEY}")));
}

#[test]
fn an_unanswered_question_goes_to_questions_and_then_it_is_sent() {
    let mut e = env("question");
    e.flag("dry_run.greenhouse", "0");
    let form = form_with("Do you have 8+ years in a customer facing role?");
    e.schedule();
    assert_eq!(e.fill(&form), Some(Route::Ask));
    assert!(e.last().contains("❗ Обязательные без ответа"));
    let reply = e.decide("ok");
    assert!(reply.contains("/questions: Do you have 8+") && e.state() == "awaiting_approval");
    assert_eq!(
        e.one::<i64>("SELECT count(*) FROM tasks WHERE type = 'apply.submit'"),
        0
    );
    let asked = "SELECT count(*) FROM questions WHERE label LIKE '%customer facing%'";
    assert_eq!(e.one::<i64>(asked), 1);
    let refill = |e: &Env| refill_answerable(&e.conn, &e.clock, &e.cfg, &e.kb).unwrap();
    assert_eq!(refill(&e), 0);
    let mut answer = e.kb.answers[0].clone();
    answer.question_patterns = vec!["customer facing".into()];
    answer.answer = "No".into();
    e.kb.answers.push(answer);
    assert_eq!((refill(&e), e.state().as_str()), (1, "ready"));
    e.schedule();
    assert_eq!(e.fill(&form), Some(Route::Submit));
    assert_eq!(e.submit(&form, &clicked(true)), "applied");
}

#[test]
fn a_changed_form_is_filled_again_once_and_frees_the_key() {
    let e = env("changed");
    e.queued_submit();
    let changed = form_with(SALARY);
    assert_eq!(e.submit(&changed, &clicked(true)), "refill");
    assert_eq!((e.state().as_str(), e.reserved()), ("ready", None));
    e.schedule();
    assert_eq!(e.fill(&changed), Some(Route::Ask));
    assert_eq!(e.state(), "awaiting_approval");
}

#[test]
fn a_new_question_in_a_changed_form_goes_to_the_queue_not_to_a_card() {
    let e = env("changed-question");
    e.queued_submit();
    e.change(|d| d.set_changed_refills(1)); // the quiet refill is used up
    let before = e.said();
    let form = form_with("What is the name of your first pet?");
    assert_eq!(e.submit(&form, &clicked(true)), "changed");
    assert_eq!((e.state().as_str(), e.said()), ("awaiting_approval", before));
    assert_eq!(
        e.one::<i64>("SELECT count(*) FROM questions WHERE label LIKE '%first pet%'"),
        1
    );
}

#[test]
fn an_application_already_sent_is_blocked() {
    let e = env("again");
    e.flag("dry_run.greenhouse", "0");
    assert!(e.effects().plan(KEY, "submit", &json!({})).unwrap());
    e.effects().mark(KEY, "done").unwrap();
    e.schedule();
    assert_eq!(e.fill(&form()), Some(Route::Block));
    assert_eq!(e.state(), "withdrawn");
    assert!(e.last().contains("⛔ Подача остановлена"));
}

#[test]
fn the_daily_cap_waits_and_a_pause_only_until_it_ends() {
    let mut e = env("cap");
    e.flag("dry_run.greenhouse", "0");
    e.cfg.policy.daily_caps.insert("greenhouse".into(), 0);
    e.schedule();
    assert_eq!(e.fill(&form()), Some(Route::Defer));
    assert!(e.state() == "ready" && e.data().deferred_until().is_some() && e.schedule().is_empty());

    let e = env("pause");
    e.schedule();
    e.flag("paused", "1");
    let ok = FillResult {
        ok: true,
        report: Report::default(),
    };
    assert_eq!(e.filled(APP, &ok), Some(Route::Defer));
    assert!(e.state() == "ready" && e.data().deferred_until().is_none());
}

#[test]
fn on_autopilot_without_cards_a_question_waits_quietly() {
    let mut e = env("quiet");
    e.cfg.policy.approval_cards = false;
    e.flag("dry_run.greenhouse", "0");
    e.schedule();
    assert_eq!(e.fill(&form_with(SALARY)), Some(Route::Ask));
    assert_eq!((e.state().as_str(), e.said()), ("awaiting_approval", 0));
}

#[test]
fn an_optional_question_left_empty_does_not_hold_it() {
    let e = env("optional");
    e.go(APP, &["filling"]);
    let open = json!({"key": "#a", "label": "What is the address from which you plan on working?"});
    e.change(|d| d.set_form(json!({"unanswered": [open]})));
    let facts = facts_for(&e.conn, &e.clock, &e.cfg, APP).unwrap();
    assert_eq!(facts.unanswered_questions, 0);
    e.go(APP, &["awaiting_approval"]);
    let decision = json!({"route": "ask", "reasons": ["1 question(s) without an answer in the KB"]});
    e.change(|d| d.set_decision(decision));
    assert_eq!(refill_answerable(&e.conn, &e.clock, &e.cfg, &e.kb).unwrap(), 1);
    assert_eq!(e.state(), "ready");
}

#[test]
fn what_the_worker_posts_is_read_as_pydantic_reads_it() {
    let fill: FillResult = serde_json::from_value(json!({
        "ok": false, "captcha": "true", "captcha_kind": "hcaptcha", "error": null, "manifest_hash": "x", "new": 1
    }))
    .unwrap();
    assert!(!fill.ok && fill.report.captcha && fill.report.error.is_none());
    assert!(serde_json::from_value::<FillResult>(json!({"error": "x"})).is_err()); // `ok` is required
    let new = json!([{"key": "#a", "label": "A", "kind": "select"}]);
    let submit: SubmitResult = serde_json::from_value(json!({"changed": 1, "new_fields": new})).unwrap();
    assert!(submit.changed && !submit.clicked && submit.new_fields == fields(new));
    assert!(serde_json::from_value::<SubmitResult>(json!({"new_fields": [{"key": "#a"}]})).is_err());
}

// --- walls and failures ----------------------------------------------------------------------------------------

#[test]
fn a_captcha_waits_three_times_and_then_the_owner_is_told_which_one() {
    let e = env("captcha");
    let stopped = |kind| FillResult {
        ok: false,
        report: captcha(kind),
    };
    for _ in 0..3 {
        assert_eq!(e.schedule(), [APP]);
        e.finish(FILL);
        assert_eq!(e.filled(APP, &stopped(Some("turnstile"))), None);
        assert!(e.state() == "ready" && e.data().deferred_until() > Some(iso(e.clock.now()).as_str()));
        assert_eq!(e.event("ready")["captcha_kind"], "turnstile");
        assert!(e.schedule().is_empty());
        e.clock.advance(31 * 60);
    }
    e.schedule();
    assert_eq!(e.said(), 0);
    e.filled(APP, &stopped(Some("turnstile")));
    assert_eq!(e.state(), "apply_failed");
    assert!(e.last().starts_with("🧩 Капча/проверка (Cloudflare Turnstile): "));
    assert_eq!(e.event("apply_failed")["captcha_kind"], "turnstile");
    e.go(APP, &["filling"]);
    e.clock.advance(24 * 3600 + 60);
    e.filled(APP, &stopped(None));
    assert!(e.last().starts_with("🧩 Капча/проверка: "));
}

#[test]
fn a_failure_is_not_a_message_and_a_captcha_is_one_a_day_per_site() {
    let e = env("failed");
    e.go(APP, &["filling"]);
    e.filled(APP, &no_fill(|r| r.error = Some("the form was refused".into())));
    assert_eq!((e.state().as_str(), e.said()), ("apply_failed", 0));
    let gives_up = |app: &str| {
        while e.state_of(app) != "apply_failed" || e.said() == 0 {
            e.go(app, &["filling"]);
            e.filled(
                app,
                &FillResult {
                    ok: false,
                    report: captcha(Some("hcaptcha")),
                },
            );
        }
        e.go(app, &["filling"]);
        e.filled(
            app,
            &FillResult {
                ok: false,
                report: captcha(Some("hcaptcha")),
            },
        );
    };
    gives_up(APP);
    assert_eq!(
        (
            e.told("🧩 Капча/проверка (hCaptcha)"),
            e.told("придут в дайджесте")
        ),
        (1, 1)
    );
    e.job(
        "lv:acme:1",
        "lever",
        "Acme",
        "https://jobs.lever.co/acme/1",
        json!({}),
    );
    e.app("app:lv:acme:1", "lv:acme:1", "lv", json!({"captcha_retries": 3}));
    gives_up("app:lv:acme:1");
    assert_eq!(e.said(), 2);
    e.clock.advance(24 * 3600 + 60);
    gives_up(APP);
    assert_eq!(e.said(), 3);
}

#[test]
fn a_submit_that_failed_before_the_click_frees_the_key() {
    let e = env("not-clicked");
    e.queued_submit();
    let missing = "submit selector not found: #submit_app";
    assert_eq!(
        e.submit(&form(), &no_click(|r| r.error = Some(missing.into()))),
        "failed"
    );
    assert_eq!(
        (e.state().as_str(), e.reserved(), e.said()),
        ("apply_failed", None, 0)
    );
    assert_eq!(e.event("apply_failed"), json!({"error": missing}));
    for _ in 0..2 {
        e.go(APP, &["filling", "submitting"]);
        assert_eq!(
            e.submitted(&no_click(|r| *r = captcha(Some("hcaptcha"))))
                .unwrap(),
            "failed"
        );
    }
    let failed = e.event("apply_failed");
    assert_eq!(
        (&failed["captcha"], &failed["captcha_kind"]),
        (&json!(true), &json!("hcaptcha"))
    );
    assert_eq!((e.said(), e.told("🧩 Капча (hCaptcha), ничего не ушло")), (1, 1));
}

#[test]
fn a_captcha_the_owner_passed_is_on_record() {
    let e = env("passed");
    e.queued_submit();
    let mut r = clicked(true);
    r.report.captcha_kind = Some("hcaptcha".into());
    assert_eq!(e.submit(&form(), &r), "applied");
    assert_eq!(e.event("applied"), json!({"captcha_kind": "hcaptcha"}));
}

#[test]
fn a_gone_posting_is_closed_without_a_message() {
    let e = env("gone");
    e.go(APP, &["filling"]);
    e.filled(APP, &no_fill(|r| r.gone = true));
    assert_eq!((e.state().as_str(), e.said()), ("withdrawn", 0));
    assert_eq!(e.one::<String>("SELECT state FROM jobs"), "closed");
}

#[test]
fn a_sign_in_wall_waits_and_is_told_once_a_day() {
    let e = env("login");
    let wall = |error: &str| no_fill(|r| (r.login, r.error) = (true, Some(error.into())));
    for tries in 1..=4 {
        e.go(APP, &["filling"]);
        e.filled(APP, &wall("x"));
        assert_eq!(
            (e.state().as_str(), e.said(), e.data().login_retries()),
            ("ready", 1, tries)
        );
    }
    assert!(e.last().contains(&format!("войти на {HOST}")));
    e.go(APP, &["filling"]);
    e.filled(APP, &wall("x"));
    assert_eq!(
        (e.state().as_str(), e.event("apply_failed")),
        ("apply_failed", json!({"error": "sign in needed"}))
    );

    // the message names the page that asks, not the job's site
    let e = env("wall");
    e.go(APP, &["filling"]);
    e.filled(APP, &wall("sign in needed on www.ycombinator.com"));
    assert!(
        e.last()
            .contains("войти на www.ycombinator.com в браузере воркера")
    );
    assert!(!e.last().contains("greenhouse"));
    assert!(
        get_flag(&e.conn, "login.noted.www.ycombinator.com")
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_sign_up_page_after_the_submit_is_a_login_wall() {
    let e = env("sign-up");
    e.queued_submit();
    assert_eq!(e.submit(&form(), &no_click(|r| r.login = true)), "login");
    assert_eq!((e.state().as_str(), e.reserved(), e.said()), ("ready", None, 1));
    assert!(e.data().login_retries() == 1 && e.data().deferred_until().is_some());
}

#[test]
fn a_refusal_waits_a_day_and_the_third_stops_the_host() {
    let e = env("blocked");
    for _ in 0..3 {
        assert!(!host_paused(&e.conn, &e.clock, HOST).unwrap());
        e.go(APP, &["filling"]);
        e.filled(
            APP,
            &no_fill(|r| (r.blocked, r.error) = (true, Some("HTTP 403".into()))),
        );
        assert!(e.state() == "ready" && e.data().deferred_until().is_some());
    }
    assert!(host_paused(&e.conn, &e.clock, HOST).unwrap());
    assert!(e.said() == 1 && e.last().contains("Обходить не буду"));
}

#[test]
fn a_broken_worker_puts_the_application_back_with_one_message() {
    let e = env("infra");
    for _ in 0..2 {
        e.go(APP, &["filling"]);
        e.filled(
            APP,
            &no_fill(|r| (r.infra, r.error) = (true, Some("No module named 'x'".into()))),
        );
        assert!(e.state() == "ready" && e.data().deferred_until().is_some());
    }
    assert!(e.said() == 1 && e.last().contains("Воркер") && e.last().contains("No module"));

    let e = env("infra-submit");
    e.queued_submit();
    let lost = "the browser was closed during the task";
    assert_eq!(
        e.submit(
            &form(),
            &no_click(|r| (r.infra, r.error) = (true, Some(lost.into())))
        ),
        "infra"
    );
    assert_eq!(
        (
            e.state().as_str(),
            e.reserved(),
            e.told("закрылся посреди задачи")
        ),
        ("ready", None, 1)
    );

    // a fill task that killed the worker three times
    let e = env("dead-fill");
    e.schedule();
    worker_broken(&e.conn, &e.clock, &e.chat, APP, "lease expired", "filling").unwrap();
    assert_eq!(e.state(), "ready");
}

// --- lost results ----------------------------------------------------------------------------------------------

#[test]
fn a_lost_submit_is_unknown_and_the_owner_checks() {
    let e = env("lost");
    e.queued_submit();
    submit_lost(&e.conn, &e.clock, &e.cfg, &e.chat, APP).unwrap();
    assert_eq!(
        (e.state().as_str(), e.reserved().as_deref()),
        ("submit_unknown", Some("unknown"))
    );
    assert!(e.last().contains("Воркер пропал"));

    let e = env("known");
    assert!(e.effects().plan(KEY, "submit", &json!({})).unwrap());
    e.effects().mark(KEY, "done").unwrap();
    submit_lost(&e.conn, &e.clock, &e.cfg, &e.chat, APP).unwrap();
    assert_eq!(e.reserved().as_deref(), Some("done"));
}

#[test]
fn a_lost_submit_is_retried_once_when_the_owner_chose_so() {
    let mut e = env("retry");
    e.cfg.policy.interrupted_submits = Interrupted::Retry;
    e.queued_submit();
    let lost = || submit_lost(&e.conn, &e.clock, &e.cfg, &e.chat, APP).unwrap();
    lost();
    assert_eq!((e.state().as_str(), e.reserved()), ("filling", None));
    e.go(APP, &["submitting"]);
    lost();
    assert_eq!(e.state(), "submit_unknown");
}

#[test]
fn a_filling_application_without_a_task_goes_back_to_ready() {
    let e = env("lost-fill");
    let heal = |e: &Env| heal_lost_fills(&e.conn, &e.clock).unwrap();
    e.go(APP, &["filling"]);
    assert_eq!((heal(&e), e.state().as_str()), (0, "filling")); // young
    e.clock.advance(31 * 60);
    assert_eq!(e.schedule(), [APP]); // healed, filled again
    assert_eq!(e.event("ready"), json!({"deferred": ["fill task lost"]}));
    e.clock.advance(3 * 3600);
    assert_eq!((heal(&e), e.state().as_str()), (0, "filling")); // its task waits: a long backlog
}

/// An application in `submitting` whose submit task is finished: before it entered the state, or after.
fn ghost(name: &str, ran: bool) -> Env {
    let e = env(name);
    e.change(|d| d.set_submit_attempt(1));
    let payload = json!({"app_id": APP});
    e.queue()
        .enqueue(SUBMIT, &payload, Some("submit:app:gh:acme:1:1"), 0.0)
        .unwrap();
    if !ran {
        e.finish(SUBMIT);
        e.clock.advance(600);
    }
    e.go(APP, &["filling", "submitting"]);
    assert!(e.effects().plan(KEY, "submit", &payload).unwrap());
    if ran {
        e.clock.advance(60);
        e.finish(SUBMIT);
    }
    e
}

#[test]
fn a_ghost_in_submitting_is_told_apart_by_its_task() {
    let heal = |e: &Env| heal_lost_submits(&e.conn, &e.clock, &e.cfg, &e.chat).unwrap();
    let e = ghost("ghost-never", false);
    assert_eq!((heal(&e), e.state().as_str()), (0, "submitting")); // young
    e.clock.advance(31 * 60);
    assert_eq!((heal(&e), e.state().as_str()), (1, "apply_failed"));
    assert_eq!((e.reserved(), e.said()), (None, 0));

    let e = ghost("ghost-ran", true);
    e.clock.advance(31 * 60);
    assert_eq!((heal(&e), e.state().as_str()), (1, "submit_unknown"));
    assert_eq!(e.reserved().as_deref(), Some("unknown"));
    assert!(e.last().contains("Воркер пропал"));

    let e = env("ghost-waits");
    e.queued_submit();
    e.clock.advance(3 * 3600);
    assert_eq!((heal(&e), e.state().as_str()), (0, "submitting"));
}

// --- the daily second try --------------------------------------------------------------------------------------

#[test]
fn failed_applications_go_back_once_a_day_from_six() {
    let mut e = env("requeue");
    e.cfg.settings.timezone = "Asia/Almaty".into();
    e.clock = FakeClock::new("2026-11-26T00:30:00Z"); // 05:30 in Almaty
    let back = |force| requeue_failed(&e.conn, &e.clock, &e.cfg, force).unwrap();
    e.schedule();
    e.finish(FILL);
    e.fail(APP, "x");
    assert_eq!((back(false), e.state().as_str()), (0, "apply_failed"));
    e.clock.advance(35 * 60);
    assert_eq!((back(false), e.state().as_str()), (1, "filling"));
    assert_eq!(e.finish(FILL)["app_id"], APP);
    e.fail(APP, "x");
    assert_eq!(back(false), 0);
    assert_eq!(back(true), 1); // the same day by hand: a new task, not the finished one
    assert_eq!(e.finish(FILL)["app_id"], APP);
}

#[test]
fn after_three_tries_the_owner_decides() {
    let mut e = env("three");
    e.cfg.settings.timezone = "UTC".into();
    e.schedule();
    for day in 0..3 {
        e.finish(FILL);
        e.fail(APP, "no form fields found");
        e.clock.advance(24 * 3600);
        let back = requeue_failed(&e.conn, &e.clock, &e.cfg, false).unwrap();
        assert_eq!(back, usize::from(day < 2));
    }
    assert_eq!(e.state(), "apply_failed");
    let (text, buttons) = pending_card(&e.conn, "").unwrap();
    assert!(text.contains("Три попытки") && text.contains("Последняя ошибка: no form fields found"));
    assert_eq!(buttons[0][0].1, format!("p:mdone:{}", e.rowid()));
    assert!(e.tap("mdone").contains("поданная тобой") && e.state() == "applied");
}

#[test]
fn a_submit_that_may_have_gone_out_or_a_company_limit_is_not_requeued() {
    let e = env("not-requeued");
    e.go(APP, &["filling"]);
    e.fail(APP, "x");
    let back = || requeue_failed(&e.conn, &e.clock, &e.cfg, true).unwrap();
    assert!(e.effects().plan(KEY, "submit", &json!({})).unwrap());
    e.effects().mark(KEY, "unknown").unwrap();
    assert_eq!((back(), e.state().as_str()), (0, "apply_failed"));
    e.effects().resolve(KEY, "failed", "owner").unwrap();
    assert_eq!((back(), e.reserved()), (1, None));
    e.fail(APP, "company application limit reached");
    assert_eq!((back(), e.state().as_str()), (0, "withdrawn"));
}

// --- /pending --------------------------------------------------------------------------------------------------

#[test]
fn the_pending_queue_approves_and_settles_an_unknown() {
    let e = env("pending");
    e.go(APP, &["filling", "awaiting_approval"]);
    let (text, buttons) = pending_card(&e.conn, "было").unwrap();
    assert!(text.starts_with("было\n\n📨 Ждут тебя: 1\n\nЗаявка: Acme — C++ Engineer"));
    assert_eq!(buttons[0][0].1, format!("p:ok:{}", e.rowid()));
    assert!(e.tap("later").contains("В конец"));
    assert!(e.tap("ok").contains("очередь") && e.state() == "submitting");
    assert!(e.tap("ok").contains("уже принято"));
    e.go(APP, &["submit_unknown"]);
    let (text, buttons) = pending_card(&e.conn, "").unwrap();
    assert!(text.contains("подтверждения не видел") && buttons[1].len() == 1); // no screenshot yet
    let shot = e.dir.join("cv.pdf").to_str().unwrap().to_owned();
    e.change(|d| d.set_screenshots(vec!["/no/gone.png".into(), shot.clone()]));
    let shown = ("📷 Скрин".to_owned(), format!("p:shot:{}", e.rowid()));
    assert_eq!(pending_card(&e.conn, "").unwrap().1[1][0], shown);
    assert_eq!(pending_screenshot(&e.conn, e.rowid()).unwrap(), Some(shot));
    assert!(e.tap("done").contains("отправленная") && e.state() == "applied");
    assert_eq!(e.reserved().as_deref(), Some("done"));
    assert!(pending_card(&e.conn, "").unwrap().0.contains("нет"));
    assert!(e.tap("fail").contains("уже в состоянии applied"));
}

#[test]
fn an_approve_waits_for_the_pause_and_never_submits_twice() {
    let e = env("approve");
    e.go(APP, &["filling", "awaiting_approval"]);
    e.flag("paused", "1");
    assert!(e.decide("ok").contains("/resume"));
    e.flag("paused", "0");
    assert!(e.effects().plan(KEY, "submit", &json!({})).unwrap());
    assert!(e.decide("ok").contains("ключ занят") && e.state() == "awaiting_approval");
    assert_eq!(e.one::<i64>("SELECT count(*) FROM tasks"), 0);
    assert!(e.decide("no").contains("отменена") && e.state() == "withdrawn");
}

#[test]
fn a_waiting_application_goes_back_once_the_kb_answers_it() {
    let e = env("answerable");
    e.go(APP, &["filling", "awaiting_approval"]);
    let open = json!({"key": "#n", "label": "What is your notice period?", "kind": "text", "required": true});
    e.change(|d| {
        d.set_form(json!({"unanswered": [open]}));
        d.set_decision(json!({"route": "ask", "reasons": ["sensitive question(s): visa"]}));
    });
    let refill = || refill_answerable(&e.conn, &e.clock, &e.cfg, &e.kb).unwrap();
    assert_eq!(refill(), 0);
    let reasons = json!(["1 question(s) without an answer in the KB"]);
    e.change(|d| d.set_decision(json!({"route": "ask", "reasons": reasons})));
    assert_eq!((refill(), e.state().as_str()), (1, "ready"));
}

#[test]
fn the_owner_hears_only_what_the_batch_left() {
    let mut e = env("batch");
    e.cfg.home.clone_from(&e.dir); // the answer is saved in its kb/
    std::fs::create_dir_all(e.dir.join("kb")).unwrap();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config.example/kb");
    for file in ["facts.yaml", "profile.yaml", "answers.yaml"] {
        std::fs::copy(example.join(file), e.dir.join("kb").join(file)).unwrap();
    }
    e.cfg.secrets = Secrets::new([("GEMINI_API_KEY".to_owned(), "k".to_owned())].into());
    e.cfg.llm.personal_on_training_providers = true;
    let asked = ["How soon could you join us after an offer?", "Favourite colour?"]
        .map(|label| json!({"label": label, "kind": "text", "required": true}));
    let ids = record(&e.conn, &e.clock, APP, Some("Acme"), &asked).unwrap();
    let says = json!({"items": [{"id": ids[0], "source": "saved", "saved": 0}, {"id": ids[1], "source": "unknown"}]});
    let body = json!({"choices": [{"message": {"content": says.to_string()}}]}).to_string();
    let web = FakeTransport::default().on("", 200, "application/json", body.as_bytes());
    let router = Router::new(&e.cfg, &e.conn, &e.clock, &web);
    let (out, refilled) = answer_questions(&e.conn, &e.clock, &e.cfg, &e.chat, Some(&router), &e.kb).unwrap();
    assert_eq!((out.answered, out.for_owner, refilled, e.said()), (1, 1, 0, 1));
    assert!(e.last().contains("Favourite colour") && e.last().contains("Ответил сам"));
}

// --- by e-mail -------------------------------------------------------------------------------------------------

fn mail(name: &str, plain: bool) -> Env {
    let e = env(name);
    let sql = "UPDATE jobs SET source = 'hn', url = 'https://news.ycombinator.com/item?id=1', data_json = ?";
    let data = json!({"extra": {"apply_email": "jobs@acme.example", "email_plain": plain}});
    e.conn.execute(sql, [data.to_string()]).unwrap();
    e
}

#[test]
fn a_post_with_an_address_is_sent_by_the_queue() {
    let e = mail("mail", true);
    e.flag("dry_run.email", "0");
    assert_eq!(e.schedule(), [APP]);
    assert_eq!(
        (e.state().as_str(), e.reserved().as_deref()),
        ("submitting", Some("planned"))
    );
    assert_eq!(e.finish(EMAIL), json!({"app_id": APP}));
    assert_eq!((e.lease(FILL), e.said()), (None, 0));

    let e = mail("mail-more", false);
    e.flag("dry_run.email", "0");
    e.schedule();
    assert_eq!((e.state().as_str(), e.reserved()), ("awaiting_approval", None));
    assert!(e.last().contains("jobs@acme.example"));

    let e = mail("mail-dry", true);
    e.schedule();
    assert_eq!(
        (e.state().as_str(), e.one("SELECT count(*) FROM tasks")),
        ("ready", 0)
    );
    assert!(e.last().contains("/dryrun email off"));
}

#[test]
fn a_letter_is_never_retried() {
    let mut e = mail("mail-lost", true);
    e.cfg.policy.interrupted_submits = Interrupted::Retry;
    e.flag("dry_run.email", "0");
    e.schedule();
    submit_lost(&e.conn, &e.clock, &e.cfg, &e.chat, APP).unwrap();
    assert_eq!(
        (e.state().as_str(), e.reserved().as_deref()),
        ("submit_unknown", Some("unknown"))
    );
}

// --- a site where everything fails the same way ----------------------------------------------------------------

fn failing(e: &Env, n: i64, platform: &str, error: &str) -> String {
    let (job, app) = (format!("j:{n}"), format!("app:j:{n}"));
    e.job(
        &job,
        "x",
        "Acme",
        &format!("https://jobs.stuck.example/{n}"),
        json!({}),
    );
    e.app(&app, &job, &format!("k{n}"), json!({"platform": platform}));
    e.go(&app, &["filling"]);
    e.fail(&app, error);
    app
}

#[test]
fn a_site_is_stuck_after_the_same_failure_in_a_row() {
    let e = env("row");
    for n in 0..3 {
        failing(
            &e,
            n,
            "generic",
            "TimeoutError: Page.goto: Timeout 30000ms exceeded.",
        );
    }
    let stuck = |after| stuck_sites(&e.conn, &e.clock, after, false).unwrap();
    assert!(stuck(Some(4)).is_empty() && stuck(None).is_empty() && stuck(Some(0)).is_empty());
    assert_eq!(stuck(Some(3))["jobs.stuck.example"], (3, "таймаут на странице"));
    failing(&e, 3, "generic", "captcha or bot check"); // another reason
    assert!(stuck(Some(3)).is_empty());
}

#[test]
fn a_success_or_a_day_ends_the_wait_and_a_form_question_never_starts_it() {
    let e = env("ends");
    let stuck = || stuck_sites(&e.conn, &e.clock, Some(3), false).unwrap();
    for n in 0..3 {
        failing(&e, n, "lever", "captcha or bot check");
        failing(&e, 10 + n, "ashby", "required fields still empty: Phone");
        failing(&e, 20 + n, "hh", "ConnectError: gone");
    }
    assert_eq!(stuck().into_keys().collect::<Vec<_>>(), ["lever"]);
    e.clock.advance(25 * 3600);
    assert!(stuck().is_empty());
    let app = failing(&e, 30, "lever", "captcha or bot check");
    assert_eq!(stuck()["lever"].0, 4); // still the same: it waits again
    e.go(&app, &["filling", "submitting", "applied"]);
    assert!(stuck().is_empty());
}
