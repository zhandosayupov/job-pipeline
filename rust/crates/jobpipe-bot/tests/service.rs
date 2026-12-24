//! What the golden walks do not reach: messages held by the mute mode, the health check, commands that need files.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

use jobpipe_bot::run::{run, web_app};
use jobpipe_bot::service::Service;
use jobpipe_core::clock::FakeClock;
use jobpipe_core::config::{Config, Secrets, example};
use jobpipe_core::control::{get_flag, is_paused};
use jobpipe_core::db;
use jobpipe_core::http::{Request, Response, Transport};
use jobpipe_core::notifier::mute;
use rusqlite::Connection;
use serde_json::Value;

#[derive(Default)]
struct Telegram(Mutex<Vec<(String, Value)>>);

impl Telegram {
    /// The texts of one method since the last look.
    fn texts(&self, method: &str) -> Vec<String> {
        let calls = std::mem::take(&mut *self.0.lock().unwrap());
        let calls = calls.into_iter().filter(|(m, _)| m == method);
        calls
            .map(|(_, body)| body["text"].as_str().unwrap_or("").to_owned())
            .collect()
    }
}

impl Transport for Telegram {
    fn send(&self, r: &Request) -> Result<Response, String> {
        let method = r.url.rsplit('/').next().unwrap().to_owned();
        self.0
            .lock()
            .unwrap()
            .push((method, r.body.cloned().unwrap_or_default()));
        Ok(Response {
            status: 200,
            content_type: "application/json".into(),
            location: None,
            retry_after: None,
            body: Box::new(&br#"{"ok": true, "result": {"message_id": 5}}"#[..]),
        })
    }
}

struct Env {
    home: PathBuf,
    clock: Arc<FakeClock>,
    telegram: Arc<Telegram>,
    service: Arc<Service>,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn config(home: &std::path::Path) -> Config {
    let mut cfg = example();
    (cfg.home, cfg.db_path) = (home.to_owned(), home.join("t.db"));
    cfg.settings.timezone = "Asia/Almaty".into();
    cfg.settings.telegram.owner_id = Some(7);
    cfg.secrets = Secrets::new([("TELEGRAM_BOT_TOKEN".to_owned(), "t".to_owned())].into());
    cfg
}

fn env(name: &str) -> Env {
    let home = std::env::temp_dir().join(format!("jobpipe-service-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let conn = Connection::open(home.join("t.db")).unwrap();
    db::testing::migrate(&conn).unwrap();
    let (clock, telegram) = (
        Arc::new(FakeClock::new("2026-11-26T06:00:00Z")),
        Arc::new(Telegram::default()),
    );
    let mut service = Service::new(Arc::new(config(&home)), clock.clone(), telegram.clone());
    service.dashboard_after = None;
    Env {
        home,
        clock,
        telegram,
        service: Arc::new(service),
    }
}

impl Env {
    fn conn(&self) -> Connection {
        db::open(&self.home.join("t.db")).unwrap()
    }
}

#[test]
fn unmute_sends_what_was_held_as_one_message() {
    let e = env("unmute");
    assert!(
        e.service
            .mute("30m")
            .unwrap()
            .contains("Тишина до 11:30 (30 мин)")
    );
    let conn = e.conn();
    mute::hold(&conn, &*e.clock, "🧩 captcha: https://x/1", false).unwrap();
    mute::hold(&conn, &*e.clock, "📨 card", true).unwrap();
    assert!(e.service.unmute().unwrap().contains("Придержано сообщений: 2"));
    let sent = e.telegram.texts("sendMessage");
    assert!(sent[0].contains("• 🧩 captcha: https://x/1"), "{sent:?}");
    assert_eq!(mute::held_count(&conn).unwrap(), 0);
    assert_eq!(e.service.unmute().unwrap(), "Тишины и не было.");
}

#[test]
fn a_quiet_that_ran_out_releases_its_digest_and_updates_the_pin() {
    let e = env("ran-out");
    e.service.mute("30m").unwrap();
    let conn = e.conn();
    mute::hold(&conn, &*e.clock, "held while it lasted", false).unwrap();
    e.service.release_held();
    assert!(e.telegram.texts("sendMessage").is_empty(), "still quiet");
    e.clock.advance(31 * 60);
    e.service.release_held();
    let sent = e.telegram.texts("sendMessage");
    assert!(sent[0].contains("held while it lasted"), "{sent:?}");
    assert!(
        sent[1].starts_with('📌') && !sent[1].contains("Тишина"),
        "{sent:?}"
    );
    assert_eq!(get_flag(&conn, mute::MUTE_UNTIL).unwrap().as_deref(), Some(""));
    e.service.release_held();
    assert!(e.telegram.texts("sendMessage").is_empty(), "once");
}

#[test]
fn a_config_that_does_not_load_keeps_the_old_one() {
    let e = env("reload");
    std::fs::create_dir_all(e.home.join("config")).unwrap();
    std::fs::write(e.home.join("config/settings.yaml"), "timezone: [").unwrap();
    assert!(e.service.reload().is_err());
    assert_eq!(e.service.cfg().settings.timezone, "Asia/Almaty");
}

/// One request, the way a health check makes it.
fn ask(addr: std::net::SocketAddr, path: &str) -> String {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn healthz_answers_also_without_a_database_and_there_is_no_api_without_a_token() {
    let e = env("health");
    let app = web_app(e.service.clone(), None);
    let server = jobpipe_bot::http::Server::start("127.0.0.1:0", Default::default(), app).unwrap();
    let up = ask(server.addr(), "/healthz");
    assert!(
        up.starts_with("HTTP/1.1 200") && up.contains(r#""ok": true"#),
        "{up}"
    );
    assert!(ask(server.addr(), "/worker/lease").starts_with("HTTP/1.1 404"));
    e.service.pause().unwrap();
    assert!(is_paused(&e.conn()).unwrap());
    std::fs::remove_file(e.home.join("t.db")).unwrap();
    let down = ask(server.addr(), "/healthz");
    assert!(
        down.starts_with("HTTP/1.1 503") && down.contains(r#""ok": false"#),
        "{down}"
    );
    assert!(server.stop(std::time::Duration::from_secs(5)));
}

#[test]
fn the_bot_does_not_start_without_telegram_or_a_database() {
    let home = std::env::temp_dir().join(format!("jobpipe-service-none-{}", std::process::id()));
    let stop = AtomicBool::new(false);
    stop.store(true, SeqCst);
    let mut cfg = config(&home);
    cfg.settings.telegram.owner_id = None;
    let web = Arc::new(Telegram::default());
    let why = run(cfg, web.clone(), &stop).unwrap_err().to_string();
    assert!(why.contains("Telegram is not configured"), "{why}");
    assert!(run(config(&home), web, &stop).is_err(), "no database");
}
