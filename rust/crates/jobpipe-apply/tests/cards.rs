//! The Python tests of the cards, the limits, the dashboard and the funnel (`test_protected_cards.py`,
//! `test_gates_funnel.py`, and what `test_apply.py` and `test_bot.py` have about them).
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use jobpipe_apply::cards::{self, Job};
use jobpipe_apply::{app_data, dashboard, funnel, limits, protect, status};
use jobpipe_core::clock::{Clock, FakeClock, iso};
use jobpipe_core::config::{CompanyCap, Config, LabelCfg, Policy, Protected, example, read};
use jobpipe_core::control::{put, set_flag};
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::events::{create, transition};
use jobpipe_core::notifier::{Edited, LogOnly, Recording};
use jobpipe_core::queue::Queue;
use jobpipe_core::states::Entity;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const GH: &str = "https://boards.greenhouse.io/acme/jobs/";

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
    cfg.home = std::env::temp_dir().join(format!("jobpipe-{name}-{}", std::process::id()));
    cfg.settings.label = LabelCfg::default();
    cfg.policy = Policy::default();
    Env {
        conn: memory_db(),
        clock: FakeClock::new("2026-11-26T06:00:00Z"),
        cfg,
    }
}

struct New<'a> {
    id: &'a str,
    company: &'a str,
    score: i64,
    protected: bool,
    url: &'a str,
}

/// An unprotected job of Acme that scored 85.
fn acme(id: &str) -> New<'_> {
    New {
        id,
        company: "Acme",
        score: 85,
        protected: false,
        url: "https://x/1",
    }
}

impl Env {
    /// Puts a job on the shortlist and returns its rowid.
    fn job(&self, j: &New) -> i64 {
        let label = json!({"label": {"score": j.score, "track": "hft", "visa": "explicit", "action": "apply_now",
            "visa_evidence": "we sponsor", "remote_scope": "n/a", "reason": "fits",
            "breakdown": {"level": 25, "stack": 25, "legal": 25, "comp": 2, "fresh": 8}}});
        let columns = [
            ("source", "greenhouse".to_owned().into()),
            ("kind", "ats".to_owned().into()),
            ("company", j.company.to_owned().into()),
            ("title", "C++ Engineer".to_owned().into()),
            ("url", j.url.to_owned().into()),
            ("protected", i64::from(j.protected).into()),
        ];
        create(
            &self.conn,
            &self.clock,
            Entity::Job,
            j.id,
            "system",
            &columns,
            &label,
        )
        .unwrap();
        for to in ["prefiltered", "labeled", "shortlisted"] {
            self.go(Entity::Job, j.id, to);
        }
        self.one("SELECT rowid FROM jobs WHERE id = ?", j.id)
    }

    fn go(&self, entity: Entity, id: &str, to: &str) {
        transition(&self.conn, &self.clock, entity, id, to, None, "system", None).unwrap();
    }

    fn application(&self, id: &str, job: &str) {
        let columns = [
            ("job_id", job.to_owned().into()),
            ("idempotency_key", format!("k:{id}").into()),
        ];
        create(
            &self.conn,
            &self.clock,
            Entity::Application,
            id,
            "system",
            &columns,
            &json!({}),
        )
        .unwrap();
    }

    fn one<T: rusqlite::types::FromSql>(&self, sql: &str, arg: &str) -> T {
        self.conn.query_row(sql, [arg], |r| r.get(0)).unwrap()
    }

    fn todo(&self, protected: bool) -> Vec<String> {
        let rows = cards::todo_rows(&self.conn, &self.clock, &self.cfg, protected).unwrap();
        rows.into_iter().map(|j: Job| j.id).collect()
    }

    fn act(&self, action: &str, rowid: i64) -> String {
        cards::handle_job_action(&self.conn, &self.clock, &self.cfg, action, rowid).unwrap()
    }

    fn undo(&self, action: &str, rowid: i64) -> String {
        cards::undo_job_action(&self.conn, &self.clock, &self.cfg, action, rowid).unwrap()
    }

    fn card(&self, protected: bool) -> (String, Vec<Vec<(String, String)>>) {
        cards::todo_card(&self.conn, &self.clock, &self.cfg, "", None, protected).unwrap()
    }

    fn auto(&self, make: bool) -> (usize, usize) {
        cards::auto_approve(&self.conn, &self.clock, &self.cfg, make).unwrap()
    }

    fn refresh(&self, n: &Recording) -> bool {
        dashboard::refresh(&self.conn, &self.cfg, &self.clock, n).unwrap()
    }
}

fn caps(list: &[(&str, i64)]) -> HashMap<String, CompanyCap> {
    let cap = |max| CompanyCap { max, days: 180 };
    list.iter().map(|(c, max)| ((*c).to_owned(), cap(*max))).collect()
}

#[test]
fn protecting_a_company_edits_the_file_and_marks_its_jobs() {
    let e = env("protect");
    e.job(&New {
        company: "Acme Corp",
        ..acme("gh:acme:1")
    });
    let dir = e.cfg.home.join("config");
    let today = "2026-11-26".parse().unwrap();
    let on = |name| protect::protect(&dir, &e.conn, &e.clock, today, name).unwrap();
    let off = |name| protect::unprotect(&dir, &e.conn, &e.clock, today, name).unwrap();
    let marked = || e.one::<bool>("SELECT protected FROM jobs WHERE id = ?", "gh:acme:1");
    assert!(on("Acme") && !on("acme") && marked());
    let file: Protected = read(&dir, "protected.yaml").unwrap();
    assert_eq!(file.companies[0].name, "Acme");
    assert!(off("ACME") && !off("Acme") && !marked());
    let kinds: String = e.one(
        "SELECT group_concat(kind) FROM events WHERE entity = ?",
        "protected",
    );
    assert_eq!(kinds, "added,removed");
}

#[test]
fn a_card_comes_once_above_the_threshold_or_for_a_protected_company() {
    let e = env("cards");
    e.job(&New {
        score: 90,
        ..acme("a")
    });
    e.job(&New {
        score: 65,
        ..acme("b")
    });
    e.job(&New {
        score: 20,
        protected: true,
        company: "Globex",
        ..acme("c")
    });
    let n = Recording::default();
    let ids = ["a", "b", "c"].map(str::to_owned);
    let send = || cards::send_cards(&e.conn, &n, &ids, 80, 10).unwrap();
    assert_eq!((send(), send()), (2, 0));
    let (texts, buttons) = (n.messages.borrow(), n.buttons.borrow());
    assert!(texts[0].contains("Оценка 90/100") && texts[0].contains("«we sponsor»"));
    assert!(texts[1].starts_with("🛡"));
    assert!(buttons[0][0][0].1.starts_with("j:go:") && buttons[1][0][0].1.starts_with("j:draft:"));
    let mut data = buttons.iter().flatten().flatten().map(|(_, d)| d);
    assert!(data.all(|d| d.len() <= 64), "Telegram's limit");
}

#[test]
fn cards_are_capped_per_run_best_first() {
    let e = env("capped");
    let ids: Vec<String> = (0..15).map(|i| format!("t:{i}")).collect();
    for (i, id) in ids.iter().enumerate() {
        let company = format!("Co{i}");
        e.job(&New {
            company: &company,
            score: i as i64,
            protected: true,
            ..acme(id)
        });
    }
    let n = Recording::default();
    assert_eq!(cards::send_cards(&e.conn, &n, &ids, 80, 10).unwrap(), 10);
    let texts = n.messages.borrow();
    assert!(texts[0].contains("Co14") && texts[10].contains("ещё 5"));
    let left = "SELECT count(*) FROM jobs WHERE json_extract(data_json, '$.card_sent') IS NULL AND id < ?";
    assert_eq!(e.one::<i64>(left, "z"), 5);
}

#[test]
fn a_tap_makes_the_application_or_skips_the_job() {
    let e = env("actions");
    let (a, b) = (e.job(&acme("a")), e.job(&acme("b")));
    let c = e.job(&New {
        protected: true,
        company: "Globex",
        ..acme("c")
    });
    assert!(e.act("go", a).contains("подача без тебя") && e.act("go", a).contains("уже создана"));
    let key: String = e.one("SELECT idempotency_key FROM applications WHERE job_id = ?", "a");
    assert_eq!(key, "apply:acme:a");
    let data = |job| -> Value {
        let raw: String = e.one("SELECT data_json FROM applications WHERE job_id = ?", job);
        serde_json::from_str(&raw).unwrap()
    };
    assert_eq!(
        data("a"),
        json!({"manual": false, "approved_cv": true}),
        "one decision"
    );
    assert!(e.act("skip", b).contains("пропущена"));
    assert_eq!(
        e.one::<String>("SELECT state FROM jobs WHERE id = ?", "b"),
        "skipped"
    );
    assert!(e.act("go", c).contains("только черновик") && e.act("draft", c).contains("подашь сам"));
    assert_eq!(data("c"), json!({"manual": true}));
    assert!(e.act("prot", a).contains("добавлена в protected"));
    assert!(e.act("go", 99999).contains("не найдена"));
}

#[test]
fn high_scores_go_to_work_without_a_tap() {
    let mut e = env("auto");
    let add = |e: &Env, id, score, company, protected, url: &str| {
        e.job(&New {
            id,
            company,
            score,
            protected,
            url,
        })
    };
    add(&e, "hi", 80, "Acme", false, &format!("{GH}1"));
    add(&e, "edge", 75, "Beta", false, &format!("{GH}2"));
    add(&e, "low", 74, "Gamma", false, &format!("{GH}3"));
    add(&e, "prot", 95, "Globex", true, &format!("{GH}4"));
    add(&e, "any", 90, "Delta", false, "https://delta.example/careers/5");
    e.conn
        .execute("UPDATE jobs SET source = 'wwr' WHERE id = 'any'", [])
        .unwrap();
    assert_eq!(e.auto(true), (0, 0), "off by default");
    e.cfg.policy.auto_approve_min_score = Some(75);
    assert_eq!(e.auto(true), (3, 0));
    let made = "SELECT group_concat(job_id) FROM (SELECT job_id FROM applications WHERE \
                json_extract(data_json, '$.auto_approved') AND json_extract(data_json, '$.approved_cv') \
                AND job_id != ? ORDER BY job_id)";
    assert_eq!(e.one::<String>(made, ""), "any,edge,hi");
    add(&e, "hi2", 85, "Acme", false, &format!("{GH}6"));
    assert_eq!(e.auto(true), (0, 0), "one automatic application per company");
    // an older ready application above the threshold is approved too
    e.application("app:low", "low");
    let score = "UPDATE jobs SET data_json = json_set(data_json, '$.label.score', 76) WHERE id = 'low'";
    e.conn.execute(score, []).unwrap();
    e.go(Entity::Application, "app:low", "tailoring");
    e.go(Entity::Application, "app:low", "ready");
    assert_eq!(e.auto(false), (0, 1));
    assert_eq!(e.auto(true), (0, 0), "nothing twice");
}

#[test]
fn the_queue_is_one_card_and_every_tap_can_be_taken_back() {
    let mut e = env("todo");
    e.cfg.policy.auto_approve_min_score = Some(75);
    let add = |id, score, company, protected| {
        e.job(&New {
            id,
            company,
            score,
            protected,
            url: &format!("{GH}{score}"),
        })
    };
    let (a, b) = (add("a", 70, "Acme", false), add("b", 65, "Beta", false));
    add("auto", 90, "Gamma", false); // goes by itself
    add("low", 40, "Low", false); // below todo_min_score
    let p = add("p", 95, "Globex", true);
    add("p2", 50, "Hooli", true);
    add("p3", 20, "Initech", true); // noise, below protected_min_score
    assert_eq!((e.todo(false), e.todo(true)), (names("a b"), names("p p2")));
    let (text, buttons) = e.card(true);
    assert!(text.contains("Protected ждут решения: 2") && buttons[0][0].1 == format!("tp:draft:{p}"));
    cards::todo_later(&e.conn, &e.clock, p).unwrap();
    assert_eq!(e.todo(true), names("p2 p"), "put off, not lost");
    assert!(e.undo("later", p).contains("снова первая"));
    let (text, buttons) = e.card(false);
    assert!(text.contains("Ждут решения: 2") && buttons[0][0].1 == format!("t:go:{a}"));
    let mut labels = buttons.iter().flatten().map(|(label, _)| label);
    assert!(
        !labels.any(|l| l.contains("Protect")),
        "a command only, never a button"
    );
    let note = e.act("skip", b);
    let (text, buttons) =
        cards::todo_card(&e.conn, &e.clock, &e.cfg, &note, Some(("skip", b)), false).unwrap();
    assert!(text.starts_with("⏭ Beta") && text.contains("Acme"));
    let back = vec![("↩️ Вернуть".to_owned(), format!("u:skip:{b}"))];
    assert_eq!(buttons.last(), Some(&back));
    assert!(e.undo("skip", b).contains("снова ждёт"));
    e.act("go", a);
    assert_eq!(e.todo(false), names("b"));
    assert!(e.undo("go", a).contains("отозвана") && e.todo(false) == names("a b"));
    assert!(e.act("go", a).contains("в работе"));
    let tries: i64 = e.one("SELECT count(*) FROM applications WHERE job_id = ?", "a");
    assert_eq!(tries, 2, "a fresh attempt with its own key");
    let sum = |ids: Vec<String>| cards::label_summary(&e.conn, &e.clock, &e.cfg, &ids).unwrap();
    let (text, buttons) = sum(names("auto b")).unwrap();
    assert!(text.contains("Новых в шортлисте: 2") && text.contains("сам (≥75): 1"));
    assert_eq!(buttons[0][0].1, "t:next:0");
    assert!(sum(Vec::new()).is_none());
}

fn names(s: &str) -> Vec<String> {
    s.split(' ').map(str::to_owned).collect()
}

#[test]
fn protected_starts_again_from_the_highest_score() {
    let e = env("restart");
    let globex = |id, score| New {
        company: "Globex",
        score,
        protected: true,
        ..acme(id)
    };
    e.job(&globex("low", 60));
    let high = e.job(&globex("high", 90));
    let other = e.job(&acme("other"));
    for rowid in [high, other] {
        cards::todo_later(&e.conn, &e.clock, rowid).unwrap();
    }
    assert_eq!(e.todo(true), names("low high"));
    cards::todo_restart(&e.conn, true).unwrap();
    assert_eq!(e.todo(true), names("high low"));
    let later: Option<String> = e.one(
        "SELECT json_extract(data_json, '$.later_at') FROM jobs WHERE id = ?",
        "other",
    );
    assert!(later.is_some(), "the other queue keeps its own");
}

#[test]
fn a_company_whose_limit_is_used_is_not_offered() {
    let mut e = env("limit");
    e.cfg.policy.company_caps = caps(&[("acme", 1)]);
    let beta = New {
        company: "Beta",
        ..acme("beta")
    };
    for j in [acme("sent"), acme("more"), beta] {
        e.job(&j);
    }
    e.application("app:sent", "sent");
    e.conn
        .execute("UPDATE applications SET state = 'applied'", [])
        .unwrap();
    assert_eq!(e.todo(false), names("beta"));
    e.application("app:more", "more");
    let allows = |id| limits::cap_allows(&e.conn, &e.clock, &e.cfg.policy, id).unwrap();
    assert!(!allows("app:more"));
    e.clock.advance(181 * 86400);
    assert!(allows("app:more"), "the cooldown is over");
}

#[test]
fn a_cyrillic_company_is_counted_and_the_better_score_gets_the_slot() {
    let mut e = env("cyrillic");
    e.cfg.policy.company_caps = caps(&[("default", 1)]);
    for (id, company, score) in [("1", "Ромашка", 61), ("2", "РОМАШКА", 90)] {
        e.job(&New {
            company,
            score,
            ..acme(id)
        });
        e.application(&format!("app:{id}"), id);
    }
    let allows = |id| limits::cap_allows(&e.conn, &e.clock, &e.cfg.policy, id).unwrap();
    assert!(allows("app:2") && !allows("app:1"));
    let cap = |c| limits::company_cap(&e.cfg.policy, c).map(|c| (c.max, c.days));
    assert_eq!(
        (cap(Some("Supabase")), cap(Some("")), cap(None)),
        (Some((1, 180)), None, None)
    );
}

#[test]
fn a_lookalike_host_is_just_a_site() {
    for (url, platform) in [
        ("https://job-boards.greenhouse.io/acme/jobs/1", "greenhouse"),
        ("https://boards.greenhouse.io/acme/jobs/1", "greenhouse"),
        ("https://jobs.lever.co/acme/1", "lever"),
        ("https://jobs.ashbyhq.com/acme/1", "ashby"),
        ("https://almaty.hh.kz/vacancy/1", "hh"),
        ("https://greenhouse.io.evil.example/x", "generic"),
        ("https://fakeashbyhq.com/x", "generic"),
        ("https://notjobs.lever.co.example/x", "generic"),
        ("https://evilhh.kz/vacancy/1", "generic"),
    ] {
        assert_eq!(limits::platform_of(url, None), Some(platform), "{url}");
    }
}

#[test]
fn a_host_that_refused_three_times_is_left_alone_for_a_day() {
    let e = env("host");
    let host = "job-boards.greenhouse.io";
    let refuse = || limits::note_refusal(&e.conn, &e.clock, host).unwrap();
    let paused = |h| limits::host_paused(&e.conn, &e.clock, h).unwrap();
    assert_eq!((refuse(), refuse(), paused(host)), (1, 2, false));
    assert_eq!((refuse(), paused(host)), (3, true));
    assert!(!paused("boards.greenhouse.io") && !paused(""), "only that host");
    e.clock.advance(25 * 3600);
    assert_eq!((paused(host), refuse()), (false, 1), "a new day, a new count");
}

#[test]
fn what_waits_for_the_owner_has_its_newest_screenshot() {
    let e = env("pending");
    let rowid = e.job(&acme("a"));
    e.application("app:a", "a");
    assert_eq!(
        limits::side_effect_key(&e.conn, "app:a").unwrap(),
        "k:app:a".to_owned()
    );
    assert!(limits::side_effect_key(&e.conn, "none").is_err());
    assert!(limits::pending_rows(&e.conn).unwrap().is_empty());
    for to in ["tailoring", "ready", "filling", "awaiting_approval"] {
        e.go(Entity::Application, "app:a", to);
    }
    let rows = limits::pending_rows(&e.conn).unwrap();
    assert_eq!((rows.len(), rows[0].rowid, rows[0].id.as_str()), (1, 1, "app:a"));
    let shot = || limits::pending_screenshot(&e.conn, rowid).unwrap();
    assert_eq!(shot(), None);
    std::fs::create_dir_all(&e.cfg.home).unwrap();
    let path = |name: &str| -> String {
        let p: PathBuf = e.cfg.home.join(name);
        p.to_str().unwrap().to_owned()
    };
    std::fs::write(path("submit.png"), b"png").unwrap();
    let mut data = app_data::load(&e.conn, "app:a").unwrap();
    data.set_screenshots(vec![path("fill.png"), path("submit.png"), path("gone.png")]);
    app_data::save(&e.conn, "app:a", &data).unwrap();
    assert_eq!(shot(), Some(path("submit.png")));
    assert_eq!(limits::pending_screenshot(&e.conn, 99).unwrap(), None);
}

#[test]
fn the_dashboard_is_one_pinned_message_edited_in_place() {
    let e = env("dashboard");
    let add = |id, company| e.job(&New { company, ..acme(id) });
    add("a", "Acme");
    let n = Recording::default();
    assert!(e.refresh(&n));
    let text = |id: i64| n.posted.borrow()[&id].0.clone();
    let first = text(1000);
    assert!(
        first.starts_with("📌 jobpipe") && first.contains("ждут решения: 1") && first.contains("Dry run")
    );
    e.clock.advance(3600);
    assert!(e.refresh(&n));
    assert_eq!(text(1000), first, "the clock alone is no change");
    add("b", "Beta");
    assert!(e.refresh(&n) && text(1000).contains("ждут решения: 2"));
    // a rate limit: the same message, tried again later
    add("c", "Gamma");
    n.edit_ends.set(Some(Edited::Later));
    assert!(e.refresh(&n) && *n.pinned.borrow() == [1000]);
    n.edit_ends.set(Some(Edited::Gone)); // deleted by the owner
    assert!(e.refresh(&n) && *n.pinned.borrow() == [1000, 1001]);
    assert!(text(1001).contains("ждут решения: 3"));
    assert!(
        !dashboard::refresh(&e.conn, &e.cfg, &e.clock, &LogOnly).unwrap(),
        "it cannot edit"
    );
    put(&e.conn, &e.clock, "dashboard.message_id", "odd").unwrap();
    put(&e.conn, &e.clock, "dashboard.hash", "").unwrap();
    assert!(dashboard::refresh(&e.conn, &e.cfg, &e.clock, &n).is_err());
}

#[test]
fn the_status_names_the_pause_and_the_queue() {
    let e = env("status");
    let queue = Queue {
        conn: &e.conn,
        clock: &e.clock,
        cfg: &e.cfg.settings.queue,
    };
    let text = || {
        let s = status::gather(&e.conn, &e.clock, &queue, "Asia/Almaty", "/none".as_ref()).unwrap();
        status::render(&s).unwrap()
    };
    assert!(text().contains("Пауза: нет") && text().contains("Очередь: пусто"));
    set_flag(&e.conn, &e.clock, "paused", "1", "owner").unwrap();
    let now = iso(e.clock.now());
    e.conn
        .execute(
            "INSERT INTO tasks(type, status, max_attempts, next_run_at, created_at, updated_at) \
             VALUES ('selftest.ok', 'pending', 3, ?1, ?1, ?1)",
            [now],
        )
        .unwrap();
    assert!(text().contains("ВКЛЮЧЕНА") && text().contains("Очередь: pending 1 · к запуску сейчас 1"));
}

#[test]
fn a_label_is_rated_once() {
    let e = env("rating");
    let rowid = e.job(&acme("a"));
    let (text, buttons) = cards::next_rating_card(&e.conn, 0.99).unwrap().unwrap();
    assert!(text.contains("1/30") && buttons[0][0].1 == format!("r:up:{rowid}"));
    let said = cards::record_rating(&e.conn, &e.clock, rowid, "up").unwrap();
    assert!(said.contains("1/1 (100%)"));
    assert!(cards::next_rating_card(&e.conn, 0.0).unwrap().is_none());
}

// --- the funnel -----------------------------------------------------------------------------------------------

/// An application that was sent and is in `state` now.
fn sent(e: &Env, id: &str, state: &str, (level, track, legal): (&str, &str, i64), years: Option<i64>) {
    e.job(&New {
        company: id,
        url: &format!("https://job-boards.greenhouse.io/{id}/jobs/1"),
        ..acme(id)
    });
    let label = json!({"level": level, "track": track, "score": 75, "breakdown": {"legal": legal}});
    let data = json!({"label": label, "req_years": years}).to_string();
    let now = iso(e.clock.now());
    e.conn
        .execute(
            "UPDATE jobs SET data_json = ?, posted_at = ? WHERE id = ?",
            params![data, now, id],
        )
        .unwrap();
    let app = format!("app:{id}");
    e.application(&app, id);
    e.conn
        .execute("UPDATE applications SET state = ? WHERE id = ?", [state, &app])
        .unwrap();
    e.conn
        .execute(
            "INSERT INTO events(ts, entity, entity_id, kind, to_state, actor) \
             VALUES (?, 'application', ?, 'transition', 'applied', 't')",
            [&now, &app],
        )
        .unwrap();
}

/// The groups of one dimension: sent, answered, rejected, silent, confirmed.
fn groups(e: &Env, dim: &str) -> BTreeMap<String, [i64; 5]> {
    let all = funnel::funnel(&e.conn).unwrap();
    let (_, groups) = all.into_iter().find(|(d, _)| *d == dim).unwrap();
    let row = |g: funnel::Group| [g.sent, g.answered, g.rejected, g.silent, g.confirmed];
    groups.into_iter().map(|(key, g)| (key, row(g))).collect()
}

const MID: (&str, &str, i64) = ("mid", "hft", 25);

#[test]
fn the_funnel_groups_answers() {
    let e = env("funnel");
    let senior = ("senior", "backend", 10);
    sent(&e, "a", "interview", MID, Some(3));
    sent(&e, "b", "rejected", MID, Some(3));
    sent(&e, "c", "applied", senior, Some(6));
    sent(&e, "d", "ghosted", senior, None);
    let of = |list: &[(&str, [i64; 5])]| -> BTreeMap<String, [i64; 5]> {
        list.iter().map(|(k, g)| ((*k).to_owned(), *g)).collect()
    };
    let want = of(&[("mid", [2, 1, 1, 0, 2]), ("senior", [2, 0, 0, 2, 0])]);
    assert_eq!(groups(&e, "level"), want);
    let years: Vec<String> = groups(&e, "years").into_keys().collect();
    assert_eq!(years, ["3 y", "5-6 y", "none"]);
    assert_eq!(groups(&e, "age"), of(&[("0-3 d", [4, 1, 1, 2, 2])]));
    assert_eq!(groups(&e, "platform"), of(&[("greenhouse", [4, 1, 1, 2, 2])]));
    let text = funnel::render(&funnel::funnel(&e.conn).unwrap(), 0);
    assert!(text.starts_with("sent applications: 4") && text.contains("senior"));
}

#[test]
fn a_submit_in_doubt_is_never_counted_as_sent() {
    let e = env("delivery");
    for (id, state) in [
        ("a", "applied"), // an "application received" mail came
        ("b", "rejected"),
        ("c", "applied"),
        ("d", "ghosted"),
        ("e", "submit_unknown"),
    ] {
        sent(&e, id, state, MID, None);
    }
    e.conn
        .execute_batch(
            "INSERT INTO conversations(id, application_id, channel, state, created_at, updated_at) \
             VALUES ('c:a', 'app:a', 'gmail', 'waiting', '', ''); \
             INSERT INTO messages(id, conversation_id, channel, direction, ext_id, ts, category, created_at) \
             VALUES ('m:a', 'c:a', 'gmail', 'in', '<a>', '', 'ack', '')",
        )
        .unwrap();
    let by = groups(&e, "delivery");
    assert_eq!((by["confirmed"][0], by["unconfirmed"][0]), (2, 2));
    assert_eq!(
        groups(&e, "level")["mid"],
        [4, 0, 1, 3, 2],
        "a receipt is not an answer"
    );
    let unknown = funnel::submit_unknown(&e.conn).unwrap();
    let text = funnel::render(&funnel::funnel(&e.conn).unwrap(), unknown);
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[1].contains("delivery confirmed: 2 of 4 sent") && lines[2].starts_with("submit_unknown: 1")
    );
}

#[test]
fn regate_moves_the_old_shortlist() {
    let mut e = env("regate");
    for (id, protected) in [("t:0", false), ("t:1", false), ("t:2", true)] {
        e.job(&New {
            protected,
            ..acme(id)
        });
    }
    let level = "UPDATE jobs SET data_json = json_set(data_json, '$.label.level', 'senior', '$.label.track', \
                 'backend', '$.description', 'We need 7+ years of experience in C++.')";
    e.conn.execute(level, []).unwrap();
    let states = |e: &Env| -> String { e.one("SELECT group_concat(state) FROM jobs WHERE id != ?", "") };
    let run = |e: &Env, dry| funnel::regate(&e.conn, &e.clock, &e.cfg, dry).unwrap();
    e.cfg.filters.max_required_years = None;
    let open = run(&e, false);
    assert_eq!((open.checked, open.skipped), (2, 0), "no gate is on");
    e.cfg.filters.max_required_years = Some(4);
    e.cfg.filters.years_exceptions = vec!["Acme".into()];
    assert_eq!(run(&e, true).skipped, 0);
    e.cfg.filters.years_exceptions.clear();
    assert_eq!(run(&e, true).reasons, BTreeMap::from([("years".to_owned(), 2)]));
    e.cfg.settings.label.senior_tracks = Some(vec!["hft".into()]);
    let dry = run(&e, true);
    assert_eq!((dry.checked, dry.skipped), (2, 2));
    assert_eq!(states(&e), "shortlisted,shortlisted,shortlisted");
    assert_eq!(run(&e, false).reasons, BTreeMap::from([("level".to_owned(), 2)]));
    assert_eq!(states(&e), "skipped,skipped,shortlisted");
    let gate = "SELECT json_extract(data_json, '$.label.gate') FROM jobs WHERE id = ?";
    assert_eq!(e.one::<String>(gate, "t:0"), "level:senior");
}
