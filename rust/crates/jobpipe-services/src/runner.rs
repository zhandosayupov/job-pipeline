//! `run queue` (`workers/runner.py`, `workers/handlers.py`): drains the due tasks this version can handle, then exits.
//! The tasks that need the inbox, the questions or the mail come in as [`Tasks`]; only known types are leased.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use jobpipe_core::clock::Clock;
use jobpipe_core::config::Config;
use jobpipe_core::control::{self, SideEffects};
use jobpipe_core::events::{Event, record};
use jobpipe_core::notifier::Notifier;
use jobpipe_core::pystr::head;
use jobpipe_core::queue::{Queue, Task, Want};
use jobpipe_core::{Error, Result, log};
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::lax::{Answer, Fields};
use crate::llm::{LlmError, Router};

/// Task types this runner handles.
pub const HANDLED: [&str; 4] = ["selftest.ok", "selftest.fail", "selftest.sleep", "llm.ping"];

/// How a handler ends when it does not succeed.
pub enum TaskError {
    /// The run is stopping or the kill switch is on: the task goes back untouched.
    Stopped,
    Failed(String),
}

impl From<Error> for TaskError {
    fn from(e: Error) -> Self {
        match e {
            Error::Paused => Self::Stopped,
            e => Self::Failed(e.to_string()),
        }
    }
}

impl From<LlmError> for TaskError {
    fn from(e: LlmError) -> Self {
        match e {
            LlmError::Other(e) => e.into(),
            e => Self::Failed(format!("LLMUnavailable: {e}")),
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub status: &'static str,
    pub done: usize,
    pub retried: usize,
    pub dead: usize,
}

pub struct PingOut {
    pub ok: bool,
    pub echo: String,
}

impl Answer for PingOut {
    fn read(f: &mut Fields) -> Self {
        Self {
            ok: f.boolean("ok"),
            echo: f.string("echo"),
        }
    }
}

/// Task types whose code lives in a crate above this one.
pub trait Tasks {
    fn kinds(&self) -> &'static [&'static str];

    /// `guard` is called before any external action; its [`Error::Paused`] gives the task back untouched.
    fn run(
        &self,
        task: &Task,
        fx: &SideEffects,
        guard: &dyn Fn() -> Result<()>,
    ) -> std::result::Result<(), TaskError>;
}

pub struct Runner<'a> {
    pub conn: &'a Connection,
    pub clock: &'a dyn Clock,
    pub cfg: &'a Config,
    pub router: &'a Router<'a>,
    pub notifier: &'a dyn Notifier,
    pub more: Option<&'a dyn Tasks>,
    /// Set by SIGTERM; handlers look at it in `guard`.
    pub stop: Arc<AtomicBool>,
}

impl Runner<'_> {
    /// Call before any external action and inside long loops.
    fn guard(&self) -> Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(Error::Paused);
        }
        control::guard(self.conn)
    }

    pub fn run(&self, max: Option<Duration>, types: &[&str]) -> Result<Summary> {
        control::reap_stale_runs(self.conn, self.clock)?;
        let mut sum = Summary {
            status: "ok",
            ..Summary::default()
        };
        if control::is_paused(self.conn)? {
            log::info("queue", "paused; queue run skipped", Value::Null);
            sum.status = "paused";
            return Ok(sum);
        }
        let run_id = control::start_run(self.conn, self.clock, "run queue")?;
        let max =
            max.unwrap_or_else(|| Duration::from_secs(self.cfg.settings.runner.max_seconds.max(0) as u64));
        let out = self.drain(run_id, Instant::now() + max, types, &mut sum);
        sum.status = match &out {
            Ok(()) if self.stop.load(Ordering::Relaxed) => "stopped",
            Ok(()) => "ok",
            Err(_) => "failed",
        };
        let info = json!({"done": sum.done, "retried": sum.retried, "dead": sum.dead});
        control::finish_run(self.conn, self.clock, run_id, sum.status, &info)?;
        out.map(|()| sum)
    }

    fn drain(&self, run_id: i64, deadline: Instant, types: &[&str], sum: &mut Summary) -> Result<()> {
        let fx = SideEffects {
            conn: self.conn,
            clock: self.clock,
            run_id: Some(run_id),
        };
        fx.orphaned_to_unknown()?;
        self.tell_unknown(&fx)?;
        let queue = Queue {
            conn: self.conn,
            clock: self.clock,
            cfg: &self.cfg.settings.queue,
        };
        for t in queue.reclaim_expired()?.1 {
            sum.dead += 1;
            self.tell_dead(&t, t.attempts, t.last_error.as_deref().unwrap_or(""));
        }
        let owner = format!("{}:{}:{run_id}", control::hostname(), std::process::id());
        let mine: Vec<&str> = HANDLED
            .iter()
            .chain(self.more.map_or(&[][..], Tasks::kinds))
            .copied()
            .filter(|t| types.is_empty() || types.contains(t))
            .collect();
        let want = Want {
            types: &mine,
            ..Want::default()
        };
        while !mine.is_empty() && Instant::now() < deadline {
            if control::is_paused(self.conn)? {
                self.stop.store(true, Ordering::Relaxed);
            }
            if self.stop.load(Ordering::Relaxed) {
                break;
            }
            let Some(task) = queue.lease(&owner, &want)? else {
                break;
            };
            match self.handle(&task, &fx) {
                Ok(()) => {
                    queue.complete(task.id)?;
                    sum.done += 1;
                    log::info("queue", "task done", json!({"task": task.id, "type": task.kind}));
                }
                Err(TaskError::Stopped) => {
                    queue.release(task.id)?;
                    self.stop.store(true, Ordering::Relaxed);
                }
                Err(TaskError::Failed(error)) => {
                    let out = queue.fail(task.id, &error, false)?;
                    if out.dead {
                        sum.dead += 1;
                        self.tell_dead(&task, out.attempts, &error);
                    } else {
                        sum.retried += 1;
                        let data = json!({"task": task.id, "type": task.kind, "retry_in_s": out.retry_in_s});
                        log::warning("queue", "task failed, will retry", data);
                    }
                }
            }
        }
        Ok(())
    }

    /// Tells the owner about interrupted actions, once each: marked only when delivered, so an outage of Telegram
    /// means another try in the next run.
    fn tell_unknown(&self, fx: &SideEffects) -> Result<()> {
        let keys = fx.unknown(true)?;
        if keys.is_empty() {
            return Ok(());
        }
        // submits wait in /pending with buttons: one short line for all of them
        let (apps, other): (Vec<&String>, Vec<&String>) = keys.iter().partition(|k| k.starts_with("apply:"));
        let mut sent = true;
        if !apps.is_empty() {
            let text = format!(
                "❓ Заявок с неизвестным исходом отправки: {}. Проверь в /pending (кнопки «Ушла / Не ушла»).",
                apps.len()
            );
            let open = vec![vec![("📨 Открыть".to_owned(), "p:next:0".to_owned())]];
            sent = self.notifier.send_card(&text, true, &open);
        }
        if !other.is_empty() {
            let list: Vec<String> = other.iter().map(|k| format!("• {k}")).collect();
            let text = format!(
                "Прерванные внешние действия, исход неизвестен (повторять не буду, нужно твоё решение):\n{}\n\
                 Решить: jobpipe effects resolve KEY done|failed|reset",
                list.join("\n")
            );
            sent = self.notifier.send(&text, false) && sent;
        }
        if sent {
            fx.mark_notified(&keys)?;
        }
        Ok(())
    }

    fn tell_dead(&self, task: &Task, attempts: i64, error: &str) {
        let data = json!({"task": task.id, "type": task.kind, "error": error});
        log::error("queue", "task dead-lettered", data);
        let text = format!(
            "Задача #{} ({}) ушла в dead-letter, попыток: {attempts}.\nПоследняя ошибка: {}",
            task.id,
            task.kind,
            head(error, 500)
        );
        self.notifier.send(&text, false);
    }

    fn note(&self, task: &Task, data: &Value) -> Result<()> {
        let e = Event {
            entity: "task",
            entity_id: &task.id.to_string(),
            kind: "note",
            actor: "system",
            data: Some(data),
            ..Event::default()
        };
        record(self.conn, self.clock, &e)?;
        Ok(())
    }

    fn handle(&self, task: &Task, fx: &SideEffects) -> std::result::Result<(), TaskError> {
        match task.kind.as_str() {
            "selftest.ok" => Ok(self.note(task, &json!({"selftest": "ok"}))?),
            "selftest.fail" => Err(TaskError::Failed(format!(
                "RuntimeError: selftest failure on attempt {}",
                task.attempts + 1
            ))),
            "selftest.sleep" => {
                let seconds = task.payload["seconds"].as_f64().unwrap_or(60.0).max(0.0);
                let end = Instant::now() + Duration::from_secs_f64(seconds);
                while Instant::now() < end {
                    self.guard()?;
                    std::thread::sleep(Duration::from_millis(200));
                }
                Ok(())
            }
            "llm.ping" => {
                let word = task.payload["word"].as_str().unwrap_or("pong");
                let r = self
                    .router
                    .complete_as::<PingOut>("ping", &[("word", word)], false)?;
                let data = json!({"provider": r.provider, "echo": r.data.echo, "ms": r.latency_ms});
                Ok(self.note(task, &data)?)
            }
            other => match self.more.filter(|m| m.kinds().contains(&other)) {
                Some(more) => more.run(task, fx, &|| self.guard()),
                None => Err(TaskError::Failed(format!("no handler for task type {other:?}"))),
            },
        }
    }
}
