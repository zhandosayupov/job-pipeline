//! The collector end to end on a real SQLite database, with scripted answers instead of the network.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::collections::HashMap;
use std::time::Duration;

use jobpipe_collect::collector::{Collector, SourceResult};
use jobpipe_core::clock::FakeClock;
use jobpipe_core::config::{Company, Config, example};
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
            .run(&["greenhouse"])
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
