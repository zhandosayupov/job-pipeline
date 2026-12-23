//! A ping that cannot even be asked is a failed check, not the end of the self-check.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use jobpipe_core::clock::FakeClock;
use jobpipe_core::config::{Secrets, example};
use jobpipe_core::db;
use jobpipe_core::http::{Request, Response, Transport};
use jobpipe_core::notifier::Recording;
use jobpipe_services::llm::Router;
use jobpipe_services::selfcheck;
use rusqlite::Connection;

struct Offline;

impl Transport for Offline {
    fn send(&self, _: &Request) -> Result<Response, String> {
        Err("no network in tests".into())
    }
}

#[test]
fn a_missing_prompt_fails_the_llm_check_only() {
    let conn = Connection::open_in_memory().unwrap();
    db::testing::migrate(&conn).unwrap();
    let mut cfg = example();
    let keys = cfg
        .llm
        .providers
        .0
        .iter()
        .map(|(_, p)| (p.key_env.clone(), "k".to_owned()));
    cfg.secrets = Secrets::new(keys.collect());
    cfg.prompts_dir = "/nowhere".into();
    let clock = FakeClock::new("2026-11-26T06:00:00Z");
    let router = Router::new(&cfg, &conn, &clock, &Offline);
    let checks = selfcheck::run(&conn, &clock, &cfg, &Recording::default(), &router, &Offline).unwrap();
    assert!(checks.iter().any(|c| c.name == "llm" && !c.ok), "{checks:?}");
    assert!(checks.iter().any(|c| c.name == "queue"), "{checks:?}");
}
