//! `jobpipe-rs`: the commands ported to Rust so far (ADR 0049). Same names and output as `jobpipe`.

use std::process::ExitCode;

use jobpipe_collect::collector::Collector;
use jobpipe_core::clock::SystemClock;
use jobpipe_core::config::{self, Config};
use jobpipe_core::http::{Http, Replay, Transport, UreqTransport};
use jobpipe_core::notifier::{LogOnly, Notifier, Quiet, Telegram};
use jobpipe_core::{Error, Result, control, db, log};
use serde_json::json;

const USAGE: &str = "usage:
  jobpipe-rs check                              config and database schema, read-only
  jobpipe-rs run collect                        fetch the enabled sources set to `engine: rust`
      --sources hn,lever                        these sources instead, whatever their engine
      --replay http://127.0.0.1:PORT            recorded answers from this machine, not the network (tests)";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["check"] => check(),
        ["run", "collect", rest @ ..] => collect(rest),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log::error("cli", "command failed", json!({"error": e.to_string()}));
            eprintln!("jobpipe-rs: {}", log::Redactor::new([]).redact(&e.to_string()));
            ExitCode::FAILURE
        }
    }
}

fn load() -> Result<Config> {
    let cfg = config::load(&config::home()?)?;
    log::setup(&cfg.settings.log_level, cfg.secrets.values());
    Ok(cfg)
}

fn check() -> Result<()> {
    let cfg = load()?;
    db::open_read_only(&cfg.db_path)?;
    println!(
        "ok: config loads, the database is at schema version {}",
        db::SCHEMA_VERSION
    );
    Ok(())
}

/// Only this machine: the flag must not be a way to send the collector elsewhere.
fn is_loopback(url: &str) -> bool {
    url.strip_prefix("http://127.0.0.1:")
        .is_some_and(|port| port.parse::<u16>().is_ok())
}

fn collect(args: &[&str]) -> Result<()> {
    let (mut sources, mut replay) = (Vec::new(), None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it
            .next()
            .ok_or_else(|| Error::Invalid(format!("{flag} needs a value")))?;
        match *flag {
            "--sources" => sources = value.split(',').collect(),
            "--replay" if is_loopback(value) => replay = Some(*value),
            _ => return Err(Error::Invalid(format!("{flag} {value}\n{USAGE}"))),
        }
    }
    let cfg = load()?;
    if let Some(name) = sources.iter().find(|s| cfg.sources.sources.get(s).is_none()) {
        return Err(Error::Invalid(format!("no source {name:?} in sources.yaml")));
    }
    let conn = db::open(&cfg.db_path)?;
    let transport = UreqTransport::default();
    let recorded = replay.map(|base| Replay {
        base: base.to_owned(),
        inner: UreqTransport::default(),
    });
    let web: &dyn Transport = recorded.as_ref().map_or(&transport, |r| r);
    let http = Http::new(web, cfg.sources.http.http_cfg()?);
    let telegram = &cfg.settings.telegram;
    let notifier: Box<dyn Notifier> = match (cfg.secrets.get(&telegram.token_env), telegram.owner_id) {
        (Some(token), Some(chat_id)) if !token.is_empty() && chat_id != 0 => Box::new(Quiet {
            inner: Telegram {
                transport: &transport,
                token: token.into(),
                chat_id,
                sleep: std::thread::sleep,
            },
            db_path: cfg.db_path.clone(),
            clock: &SystemClock,
            timezone: cfg.settings.timezone.clone(),
        }),
        _ => Box::new(LogOnly),
    };
    let collector = Collector::new(
        &conn,
        &SystemClock,
        &cfg,
        &http,
        notifier.as_ref(),
        jiff::ZonedDateTime::now().date(),
    )?;
    for r in collector.run(&sources)? {
        let error = r.errors.first().map_or(String::new(), |e| {
            format!("  {}", e.chars().take(100).collect::<String>())
        });
        println!(
            "{:11} {:8} fetched {:4} new {:4} kept {:4} dropped {:4} closed {:3}{error}",
            r.source, r.status, r.fetched, r.new, r.kept, r.dropped, r.closed
        );
    }
    control::touch(&conn, &SystemClock, "collect")
}
