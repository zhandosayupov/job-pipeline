//! The bot's plumbing with stand-in handlers: to measure its memory and to try the Python worker's client against it.
//!
//!     cargo run --release -p jobpipe-bot --example idle -- 127.0.0.1:8099 [jobpipe.db]
//!
//! With `--poll` it also polls for updates, from itself: a stand-in for Telegram, nothing leaves the machine.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;

use jobpipe_bot::http::{Response, Router, Server, ServerCfg, guarded};
use jobpipe_bot::poll::{Api, PollCfg, Polling};
use jobpipe_core::http::{Replay, Request, Transport, UreqTransport};
use jobpipe_core::{control, db};
use serde_json::{Value, json};

const TOKEN: &str = "test-token";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let addr = args.first().ok_or("usage: idle ADDR [DB] [--poll]")?;
    let db_path: Option<PathBuf> = args.get(1).filter(|a| !a.starts_with("--")).map(PathBuf::from);
    let done = Arc::new(AtomicBool::new(false));
    let bye = done.clone();
    let routes = Router::default()
        .get("/healthz", move |_| {
            let paused = match &db_path {
                Some(path) => control::is_paused(&db::open(path)?)?,
                None => false,
            };
            Ok(Response::json(&json!({"ok": true, "paused": paused})))
        })
        .post(
            "/stop",
            guarded(TOKEN, move |_| {
                bye.store(true, SeqCst);
                Ok(Response::json(&json!({})))
            }),
        )
        .post(
            "/worker/heartbeat",
            guarded(TOKEN, |r| {
                let body: Value = r.json()?;
                Ok(Response::json(
                    &json!({"paused": false, "view": false, "mute": false, "info": body["info"]}),
                ))
            }),
        )
        .get(
            "/worker/lease",
            guarded(TOKEN, |r| {
                let wait = r.query("wait").unwrap_or("25").parse::<f64>()?.clamp(0.0, 25.0);
                let task = r.wait_for(Duration::from_secs_f64(wait), Duration::from_secs(1), || {
                    Ok(r.query("platforms")
                        .map(|p| json!({"platform": p, "worker": r.query("worker")})))
                })?;
                Ok(Response::json(&json!({"task": task})))
            }),
        )
        .get(
            "/worker/code",
            guarded(TOKEN, |_| Ok(Response::json(&json!({"code": null})))),
        )
        .post(
            "/worker/resolve",
            guarded(TOKEN, |r| Ok(Response::json(&r.json::<Value>()?))),
        )
        .get(
            "/worker/artifact/{app}/{name}",
            guarded(TOKEN, |r| {
                if r.param("name") != "tex" {
                    return Err(Response::status(404).into());
                }
                Ok(Response::bytes(
                    200,
                    "application/x-tex",
                    r.param("app").as_bytes().to_vec(),
                ))
            }),
        )
        .post(
            "/worker/result",
            guarded(TOKEN, |r| {
                let form = r.multipart()?;
                let Some(payload) = form.get("json") else {
                    return Err(Response::text(400, "json part required first").into());
                };
                let payload: Value = serde_json::from_slice(payload)?;
                let shot = form.get("screenshot").map(<[u8]>::len);
                Ok(Response::json(
                    &json!({"outcome": payload["kind"], "app_id": payload["app_id"], "shot": shot}),
                ))
            }),
        );
    let routes = routes.post("/https/api.telegram.org/{bot}/getUpdates", |r| {
        let wait = r.json::<Value>()?["timeout"].as_u64().unwrap_or(0);
        r.wait_for(Duration::from_secs(wait), Duration::from_secs(1), || {
            Ok(None::<()>)
        })?;
        Ok(Response::json(&json!({"ok": true, "result": []})))
    });
    let server = Server::start(addr, ServerCfg::default(), routes)?;
    let polling = if args.iter().any(|a| a == "--poll") {
        let inner = UreqTransport::default();
        // a handshake that fails at once, only so that the TLS setup is in the measured memory
        let _ = inner.send(&Request {
            url: &format!("https://{}/", server.addr()),
            body: None,
            headers: &[],
            timeout: Duration::from_secs(2),
            follow_redirects: false,
        });
        let base = format!("http://{}", server.addr());
        let api = Arc::new(Api::new(Arc::new(Replay { base, inner }), "0:not-a-token"));
        Some(Polling::start(
            api,
            1,
            PollCfg::default(),
            Arc::new(|_: &Api, _| Ok(())),
        )?)
    } else {
        None
    };
    println!("listening on {}", server.addr());
    while !done.load(SeqCst) {
        std::thread::sleep(Duration::from_millis(200));
    }
    let polled = polling.is_none_or(|p| p.stop(Duration::from_secs(5)));
    println!("clean stop: {}", server.stop(Duration::from_secs(5)) && polled);
    Ok(())
}
