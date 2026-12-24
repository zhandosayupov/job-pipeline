//! The Python tests of the form questions (`test_questions.py`), except those of the bot and of `apply`.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::path::Path;

use jobpipe_apply::derive::{Question, derive};
use jobpipe_apply::kb::{self, Answer, Kb, RoleKind};
use jobpipe_apply::questions as q;
use jobpipe_core::clock::{Clock, FakeClock, iso};
use jobpipe_core::config::{Config, Policy, Secrets, example};
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::events::{create, transition};
use jobpipe_core::http::FakeTransport;
use jobpipe_core::notifier::Buttons;
use jobpipe_core::pystr::PyRegex;
use jobpipe_core::queue::Queue;
use jobpipe_core::states::Entity;
use jobpipe_services::llm::{LlmError, Router};
use rusqlite::Connection;
use serde_json::{Value, json};

const KB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../config.example/kb");

struct Env {
    conn: Connection,
    clock: FakeClock,
    cfg: Config,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.cfg.home);
    }
}

fn env(name: &str) -> Env {
    let mut cfg = example();
    cfg.home = std::env::temp_dir().join(format!("jobpipe-q-{name}-{}", std::process::id()));
    cfg.policy = Policy::default();
    cfg.secrets = Secrets::new([("GEMINI_API_KEY".to_owned(), "k".to_owned())].into());
    cfg.llm.personal_on_training_providers = true;
    std::fs::create_dir_all(cfg.home.join("kb")).unwrap();
    for file in ["facts.yaml", "profile.yaml", "answers.yaml"] {
        std::fs::copy(Path::new(KB).join(file), cfg.home.join("kb").join(file)).unwrap();
    }
    Env {
        conn: memory_db(),
        clock: FakeClock::new("2026-11-26T06:00:00Z"),
        cfg,
    }
}

fn field(label: &str, kind: &str, options: &[&str]) -> Value {
    json!({"label": label, "kind": kind, "required": true, "options": options})
}

fn interviewed() -> Value {
    field(
        "Have you ever interviewed at Anthropic before?",
        "combobox",
        &["Yes", "No"],
    )
}

fn data_of(buttons: &Buttons) -> Vec<&str> {
    buttons.iter().flatten().map(|(_, data)| data.as_str()).collect()
}

/// An LLM that always says this; its requests stay in the transport.
fn says(content: &Value) -> FakeTransport {
    let body = json!({"choices": [{"message": {"content": content.to_string()}}]});
    FakeTransport::default().on("", 200, "application/json", body.to_string().as_bytes())
}

impl Env {
    fn record(&self, app: &str, company: &str, fields: &[Value]) -> Vec<i64> {
        q::record(&self.conn, &self.clock, app, Some(company), fields).unwrap()
    }

    fn one(&self, company: &str, field: Value) -> i64 {
        let ids = self.record("app:1", company, &[field]);
        assert_eq!(ids.len(), 1);
        ids[0]
    }

    fn answer(&self, id: i64, value: &str, by_owner: bool) -> String {
        q::answer(&self.conn, &self.clock, &self.cfg, id, value, by_owner).unwrap()
    }

    fn card(&self) -> (String, Buttons) {
        q::next_card(&self.conn, &self.clock, &self.cfg, "").unwrap()
    }

    fn kb(&self) -> Kb {
        kb::load(&self.cfg.home.join("kb")).unwrap()
    }

    fn saved(&self, question: &str) -> Option<String> {
        self.kb().answer_for(question).map(|a| a.answer.clone())
    }

    fn column(&self, id: i64, name: &str) -> String {
        let sql = format!("SELECT CAST({name} AS TEXT) FROM questions WHERE id = ?");
        self.conn.query_row(&sql, [id], |r| r.get(0)).unwrap()
    }

    fn router<'a>(&'a self, web: &'a FakeTransport) -> Router<'a> {
        Router::new(&self.cfg, &self.conn, &self.clock, web)
    }

    fn auto(&self, web: &FakeTransport, kb: &Kb) -> q::Outcome {
        q::auto_answer(
            &self.conn,
            &self.clock,
            &self.cfg,
            Some(&self.router(web)),
            kb,
            q::AUTO_LIMIT,
        )
        .unwrap()
    }

    /// An application parked for the owner after a dry run.
    fn parked(&self, id: &str) {
        let text = |s: &str| s.to_owned().into();
        let job = [
            ("source", text("greenhouse")),
            ("company", text("Anthropic")),
            ("title", text("Eng")),
        ];
        create(
            &self.conn,
            &self.clock,
            Entity::Job,
            "j",
            "system",
            &job,
            &json!({}),
        )
        .unwrap();
        let app = [("job_id", text("j")), ("idempotency_key", text(id))];
        let data = json!({"dry_run_done": true, "form": {"unanswered": [interviewed()]}});
        create(
            &self.conn,
            &self.clock,
            Entity::Application,
            id,
            "system",
            &app,
            &data,
        )
        .unwrap();
        for to in ["tailoring", "ready", "filling", "awaiting_approval"] {
            transition(
                &self.conn,
                &self.clock,
                Entity::Application,
                id,
                to,
                None,
                "system",
                None,
            )
            .unwrap();
        }
    }
}

fn same(answer: &str) -> Answer {
    Answer {
        topic: "form".into(),
        question_patterns: Vec::new(),
        answer: answer.into(),
        answer_ru: None,
    }
}

#[test]
fn the_pattern_generalises_the_company_but_not_an_employer() {
    let matches = |p: &str, s: &str| PyRegex::new(p, true).unwrap().is_match(s);
    let p = q::pattern_for(
        "Have you ever interviewed at Anthropic  before? *",
        Some("Anthropic"),
    );
    assert!(matches(&p, "have you ever interviewed at OpenAI before?"));
    assert!(!matches(&p, "have you ever worked at OpenAI before?"));
    let p = q::pattern_for("Have you worked at Snowflake in the past?", Some("Snowflake"));
    assert!(matches(&p, "have you worked at snowflake in the past?"));
    assert!(!matches(&p, "have you worked at stripe in the past?"));
}

#[test]
fn asked_once_and_not_for_optional_salary_or_test_tasks() {
    let e = env("once");
    let optional = json!({"label": "Website", "kind": "text", "required": false});
    let new = e.record(
        "app:1",
        "Anthropic",
        &[
            interviewed(),
            optional,
            field("Expected salary", "text", &[]),
            field("Exercise Submission (Shared URL)", "url", &[]),
            field("CV", "file", &[]),
        ],
    );
    assert_eq!(new.len(), 1);
    let again = field(
        "Have you ever interviewed at OpenAI before?",
        "combobox",
        &["Yes", "No"],
    );
    assert!(e.record("app:2", "OpenAI", &[again]).is_empty());
    assert_eq!(e.column(new[0], "app_ids_json"), r#"["app:1", "app:2"]"#);
    let (text, buttons) = e.card();
    assert!(text.contains("Вопрос 1 из 1") && text.contains("interviewed at Anthropic"));
    assert_eq!(buttons[0], [("Yes".to_owned(), format!("q:a:{}:0", new[0]))]);
}

#[test]
fn an_answer_is_kept_and_its_applications_filled_again() {
    let e = env("saved");
    e.parked("app:1");
    let id = e.one("Anthropic", interviewed());
    let out = e.answer(id, "No", true);
    assert!(out.contains("Запомнил") && out.ends_with(": 1."), "{out}");
    assert_eq!(
        e.saved("Have you ever interviewed at Stripe before?").unwrap(),
        "No"
    );
    assert_eq!(
        e.kb().answer_for("Are you open to relocation?").unwrap().topic,
        "relocation"
    );
    let sql = "SELECT state, data_json FROM applications";
    let app: (String, String) = e.conn.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(app, ("ready".into(), "{}".into()));
    let file = std::fs::read_to_string(e.cfg.home.join("kb/answers.yaml")).unwrap();
    assert!(file.starts_with("# EXAMPLE") && file.contains("# asked as: Have you ever interviewed"));
}

#[test]
fn the_most_specific_answer_wins() {
    let mut kb = env("specific").kb();
    let label = "Are you open to relocation for this role?";
    kb.answers.push(Answer {
        question_patterns: vec![q::pattern_for(label, None)],
        ..same("Yes")
    });
    assert_eq!(kb.answer_for(label).unwrap().answer, "Yes");
}

#[test]
fn a_typed_answer_and_a_refusal() {
    let e = env("typed");
    let id = e.one("Acme", field("What address will you work from?", "text", &[]));
    assert!(
        q::ask_text(&e.conn, &e.clock, id)
            .unwrap()
            .contains("следующим сообщением")
    );
    assert_eq!(q::awaiting_text(&e.conn).unwrap(), Some(id));
    assert!(e.answer(id, "Almaty, Kazakhstan", true).contains("Запомнил"));
    assert_eq!(q::awaiting_text(&e.conn).unwrap(), None);
    let id = e.one("Acme", field("AI policy?", "text", &[]));
    assert!(
        q::skip(&e.conn, &e.clock, id).unwrap().contains("не отвечаю") && e.card().0.contains("Вопросов нет")
    );
}

#[test]
fn a_date_question_takes_only_an_answer_the_date_field_takes() {
    let e = env("date");
    let label = "What is the first day you would like to be at your desk?";
    let id = e.one("Anthropic", field(label, "date", &[]));
    q::save_answer(
        &e.cfg,
        &q::pattern_for(label, None),
        label,
        "When the stars align",
    )
    .unwrap();
    assert_eq!(q::sweep(&e.conn, &e.clock, &e.cfg, &e.kb()).unwrap(), 0); // still open
    assert!(e.answer(id, "as you wish", true).contains("Не понял дату"));
    assert!(e.answer(id, "01.02.2020", true).contains("Не понял дату"));
    assert!(e.answer(id, "Tomorrow", true).contains("Запомнил"));
}

#[test]
fn later_moves_back_and_what_the_kb_knows_is_not_asked() {
    let e = env("queue");
    let ask = |label| e.one("Acme", field(label, "text", &[]));
    let first = ask("What percentage of time do you enjoy coding?");
    ask("SMS consent?");
    let known = ask("How many years of industry experience do you have?");
    assert_eq!(q::sweep(&e.conn, &e.clock, &e.cfg, &e.kb()).unwrap(), 1);
    let (text, _) = e.card();
    assert!(
        text.contains("Вопрос 1 из 2") && text.contains("percentage"),
        "{text}"
    );
    assert_eq!(e.column(known, "state"), "answered");
    e.clock.advance(1);
    q::later(&e.conn, &e.clock, first).unwrap();
    assert!(e.card().0.contains("SMS consent"));
}

#[test]
fn an_llm_answer_is_kept_only_when_the_truth_gate_passes() {
    let e = env("truth");
    let kb = e.kb();
    let id = e.one(
        "Acme",
        field("Tell us about a project you are proud of", "textarea", &[]),
    );
    assert!(data_of(&e.card().1).contains(&format!("q:l:{id}").as_str()));
    let ask = |text: &str| {
        let web = says(&json!({"answer": text}));
        q::llm_answer(&e.conn, &e.clock, &e.cfg, id, &e.router(&web), &kb, false).unwrap()
    };
    assert!(ask("I spent 9 years at Google.").contains("не сохраняю"));
    assert!(ask("Yes").contains("нечем"));
    assert_eq!(q::open_ids(&e.conn, None).unwrap(), [id]);
    let file = std::fs::read(e.cfg.home.join("kb/answers.yaml")).unwrap();
    assert_eq!(
        file,
        std::fs::read(Path::new(KB).join("answers.yaml")).unwrap(),
        "nothing was written"
    );
    assert!(ask(&kb.facts[0].statement).contains("Запомнил"));
    assert!(e.card().0.contains("Вопросов нет"));
}

#[test]
fn the_batch_reuses_saved_answers_and_facts_in_one_call() {
    let e = env("batch");
    let kb = e.kb();
    e.parked("app:1");
    let ids = e.record(
        "app:1",
        "Anthropic",
        &[
            field("How soon could you join us after an offer?", "text", &[]),
            field("Describe a hard problem you solved", "textarea", &[]),
            field("Favourite colour?", "text", &[]),
        ],
    );
    let fact = &kb.facts[0];
    let web = says(&json!({"items": [
        {"id": ids[0], "source": "saved", "saved": 0},
        {"id": ids[1], "source": "facts", "answer": fact.statement, "evidence": [fact.id]},
        {"id": ids[2], "source": "unknown"}]}));
    let out = e.auto(&web, &kb);
    assert_eq!(
        (out.tried, out.answered, out.for_owner, out.error, out.by_rule),
        (3, 2, 1, None, 0)
    );
    assert_eq!(web.seen.borrow().len(), 1);
    let said = e.saved("How soon could you join us after an offer?").unwrap();
    assert_eq!(said, "Two weeks after signing the offer.");
    assert_eq!(q::open_ids(&e.conn, None).unwrap(), [ids[2]]);
    assert_eq!(e.auto(&web, &kb).tried, 0, "tried once only");
}

#[test]
fn the_batch_never_writes_sensitive_or_unbacked_answers() {
    let e = env("sensitive");
    let kb = e.kb();
    let ids = e.record(
        "app:1",
        "Acme",
        &[
            field("What is your notice period?", "text", &[]),
            field("Tell us about your Kubernetes work", "textarea", &[]),
            field("Do you know Haskell?", "radio", &["Yes", "No"]),
        ],
    );
    let fact = &kb.facts[0].id;
    let web = says(&json!({"items": [
        {"id": ids[0], "source": "facts", "answer": "One month.", "evidence": [fact]},
        {"id": ids[1], "source": "facts", "answer": "I ran Kubernetes at Google for 9 years.", "evidence": [fact]},
        {"id": ids[2], "source": "facts", "answer": "Yes", "evidence": []}]}));
    let out = e.auto(&web, &kb);
    assert_eq!((out.answered, out.for_owner), (0, 3));
}

/// ADR 0044: the LLM saved "referred by a senior leader: Yes" and years of another job into the owner's answers.
#[test]
fn the_batch_never_picks_an_option_on_its_own() {
    let e = env("options");
    let mut kb = e.kb();
    let n = kb.answers.len();
    for (asked, answer) in [
        (
            r"^how many years of experience do you have as a software engineer\?$",
            "3 years",
        ),
        (
            r"^can you work onsite at our kings cross office 2 days a week\?$",
            "Yes",
        ),
        (r"^do you now require visa sponsorship\?$", "Yes"),
    ] {
        kb.answers.push(Answer {
            question_patterns: vec![asked.into()],
            ..same(answer)
        });
    }
    let yn = ["Yes", "No"];
    let years = ["0-1 years", "2 to 5 years", "3 years"];
    let ids = e.record(
        "app:1",
        "Acme",
        &[
            field(
                "Were you referred to this position by a senior leader?",
                "combobox",
                &yn,
            ),
            field(
                "How many years of experience do you have as a Solutions Engineer?",
                "radio",
                &years,
            ),
            field(
                "Can you work onsite at our Sunnyvale office 2 days a week?",
                "buttons",
                &yn,
            ),
            field(
                "Will you require visa sponsorship in the country you reside in?",
                "buttons",
                &yn,
            ),
            field("Years of Rust in production", "text", &[]),
        ],
    );
    let fact = &kb.facts[0].id;
    let web = says(&json!({"items": [
        {"id": ids[0], "source": "facts", "answer": "Yes", "evidence": [fact]},
        {"id": ids[1], "source": "saved", "saved": n, "answer": "2 to 5 years"},
        {"id": ids[2], "source": "saved", "saved": n + 1, "answer": "Yes"},
        {"id": ids[3], "source": "saved", "saved": n + 2, "answer": "Yes"},
        {"id": ids[4], "source": "facts", "answer": "3 years", "evidence": [fact]}]}));
    let out = e.auto(&web, &kb);
    assert_eq!((out.answered, out.for_owner), (0, 5));

    // the same question in other words does take the owner's answer
    let id = e.one(
        "Acme",
        field(
            "Can you work onsite at our Kings Cross office 2 days per week?",
            "buttons",
            &yn,
        ),
    );
    let web = says(&json!({"items": [{"id": id, "source": "saved", "saved": n + 1}]}));
    assert_eq!(e.auto(&web, &kb).answered, 1);
}

#[test]
fn a_failed_batch_leaves_the_questions_for_the_next_run() {
    let e = env("down");
    e.one("Acme", field("Why?", "text", &[]));
    let web = FakeTransport::default(); // 404
    let out = e.auto(&web, &e.kb());
    assert!(out.tried == 0 && out.error.is_some() && q::untried(&e.conn).unwrap() == 1);
    let none = q::auto_answer(&e.conn, &e.clock, &e.cfg, None, &e.kb(), q::AUTO_LIMIT).unwrap();
    assert!(
        none.tried == 0 && q::untried(&e.conn).unwrap() == 1,
        "nor without a router"
    );
}

#[test]
fn a_wrong_answer_is_undone_and_asked_again() {
    let e = env("undo");
    let label = "Have you worked at Snowflake in the past?";
    let id = e.one("Snowflake", field(label, "buttons", &["Yes", "No"]));
    e.answer(id, "Yes", true);
    assert_eq!(e.saved(label).unwrap(), "Yes");
    let note = q::undo(&e.conn, &e.clock, &e.cfg, id).unwrap();
    assert!(note.contains("отменён") && !note.contains("не было"), "{note}");
    assert!(e.card().0.contains("Вопрос 1 из 1") && e.saved(label).is_none());
    e.answer(id, "No", true);
    assert_eq!(e.saved(label).unwrap(), "No");
}

#[test]
fn a_tap_on_llm_moves_on_at_once_and_stops_after_failures() {
    let e = env("tap");
    let ask = |label| e.one("Acme", field(label, "textarea", &[]));
    let (first, second) = (ask("Tell us about a hard bug"), ask("Why Acme?"));
    assert!(q::queue_llm(&e.conn, &e.clock, first).unwrap().contains("в фоне"));
    let queue = Queue {
        conn: &e.conn,
        clock: &e.clock,
        cfg: &e.cfg.settings.queue,
    };
    q::queue_llm_task(&e.conn, &queue, first).unwrap();
    assert!(e.card().0.contains("Why Acme"));
    let task: String = e
        .conn
        .query_row("SELECT payload_json FROM tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(task, format!(r#"{{"qid": {first}}}"#));
    let fails = "UPDATE questions SET llm_queued_at = NULL, llm_fails = ? WHERE id = ?";
    e.conn
        .execute(fails, [e.cfg.policy.question_llm_max_fails, first])
        .unwrap();
    q::skip(&e.conn, &e.clock, second).unwrap();
    let (text, buttons) = e.card();
    assert!(text.contains("hard bug") && !data_of(&buttons).iter().any(|d| d.starts_with("q:l:")));
}

#[test]
fn the_llm_task_raises_an_outage_and_counts_bad_answers() {
    let e = env("task");
    let id = e.one("Acme", field("Why Acme?", "textarea", &[]));
    let run = |web: &FakeTransport| q::run_llm_task(&e.conn, &e.clock, &e.cfg, id, &e.router(web), &e.kb());
    assert!(matches!(
        run(&FakeTransport::default()),
        Err(LlmError::Unavailable { .. })
    ));
    assert_eq!(e.column(id, "llm_fails"), "0");
    run(&says(&json!({"answer": "I spent 9 years at Google."}))).unwrap();
    assert_eq!(
        (e.column(id, "llm_fails").as_str(), e.column(id, "state").as_str()),
        ("1", "open")
    );
}

#[test]
fn a_skipped_or_unfit_answer_is_asked_again() {
    let e = env("again");
    let pronouns = field("Pronouns", "text", &[]);
    let id = e.one("Acme", pronouns.clone());
    q::skip(&e.conn, &e.clock, id).unwrap();
    assert_eq!(e.record("app:b", "Sentry", &[pronouns]), [id]);
    assert_eq!(e.column(id, "state"), "open");

    let label = "Where did you first hear about this role?";
    let id = e.one("Acme", field(label, "text", &[]));
    e.answer(id, "Parsed from web", true);
    let listed = field(label, "combobox", &["LinkedIn", "Other job boards", "Referral"]);
    assert_eq!(e.record("app:1", "Acme", &[listed]), [id]);
    assert!(e.column(id, "state") == "open" && e.column(id, "options_json").contains("Other job boards"));
}

#[test]
fn a_test_task_is_not_an_inventory_assignment() {
    assert!(!q::is_work_item(
        "How much hands-on experience do you have owning IT asset management for a device fleet (inventory, \
         assignment, refresh, disposal)?"
    ));
    assert!(q::is_work_item("Please complete the take-home assignment"));
}

#[test]
fn a_typed_answer_must_fit_the_options() {
    let e = env("fit");
    let options = ["Cannot recall", "Top 50% at school", "Top 20% at school"];
    let id = e.one(
        "Canonical",
        field(
            "How did you perform in mathematics at high school?",
            "combobox",
            &options,
        ),
    );
    assert!(e.answer(id, "Good", true).contains("нет"));
    assert_eq!(e.column(id, "state"), "open");
}

#[test]
fn several_options_are_ticked() {
    let e = env("ticks");
    let options = ["Germany", "Poland", "Spain"];
    let id = e.one(
        "Stripe",
        field("Which countries could you work in?", "checkboxes", &options),
    );
    let (text, buttons) = e.card();
    assert!(text.contains("несколько") && buttons[0][0].1 == format!("q:m:{id}:0"));
    q::toggle(&e.conn, &e.clock, id, 0).unwrap();
    q::toggle(&e.conn, &e.clock, id, 2).unwrap();
    assert!(e.card().1[0][0].0.contains("✅ Germany"));
    let out = q::answer_selection(&e.conn, &e.clock, &e.cfg, id).unwrap();
    assert!(out.starts_with('✅') && e.column(id, "answer") == "Germany; Spain");
}

#[test]
fn an_llm_that_does_not_know_is_not_an_answer_and_rules_answer_the_rest() {
    let e = env("unknown");
    let id = e.one("Stripe", field("Tell us about your bonus history", "text", &[]));
    let out = e.answer(id, "The provided facts do not mention a bonus.", false);
    assert!(out.contains("не знает") && e.column(id, "state") == "open");

    let (kb, policy, today) = (e.kb(), Policy::default(), "2026-11-26".parse().unwrap());
    let rule = |label, kind, options: &[&str]| {
        let options: Vec<String> = options.iter().map(|o| (*o).to_owned()).collect();
        let question = Question {
            label,
            kind,
            options: &options,
            ..Question::default()
        };
        derive(&question, &kb, &policy, today).unwrap().unwrap()
    };
    let city = rule(
        "If located in the US, in what city and state do you reside?",
        "text",
        &[],
    );
    assert!(city.starts_with("Not applicable"));
    let employer = rule("Who is your current or previous employer?", "text", &[]);
    assert!(
        kb.roles
            .iter()
            .any(|r| r.kind == RoleKind::Job && r.employer == employer)
    );
    let chat = "Do you opt-in to receive WhatsApp messages from Stripe Recruiting?";
    assert_eq!(rule(chat, "radio", &["Yes", "No"]), "No");
}

#[test]
fn a_reminder_comes_every_two_hours_at_most() {
    let e = env("nudge");
    let due = || q::nudge_due(&e.conn, &e.clock).unwrap();
    assert!(due() && !due());
    e.clock.advance(7199);
    assert!(!due());
    e.clock.advance(1);
    assert!(due(), "{}", iso(e.clock.now()));
}
