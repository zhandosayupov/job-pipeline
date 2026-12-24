//! hh through the laptop worker: `tests/test_web_scan.py` and the raise cases of `tests/test_apply.py`.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::collections::HashMap;
use std::time::Duration;

use jobpipe_collect::collector::{Collector, SourceResult};
use jobpipe_collect::hh::{CHATS, RAISE, WEB_SCAN, end_raise_episode, hold_raise, note_login, queue_raise};
use jobpipe_core::clock::FakeClock;
use jobpipe_core::config::{Config, example};
use jobpipe_core::control::set_flag;
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::events::{Event, record};
use jobpipe_core::http::{FakeTransport, Http, HttpCfg};
use jobpipe_core::notifier::Recording;
use rusqlite::Connection;
use serde_json::{Value, json};

struct Bench {
    conn: Connection,
    clock: FakeClock,
    cfg: Config,
    owner: Recording,
}

fn bench(params: Value) -> Bench {
    let mut cfg = example();
    let mut hh = cfg.sources.sources.get("hh").unwrap().clone();
    hh.enabled = true;
    hh.params = params.as_object().unwrap().clone();
    cfg.sources.sources.0 = vec![("hh".into(), hh)];
    Bench {
        conn: memory_db(),
        clock: FakeClock::new("2026-11-26T06:00:00Z"),
        cfg,
        owner: Recording::default(),
    }
}

fn page() -> String {
    let state = json!({"vacancySearchResult": {"vacancies": [
        {"vacancyId": 101, "name": "C++ Developer", "company": {"visibleName": "Acme"}, "area": {"name": "Алматы"},
         "snippet": {"req": "Low latency C++."}, "links": {"desktop": "https://hh.kz/vacancy/101?query=c"}},
        {"vacancyId": 102, "name": "Java Developer", "company": {"name": "Beta"}},
    ]}});
    format!(
        r#"<template id="HH-Lux-InitialState">{}</template>"#,
        state.to_string().replace('"', "&quot;")
    )
}

impl Bench {
    fn collector<T>(&self, f: impl FnOnce(&Collector) -> T) -> T {
        let web = FakeTransport::default();
        let cfg = HttpCfg {
            user_agent: "t".into(),
            min_interval: Duration::ZERO,
            host_intervals: HashMap::new(),
            timeout: Duration::from_secs(1),
            respect_robots: true,
            retries: 0,
        };
        let http = Http::with_sleep(&web, cfg, |_| {});
        let today = "2026-11-26".parse().unwrap();
        f(&Collector::new(&self.conn, &self.clock, &self.cfg, &http, &self.owner, today).unwrap())
    }

    fn scan(&self, pages: Value) -> SourceResult {
        self.collector(|c| c.ingest_web_scan("hh", pages.as_array().unwrap()))
            .unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.conn
            .query_row(&format!("SELECT count(*) FROM {sql}"), [], |r| r.get(0))
            .unwrap()
    }

    fn raise(&self) -> bool {
        queue_raise(&self.conn, &self.clock, &self.cfg).unwrap()
    }

    /// The worker looked and raised this many.
    fn looked(&self, raised: i64) {
        self.conn
            .execute("UPDATE tasks SET status = 'done' WHERE type = ?", [RAISE])
            .unwrap();
        if raised > 0 {
            let event = Event {
                entity: "hh",
                entity_id: "resumes",
                kind: "raised",
                data: Some(&json!({"raised": raised, "error": ""})),
                ..Event::default()
            };
            record(&self.conn, &self.clock, &event).unwrap();
        }
    }
}

#[test]
fn a_scan_is_queued_once_an_hour_and_its_pages_are_ingested() {
    let b = bench(json!({"via": "worker", "max_pages": 1}));
    b.collector(|c| (c.run(&["hh"]).unwrap(), c.run(&["hh"]).unwrap()));
    assert_eq!(b.count(&format!("tasks WHERE type = '{WEB_SCAN}'")), 1);
    assert_eq!(b.count(&format!("tasks WHERE type = '{CHATS}'")), 1);
    let url = "https://hh.kz/search/vacancy";
    let res = b.scan(json!([{"url": url, "html": page()}, {"url": "https://hh.kz/p1", "error": "Timeout"}]));
    assert_eq!((res.fetched, res.new, res.status.as_str()), (2, 2, "partial"));
    assert_eq!(res.errors, ["https://hh.kz/p1: Timeout"]);
    assert_eq!(b.count("jobs WHERE source = 'hh' AND country = 'KZ'"), 2);
    assert_eq!(b.scan(json!([{"url": url, "html": page()}])).new, 0); // the same page again
}

#[test]
fn a_captcha_or_an_unknown_page_is_blocked_not_bypassed() {
    let b = bench(json!({"via": "worker"}));
    let res = b.scan(json!([{"url": "u", "error": "captcha or bot check: left for the owner"}]));
    assert_eq!((res.status.as_str(), res.new), ("blocked", 0));
    assert!(b.owner.messages.borrow()[0].contains("hh заблокировал"));
    assert_eq!(
        b.scan(json!([{"url": "u", "html": "<html>login</html>"}])).status,
        "blocked"
    );
    assert_eq!(b.scan(json!([{"url": "u", "error": "Timeout"}])).status, "error");
}

#[test]
fn a_look_about_every_half_hour_and_one_at_a_time() {
    let b = bench(json!({}));
    assert!(b.raise() && !b.raise()); // one waits for the worker already
    b.looked(0);
    b.clock.advance(15 * 60);
    assert!(!b.raise()); // too soon
    b.clock.advance(15 * 60);
    assert!(b.raise());
    for _ in 0..12 {
        b.clock.advance(30 * 60); // the worker is away
        assert!(!b.raise());
    }
    assert_eq!(
        b.count("side_effects WHERE kind = 'hh_raise' AND status = 'planned'"),
        2
    );
}

#[test]
fn the_next_look_comes_when_hh_frees_a_resume() {
    let b = bench(json!({}));
    assert!(b.raise());
    b.looked(3); // free again in four hours
    b.clock.advance(3 * 3600 + 50 * 60);
    assert!(b.raise()); // an ordinary look, ten minutes too early
    b.looked(0);
    b.clock.advance(15 * 60);
    assert!(b.raise()); // due: no waiting for the gap
    b.looked(0);
    b.clock.advance(15 * 60);
    assert!(!b.raise()); // asked once
}

#[test]
fn no_look_without_the_source_against_the_switch_or_in_a_pause() {
    let mut b = bench(json!({"raise_resumes": false}));
    assert!(!b.raise());
    b.cfg.sources.sources.0.clear();
    assert!(!b.raise());
    let b = bench(json!({}));
    set_flag(&b.conn, &b.clock, "paused", "1", "owner").unwrap();
    assert!(!b.raise());
    set_flag(&b.conn, &b.clock, "paused", "0", "owner").unwrap();
    assert!(b.raise());
}

#[test]
fn a_captcha_holds_the_raise_and_is_told_once_per_episode() {
    let b = bench(json!({}));
    let hold = |raised: Value| hold_raise(&b.conn, &b.clock, &b.owner, &raised).unwrap();
    hold(json!(2));
    hold(json!(null));
    assert_eq!(b.owner.messages.borrow().len(), 1);
    assert!(b.owner.messages.borrow()[0].contains("До проверки поднято: 2. Ничего не обхожу"));
    b.clock.advance(3 * 3600);
    assert!(!b.raise());
    b.clock.advance(3601);
    assert!(b.raise());
    end_raise_episode(&b.conn, &b.clock).unwrap();
    hold(json!(0));
    assert_eq!(b.owner.messages.borrow().len(), 2);
    assert!(!b.owner.messages.borrow()[1].contains("До проверки"));
}

#[test]
fn a_signed_out_hh_is_told_once_a_day_until_a_page_is_read() {
    let b = bench(json!({}));
    let note = |e: &str| note_login(&b.conn, &b.clock, &b.owner, e).unwrap();
    let told = || b.owner.messages.borrow().len();
    note("Timeout");
    assert_eq!(told(), 0);
    note("sign in to hh needed: x");
    b.clock.advance(23 * 3600);
    note("sign in to hh needed: x");
    note("Timeout"); // says nothing about the sign-in
    assert_eq!(told(), 1);
    b.clock.advance(3601);
    note("sign in to hh needed: x");
    assert_eq!(told(), 2);
    note("");
    note("sign in to hh needed: x");
    assert_eq!(told(), 3);
    assert!(b.owner.messages.borrow()[0].contains(".venv\\Scripts\\jobpipe worker --login hh"));
}
