//! Starts the bot and the worker API and keeps them until the process is asked to stop (`bot/app.py: run_bot`).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use jobpipe_core::clock::{Clock, SystemClock};
use jobpipe_core::config::Config;
use jobpipe_core::http::{Transport, UreqTransport};
use jobpipe_core::notifier::{Buttons, Edited, Notifier, Quiet, Telegram};
use jobpipe_core::{Error, Result, db, log};
use serde_json::json;

use crate::dispatch::{COMMANDS, handle};
use crate::http::{Response, Router, Server, ServerCfg};
use crate::poll::{Api, PollCfg, Polling};
use crate::service::Service;
use crate::worker::WorkerApi;

type SharedTransport = Arc<dyn Transport + Send + Sync>;

/// How long the updates and requests in work may take after SIGTERM; systemd kills after 90 s.
const GRACE: Duration = Duration::from_secs(10);
const RELEASE_EVERY: Duration = Duration::from_secs(60);

/// The worker's alerts and results: they pass the mute mode (ADR 0037). For all threads, so it owns what it uses.
struct Owner {
    transport: SharedTransport,
    clock: Arc<dyn Clock + Send + Sync>,
    token: String,
    chat_id: i64,
    db_path: PathBuf,
    timezone: String,
}

impl Owner {
    fn quiet(&self) -> Quiet<'_, Telegram<'_>> {
        Quiet {
            inner: Telegram {
                transport: &*self.transport,
                token: self.token.clone(),
                chat_id: self.chat_id,
                sleep: std::thread::sleep,
            },
            db_path: self.db_path.clone(),
            clock: &*self.clock,
            timezone: self.timezone.clone(),
        }
    }
}

impl Notifier for Owner {
    fn send_card(&self, text: &str, silent: bool, buttons: &Buttons) -> bool {
        self.quiet().send_card(text, silent, buttons)
    }

    fn send_file(&self, path: &str, caption: &str) -> bool {
        self.quiet().send_file(path, caption)
    }

    fn can_edit(&self) -> bool {
        self.quiet().can_edit()
    }

    fn post(&self, text: &str, silent: bool, buttons: &Buttons) -> Option<i64> {
        self.quiet().post(text, silent, buttons)
    }

    fn edit(&self, message_id: i64, text: &str, buttons: &Buttons) -> Edited {
        self.quiet().edit(message_id, text, buttons)
    }

    fn pin(&self, message_id: i64) -> bool {
        self.quiet().pin(message_id)
    }
}

/// `/healthz`, which answers even when the database is broken, and the worker's routes when it has a token.
pub fn web_app(service: Arc<Service>, worker: Option<Arc<WorkerApi>>) -> Router {
    let router = Router::default().get("/healthz", move |_| {
        let body = service.health().unwrap_or_else(|e| {
            log::error("bot", "health check failed", json!({"error": e.to_string()}));
            json!({"ok": false, "error": "database"})
        });
        let status = if body["ok"] == json!(true) { 200 } else { 503 };
        Ok(Response::json_status(status, &body))
    });
    match worker {
        Some(worker) => worker.routes(router),
        None => router,
    }
}

pub fn run(cfg: Config, stop: &AtomicBool) -> Result<()> {
    let telegram = &cfg.settings.telegram;
    let token = cfg.secrets.get(&telegram.token_env).filter(|t| !t.is_empty());
    let (Some(token), Some(owner)) = (token, telegram.owner_id.filter(|id| *id != 0)) else {
        return Err(Error::Config(format!(
            "Telegram is not configured: set {} in secrets.env and telegram.owner_id in settings.yaml",
            telegram.token_env
        )));
    };
    let token = token.to_owned();
    drop(db::open(&cfg.db_path)?); // a wrong schema stops the start, not the first tap
    let cfg = Arc::new(cfg);
    let clock: Arc<dyn Clock + Send + Sync> = Arc::new(SystemClock);
    let transport: SharedTransport = Arc::new(UreqTransport::default());
    let service = Arc::new(Service::new(cfg.clone(), clock.clone(), transport.clone()));
    let quiet = Arc::new(Owner {
        transport: transport.clone(),
        clock: clock.clone(),
        token: token.clone(),
        chat_id: owner,
        db_path: cfg.db_path.clone(),
        timezone: cfg.settings.timezone.clone(),
    });
    let worker_token = cfg.secrets.get("WORKER_TOKEN").is_some_and(|t| !t.is_empty());
    let worker = worker_token.then(|| Arc::new(WorkerApi::new(cfg.clone(), clock, quiet, None)));
    let listen = (&*cfg.settings.http.host, cfg.settings.http.port);
    let io = |what: &'static str| move |e: std::io::Error| Error::Config(format!("{what}: {e}"));
    let server = Server::start(listen, ServerCfg::default(), web_app(service.clone(), worker))
        .map_err(io("the HTTP server did not start"))?;
    let data = json!({"host": listen.0, "port": listen.1});
    log::info("bot", "healthz listening", data);

    let api = Arc::new(Api::new(transport, token));
    if let Err(e) = api.set_commands(&COMMANDS) {
        log::error(
            "bot",
            "the menu of commands was not set",
            json!({"error": e.to_string()}),
        );
    }
    service.refresh_dashboard(); // no "started" message: the pin shows it
    let it = service.clone();
    let polling = Polling::start(
        api,
        owner,
        PollCfg::default(),
        Arc::new(move |api: &Api, event| handle(&it, api, event)),
    )
    .map_err(io("the polling did not start"))?;

    let mut released = Instant::now();
    while !stop.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(250));
        if released.elapsed() >= RELEASE_EVERY {
            service.release_held(); // a quiet that ends by itself sends its digest within a minute
            released = Instant::now();
        }
    }
    let done = std::thread::scope(|s| {
        let server = s.spawn(|| server.stop(GRACE));
        polling.stop(GRACE) & server.join().unwrap_or(false)
    });
    log::info("bot", "stopped", json!({"all_finished": done}));
    Ok(())
}
