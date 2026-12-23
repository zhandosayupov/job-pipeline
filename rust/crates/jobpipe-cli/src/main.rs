//! `jobpipe-rs`: the commands ported to Rust so far (ADR 0049, 0051). Same names, output and exit codes as `jobpipe`.

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use jobpipe_collect::collector::Collector;
use jobpipe_core::clock::SystemClock;
use jobpipe_core::config::{self, Config};
use jobpipe_core::http::{Http, Replay, Transport, UreqTransport};
use jobpipe_core::notifier::{LogOnly, Notifier, Quiet, Telegram, is_muted};
use jobpipe_core::{Error, Result, control, db, log};
use jobpipe_services::label::Labeler;
use jobpipe_services::llm::Router;
use jobpipe_services::runner::Runner;
use jobpipe_services::{backup, digest, remind, retention, selfcheck};
use serde_json::json;

const USAGE: &str = "usage:
  jobpipe-rs check                    config and database schema, read-only
  jobpipe-rs run collect              fetch the enabled sources set to `engine: rust`
      --sources hn,lever              these sources instead, whatever their engine
  jobpipe-rs run queue                the due tasks this version handles
      --types a,b  --max-seconds N
  jobpipe-rs run label                label the prefiltered jobs
      --limit N
  jobpipe-rs run digest [--dry-run]
  jobpipe-rs run retention [--dry-run]
  jobpipe-rs backup                   online copy, then the configured upload
  jobpipe-rs selfcheck
every command but `check`:
      --replay http://127.0.0.1:PORT  recorded answers from this machine, not the network (tests)";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (command, rest): (&str, &[&str]) = match args.as_slice() {
        [
            "run",
            what @ ("collect" | "queue" | "label" | "digest" | "retention"),
            rest @ ..,
        ] => (what, rest),
        [what @ ("check" | "backup" | "selfcheck"), rest @ ..] => (what, rest),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let flags = match Flags::parse(command, rest) {
        Ok(flags) => flags,
        Err(e) => {
            eprintln!("jobpipe-rs: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(command, &flags) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            log::error("cli", "command failed", json!({"error": e.to_string()}));
            eprintln!("jobpipe-rs: {}", log::Redactor::new([]).redact(&e.to_string()));
            ExitCode::FAILURE
        }
    }
}

#[derive(Default)]
struct Flags<'a> {
    replay: Option<&'a str>,
    sources: Vec<&'a str>,
    types: Vec<&'a str>,
    limit: Option<usize>,
    max_seconds: Option<Duration>,
    dry_run: bool,
}

impl<'a> Flags<'a> {
    /// Only the flags the command has: a flag that would be ignored is a mistake.
    fn parse(command: &str, args: &[&'a str]) -> std::result::Result<Self, String> {
        let mut out = Self::default();
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            if *flag == "--dry-run" && matches!(command, "digest" | "retention") {
                out.dry_run = true;
                continue;
            }
            let value = *it
                .next()
                .ok_or_else(|| format!("{flag}: unknown, or needs a value"))?;
            let bad = || format!("{flag} {value}: not understood");
            match (*flag, command) {
                ("--replay", c) if c != "check" && is_loopback(value) => out.replay = Some(value),
                ("--sources", "collect") => out.sources = value.split(',').collect(),
                ("--types", "queue") => out.types = value.split(',').collect(),
                ("--limit", "label") => out.limit = Some(value.parse().map_err(|_| bad())?),
                ("--max-seconds", "queue") => {
                    let seconds = value.parse().map_err(|_| bad())?;
                    out.max_seconds = Some(Duration::try_from_secs_f64(seconds).map_err(|_| bad())?);
                }
                _ => return Err(bad()),
            }
        }
        Ok(out)
    }
}

/// Only this machine: the flag must not be a way to send requests elsewhere.
fn is_loopback(url: &str) -> bool {
    url.strip_prefix("http://127.0.0.1:")
        .is_some_and(|port| port.parse::<u16>().is_ok())
}

/// The exit code.
fn run(command: &str, flags: &Flags) -> Result<u8> {
    let cfg = config::load(&config::home()?)?;
    log::setup(&cfg.settings.log_level, cfg.secrets.values());
    if command == "check" {
        db::open_read_only(&cfg.db_path)?;
        println!(
            "ok: config loads, the database is at schema version {}",
            db::SCHEMA_VERSION
        );
        return Ok(0);
    }
    let web: Box<dyn Transport> = match flags.replay {
        Some(base) => Box::new(Replay {
            base: base.to_owned(),
            inner: UreqTransport::default(),
        }),
        None => Box::new(UreqTransport::default()),
    };
    let (web, notifier) = (web.as_ref(), notifier(&cfg, web.as_ref()));
    let conn = if command == "selfcheck" {
        db::open_any_schema(&cfg.db_path)?
    } else {
        db::open(&cfg.db_path)?
    };
    let router = Router::new(&cfg, &conn, &SystemClock, web);
    let it = App {
        cfg: &cfg,
        conn: &conn,
        web,
        notifier: notifier.as_ref(),
        router: &router,
        flags,
    };
    let code = match command {
        "collect" => it.collect()?,
        "queue" => it.queue()?,
        "label" => it.label()?,
        "digest" => it.digest()?,
        "retention" => it.retention()?,
        "backup" => it.backup()?,
        _ => return it.selfcheck(),
    };
    if code == 0 {
        control::touch(&conn, &SystemClock, command)?;
    }
    Ok(code)
}

fn notifier<'a>(cfg: &Config, web: &'a dyn Transport) -> Box<dyn Notifier + 'a> {
    let telegram = &cfg.settings.telegram;
    match (cfg.secrets.get(&telegram.token_env), telegram.owner_id) {
        (Some(token), Some(chat_id)) if !token.is_empty() && chat_id != 0 => Box::new(Quiet {
            inner: Telegram {
                transport: web,
                token: token.into(),
                chat_id,
                sleep: std::thread::sleep,
            },
            db_path: cfg.db_path.clone(),
            clock: &SystemClock,
            timezone: cfg.settings.timezone.clone(),
        }),
        _ => Box::new(LogOnly),
    }
}

struct App<'a> {
    cfg: &'a Config,
    conn: &'a rusqlite::Connection,
    web: &'a dyn Transport,
    notifier: &'a dyn Notifier,
    router: &'a Router<'a>,
    flags: &'a Flags<'a>,
}

impl App<'_> {
    fn collect(&self) -> Result<u8> {
        let (cfg, sources) = (self.cfg, &self.flags.sources);
        if let Some(name) = sources.iter().find(|s| cfg.sources.sources.get(s).is_none()) {
            return Err(Error::Invalid(format!("no source {name:?} in sources.yaml")));
        }
        let http = Http::new(self.web, cfg.sources.http.http_cfg()?);
        let today = jiff::ZonedDateTime::now().date();
        let collector = Collector::new(self.conn, &SystemClock, cfg, &http, self.notifier, today)?;
        for r in collector.run(sources)? {
            let error = r.errors.first().map_or(String::new(), |e| {
                format!("  {}", e.chars().take(100).collect::<String>())
            });
            println!(
                "{:11} {:8} fetched {:4} new {:4} kept {:4} dropped {:4} closed {:3}{error}",
                r.source, r.status, r.fetched, r.new, r.kept, r.dropped, r.closed
            );
        }
        Ok(0)
    }

    fn queue(&self) -> Result<u8> {
        // the kill switch sends SIGTERM: the task in hand is given back, nothing is cut in the middle of a write
        let stop = Arc::new(AtomicBool::new(false));
        signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&stop))
            .map_err(|e| Error::Invalid(format!("SIGTERM handler: {e}")))?;
        let runner = Runner {
            conn: self.conn,
            clock: &SystemClock,
            cfg: self.cfg,
            router: self.router,
            notifier: self.notifier,
            stop,
        };
        let s = runner.run(self.flags.max_seconds, &self.flags.types)?;
        let data = json!({"status": s.status, "done": s.done, "retried": s.retried, "dead": s.dead});
        log::info("queue", "queue run finished", data);
        Ok(0)
    }

    fn label(&self) -> Result<u8> {
        let labeler = Labeler {
            conn: self.conn,
            clock: &SystemClock,
            cfg: self.cfg,
            router: self.router,
            notifier: self.notifier,
            sleep: std::thread::sleep,
        };
        let r = labeler.run(self.flags.limit)?;
        println!(
            "labeled {}, shortlisted {} (protected {}), skipped {}, failed batches {}{}",
            r.labeled,
            r.shortlisted,
            r.protected,
            r.skipped,
            r.failed_batches,
            if r.budget_stop {
                ", daily budget reached"
            } else {
                ""
            }
        );
        Ok(u8::from(r.failed_batches > 0 && r.labeled == 0))
    }

    fn digest(&self) -> Result<u8> {
        let (tz, max) = (&self.cfg.settings.timezone, self.cfg.sources.digest_max_items);
        if self.flags.dry_run {
            let d = digest::build(self.conn, &SystemClock, tz, max)?;
            println!("{}", d.messages.join("\n\n---\n\n"));
            return Ok(0);
        }
        if is_muted(self.conn, &SystemClock)? {
            println!("muted (/unmute): the digest waits, the jobs stay pending for the next digest");
            return Ok(0);
        }
        let Some(d) = digest::send(self.conn, &SystemClock, self.notifier, tz, max)? else {
            eprintln!("digest not delivered; jobs stay pending for the next digest");
            return Ok(1);
        };
        let (jobs, messages) = (d.job_ids.len(), d.messages.len());
        println!("digest sent: {jobs} jobs in {messages} message(s)");
        Ok(0)
    }

    fn retention(&self) -> Result<u8> {
        let (cfg, dry) = (&self.cfg.settings.retention, self.flags.dry_run);
        let mut counts = retention::run(self.conn, &SystemClock, cfg, dry)?;
        let shots =
            retention::prune_screenshots(self.cfg.data_dir(), &SystemClock, cfg.screenshots_days, dry);
        counts.push(("screenshots", shots));
        let said: Vec<String> = counts.iter().map(|(k, v)| format!("{k} {v}")).collect();
        let note = if dry { "dry run, nothing changed: " } else { "" };
        println!("{note}{}", said.join(", "));
        let counts: serde_json::Map<_, _> = counts
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.into()))
            .collect();
        log::info(
            "retention",
            "retention finished",
            json!({"dry_run": dry, "counts": counts}),
        );
        Ok(0)
    }

    fn backup(&self) -> Result<u8> {
        let cfg = &self.cfg.settings.backup;
        let path = backup::backup(
            self.conn,
            &self.cfg.data_dir().join("backups"),
            &SystemClock,
            cfg.keep,
        )?;
        println!("backup written: {}", path.display());
        if let Some(cmd) = cfg.upload_cmd.as_ref().filter(|c| !c.is_empty()) {
            if control::is_paused(self.conn)? {
                println!("paused: upload skipped");
            } else {
                backup::upload(&path, cmd)?;
                println!("uploaded");
            }
        }
        Ok(0)
    }

    fn selfcheck(&self) -> Result<u8> {
        let checks = selfcheck::run(
            self.conn,
            &SystemClock,
            self.cfg,
            self.notifier,
            self.router,
            self.web,
        )?;
        // hourly, also at night (the inbox runs 08-23)
        remind::remind(
            self.conn,
            &SystemClock,
            &self.cfg.settings.timezone,
            self.notifier,
        )?;
        for c in &checks {
            let (mark, sep) = (
                if c.ok { "ok  " } else { "FAIL" },
                if c.detail.is_empty() { "" } else { ": " },
            );
            println!("{mark} {}{sep}{}", c.name, c.detail);
        }
        Ok(u8::from(checks.iter().any(|c| !c.ok)))
    }
}
