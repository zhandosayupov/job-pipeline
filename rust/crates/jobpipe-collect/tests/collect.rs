//! The collector end to end on a real SQLite database, with scripted answers instead of the network.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::collections::HashMap;
use std::time::Duration;

use jobpipe_collect::collector::{Collector, SourceResult};
use jobpipe_core::clock::FakeClock;
use jobpipe_core::config::{Company, Config, Engine, example};
use jobpipe_core::control::set_flag;
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::http::{FakeTransport, Http, HttpCfg};
use jobpipe_core::notifier::Recording;
use rusqlite::Connection;
use serde_json::{Value, json};

struct Bench {
    conn: Connection,
    clock: FakeClock,
    cfg: Config,
    web: FakeTransport,
    owner: Recording,
}

fn company(name: &str, token: &str) -> Company {
    Company {
        name: name.into(),
        ats: "greenhouse".into(),
        token: token.into(),
        priority: None,
        enabled: true,
    }
}

impl Bench {
    fn new() -> Self {
        let mut cfg = example();
        cfg.companies.companies = vec![company("Acme", "acme")];
        Self {
            conn: memory_db(),
            clock: FakeClock::new("2026-11-26T06:00:00Z"),
            cfg,
            web: FakeTransport::default(),
            owner: Recording::default(),
        }
    }

    fn board(&self, token: &str, jobs: &[(i64, &str, &str)]) {
        let jobs: Vec<Value> = jobs
            .iter()
            .map(|(id, title, text)| {
                json!({"id": id, "title": title, "absolute_url": format!("https://x/{id}"),
                       "location": {"name": "Amsterdam, Netherlands"}, "content": text})
            })
            .collect();
        let body = json!({"jobs": jobs}).to_string();
        self.web.set(
            &format!("/boards/{token}/"),
            Ok((200, "application/json", body.as_bytes())),
        );
    }

    fn run(&self) -> Vec<SourceResult> {
        self.collect(&["greenhouse"])
    }

    /// The parameters of a source, which is then the only one in sources.yaml besides Greenhouse.
    fn source(&mut self, name: &str, params: Value) {
        let mut cfg = self.cfg.sources.sources.get(name).unwrap().clone();
        cfg.params = params.as_object().unwrap().clone();
        cfg.enabled = true;
        self.cfg.sources.sources.0.retain(|(n, _)| n == "greenhouse");
        self.cfg.sources.sources.0.push((name.into(), cfg));
    }

    fn collect(&self, sources: &[&str]) -> Vec<SourceResult> {
        self.clock.advance(7200);
        let cfg = HttpCfg {
            user_agent: "t".into(),
            min_interval: Duration::ZERO,
            host_intervals: HashMap::new(),
            timeout: Duration::from_secs(1),
            respect_robots: true,
            retries: 0,
        };
        let http = Http::with_sleep(&self.web, cfg, |_| {});
        let today = "2026-11-26".parse().unwrap();
        Collector::new(&self.conn, &self.clock, &self.cfg, &http, &self.owner, today)
            .unwrap()
            .run(sources)
            .unwrap()
    }

    fn state(&self, id: i64) -> (String, Option<String>) {
        self.conn
            .query_row(
                "SELECT state, drop_rule FROM jobs WHERE id = ?",
                [format!("greenhouse:acme:{id}")],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }
}

const DEV: &str = "C++ Software Engineer";

#[test]
fn new_known_dropped_and_closed() {
    let b = Bench::new();
    b.board(
        "acme",
        &[
            (1, DEV, "Low latency."),
            (2, "Account Executive", ""),
            (3, "Go Developer", ""),
        ],
    );
    let r = &b.run()[0];
    assert_eq!(
        (r.status.as_str(), r.fetched, r.new, r.kept, r.dropped),
        ("ok", 3, 3, 2, 1)
    );
    assert_eq!(b.state(1), ("prefiltered".into(), None));
    assert_eq!(b.state(2), ("dropped".into(), Some("title_not_eng".into())));

    b.board("acme", &[(1, DEV, "Low latency.")]);
    let r = &b.run()[0];
    assert_eq!((r.fetched, r.new, r.closed), (1, 0, 1));
    assert_eq!(
        (b.state(3).0.as_str(), b.state(2).0.as_str()),
        ("closed", "dropped")
    );
    assert_eq!(
        b.count("SELECT COUNT(*) FROM jobs WHERE last_seen = '2026-11-26T10:00:00.000000Z'"),
        1
    );
    assert_eq!(
        b.count("SELECT COUNT(*) FROM events WHERE kind = 'transition'"),
        4
    );
    assert_eq!(b.count("SELECT COUNT(*) FROM runs WHERE status = 'ok'"), 2);
}

#[test]
fn a_failed_board_closes_nothing() {
    let mut b = Bench::new();
    b.cfg.companies.companies.push(company("Other", "other"));
    b.board("acme", &[(1, DEV, "")]);
    b.board("other", &[(9, DEV, "")]);
    b.run();
    b.web.set("/boards/acme/", Ok((500, "", b"")));
    assert_eq!(
        (b.run()[0].status.as_str(), b.state(1).0.as_str()),
        ("partial", "prefiltered")
    );
    b.web.set(
        "/boards/acme/",
        Ok((200, "application/json", br#"{"jobs": [{"title": "x"}]}"#)),
    );
    assert_eq!(
        (b.run()[0].status.as_str(), b.state(1).0.as_str()),
        ("partial", "prefiltered")
    );
}

#[test]
fn the_same_job_twice_is_kept_once() {
    let b = Bench::new();
    b.board("acme", &[(1, DEV, ""), (2, DEV, "")]);
    let r = &b.run()[0];
    assert_eq!((r.kept, r.dropped), (1, 1));
    assert_eq!(b.state(2), ("dropped".into(), Some("duplicate".into())));
    assert_eq!(
        b.count("SELECT COUNT(*) FROM jobs WHERE duplicate_of = 'greenhouse:acme:1'"),
        1
    );
}

#[test]
fn a_protected_company_is_marked_and_told() {
    let mut b = Bench::new();
    b.cfg.companies.companies = vec![company("Optiver", "acme")];
    b.board("acme", &[(1, DEV, "")]);
    assert_eq!(b.run()[0].protected, 1);
    assert_eq!(b.count("SELECT protected FROM jobs"), 1);
    assert!(b.owner.messages.borrow()[0].starts_with("🛡 Protected: Optiver — C++ Software Engineer\n"));
}

#[test]
fn a_block_is_told_once_and_errors_after_three_runs() {
    let b = Bench::new();
    b.web.set("/boards/acme/", Ok((429, "", b"")));
    assert_eq!(b.run()[0].status, "blocked");
    b.run();
    assert_eq!(b.owner.messages.borrow().len(), 1);
    assert!(b.owner.messages.borrow()[0].starts_with("⛔ Источник greenhouse"));

    let b = Bench::new();
    b.web.set("/boards/acme/", Ok((500, "", b"")));
    for told in [0, 0, 1, 1] {
        b.run();
        assert_eq!(b.owner.messages.borrow().len(), told);
    }
    b.board("acme", &[]);
    b.run();
    assert_eq!(
        b.owner.messages.borrow().last().unwrap(),
        "Источник greenhouse снова работает."
    );
}

#[test]
fn the_kill_switch_stops_it_before_the_first_request() {
    let b = Bench::new();
    set_flag(&b.conn, &b.clock, "paused", "1", "owner").unwrap();
    assert!(b.run().is_empty());
    assert!(b.web.seen.borrow().is_empty());
    assert_eq!(b.count("SELECT COUNT(*) FROM runs"), 0);
}

#[test]
fn a_job_left_half_way_by_a_crash_is_finished() {
    let b = Bench::new();
    b.board("acme", &[]);
    for (id, title) in [("hn:1", DEV), ("hn:2", "Sales lead")] {
        b.conn
            .execute(
                "INSERT INTO jobs(id, state, source, kind, company, title, url, data_json, created_at, updated_at, \
                 fingerprint) VALUES (?, 'discovered', 'hn', 'community', 'Acme', ?, 'https://x', \
                 '{\"description\": null}', '', '', 'acme|t|')",
                [id, title],
            )
            .unwrap();
    }
    b.run();
    let state = |id: &str| -> String {
        b.conn
            .query_row("SELECT state FROM jobs WHERE id = ?", [id], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(
        (state("hn:1").as_str(), state("hn:2").as_str()),
        ("prefiltered", "dropped")
    );
}

#[test]
fn without_names_only_the_sources_set_to_rust() {
    let mut b = Bench::new();
    b.board("acme", &[]);
    b.source("telegram", json!({"channels": []}));
    assert!(b.collect(&[]).is_empty());
    b.cfg.sources.sources.0[0].1.engine = Engine::Rust;
    let names: Vec<_> = b.collect(&[]).into_iter().map(|r| r.source).collect();
    assert_eq!(names, ["greenhouse"]);
    b.cfg.sources.sources.0[0].1.enabled = false;
    assert!(b.collect(&[]).is_empty());
    assert_eq!(b.collect(&["telegram"])[0].status, "ok");
}

#[test]
fn a_channel_is_read_from_the_last_post_on() {
    let post = |id: i64| {
        format!(
            r#"<div class="tgme_widget_message" data-post="ch/{id}"><div class="tgme_widget_message_text">C++ developer {id}</div></div>"#
        )
    };
    let mut b = Bench::new();
    b.source("telegram", json!({"channels": ["ch"]}));
    b.web.set(
        "t.me/s/ch",
        Ok((200, "text/html", (post(1) + &post(2)).as_bytes())),
    );
    assert_eq!(b.collect(&["telegram"])[0].new, 2);
    b.web.set(
        "t.me/s/ch",
        Ok((200, "text/html", (post(2) + &post(3)).as_bytes())),
    );
    assert_eq!(b.collect(&["telegram"])[0].fetched, 1);
    assert_eq!(
        b.count("SELECT CAST(value AS INTEGER) FROM source_cursors WHERE key = 'last_id:ch'"),
        3
    );
}

#[test]
fn hh_is_queued_for_the_worker_once_an_hour() {
    let mut b = Bench::new();
    b.source(
        "hh",
        json!({"via": "worker", "areas": ["kz"], "queries": ["c++"], "max_pages": 1}),
    );
    assert_eq!(b.collect(&["hh"])[0].status, "ok");
    assert!(b.web.seen.borrow().is_empty());
    assert_eq!(b.count("SELECT COUNT(*) FROM tasks WHERE status = 'pending'"), 2); // the pages and the chats
    b.collect(&["hh"]); // two hours later: the new scan replaces the one still waiting
    assert_eq!(
        b.count("SELECT COUNT(*) FROM tasks WHERE type = 'scan.web' AND status = 'pending'"),
        1
    );
    assert_eq!(
        b.count("SELECT COUNT(*) FROM tasks WHERE last_error = 'superseded by a newer scan'"),
        1
    );
}

#[test]
fn a_who_is_hiring_post_leads_to_the_employers_form() {
    let mut b = Bench::new();
    b.board("acme", &[(1, "Backend Developer", "")]);
    b.run();
    b.source("hn", json!({"queries": ["c++"]}));
    let hits = json!({"hits": [{"objectID": "9", "title": "Ask HN: Who is hiring?"}]});
    b.web.set(
        "search_by_date",
        Ok((200, "application/json", hits.to_string().as_bytes())),
    );
    let comment = |id: &str, company: &str, link: &str| {
        json!({"objectID": id, "parent_id": 9, "comment_text":
               format!(r#"{company} | C++ Engineer | Berlin<p>Apply: <a href="{link}">here</a>"#)})
    };
    // the second one links to the job we have from the company's own board
    let form = "https://jobs.lever.co/beta/1";
    let hits = json!({"hits": [comment("10", "Beta", form), comment("11", "Gamma", "https://x/1"),
                               {"objectID": "12", "parent_id": 10, "comment_text": "a reply"}]});
    b.web.set(
        "api/v1/search?",
        Ok((200, "application/json", hits.to_string().as_bytes())),
    );
    let r = &b.collect(&["hn"])[0];
    assert_eq!((r.fetched, r.kept, r.dropped), (2, 1, 1), "{:?}", r.errors);
    assert_eq!(
        b.count(&format!(
            "SELECT COUNT(*) FROM jobs WHERE id = 'hn:10' AND url = '{form}'"
        )),
        1
    );
    assert_eq!(
        b.count("SELECT COUNT(*) FROM jobs WHERE id = 'hn:11' AND duplicate_of = 'greenhouse:acme:1'"),
        1
    );
}

#[test]
fn a_career_site_closes_only_what_left_its_sitemap() {
    let sitemap = |ids: &[i64]| {
        let urls: String = ids
            .iter()
            .map(|i| format!("<url><loc>https://jobs.acme.example/v/{i}</loc></url>"))
            .collect();
        format!(r#"<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">{urls}</urlset>"#)
    };
    let mut b = Bench::new();
    b.source(
        "careers",
        json!({"sites": [{"key": "acme", "sitemap": "https://jobs.acme.example/map.xml", "max_new": 2}]}),
    );
    let page =
        r#"<script type="application/ld+json">{"@type": "JobPosting", "title": "C++ Engineer"}</script>"#;
    b.web.set("/v/", Ok((200, "text/html", page.as_bytes())));
    b.web.set(
        "/map.xml",
        Ok((200, "application/xml", sitemap(&[1, 2, 3]).as_bytes())),
    );
    assert_eq!(b.collect(&["careers"])[0].new, 2);
    let r = &b.collect(&["careers"])[0];
    assert_eq!((r.new, r.closed), (1, 0)); // the third page, on the next run
    b.web.set(
        "/map.xml",
        Ok((200, "application/xml", sitemap(&[2, 3]).as_bytes())),
    );
    assert_eq!(b.count("SELECT COUNT(*) FROM jobs"), 3);
    assert_eq!(b.collect(&["careers"])[0].closed, 1);
    b.web.set("/map.xml", Ok((200, "text/html", b"busy")));
    let r = &b.collect(&["careers"])[0];
    assert_eq!((r.status.as_str(), r.closed), ("error", 0));
}
