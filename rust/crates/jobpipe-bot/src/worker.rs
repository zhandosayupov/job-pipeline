//! What the laptop worker and the Telegram userbot ask of the VM (`api/worker.py`, ADR 0006): heartbeats, leased tasks,
//! answers for a scanned form, files, results, messages. They stay Python, so the JSON is theirs.
//!
//! Every call opens its own connection. A `tg.draft` task reserves its side-effect key before it is handed out, and a
//! submit whose lease ran out is never handed out again: at most once.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jobpipe_apply::app_data;
use jobpipe_apply::apply::{FILL, SUBMIT, on_fill_result, on_submit_result, resolve_for};
use jobpipe_apply::forms::FormField;
use jobpipe_apply::kb::{self, Kb};
use jobpipe_apply::policy::Route;
use jobpipe_apply::setbacks::{submit_lost, worker_broken};
use jobpipe_collect::collector::Collector;
use jobpipe_collect::hh::{CHATS, RAISE, WEB_SCAN, end_raise_episode, hold_raise, note_login};
use jobpipe_collect::source::{py_str, some, text, truthy};
use jobpipe_core::clock::{Clock, iso, local};
use jobpipe_core::config::Config;
use jobpipe_core::control::{SideEffects, is_paused};
use jobpipe_core::events::{Event, record};
use jobpipe_core::http::{self as web, Http, Transport};
use jobpipe_core::notifier::Notifier;
use jobpipe_core::pystr::{self, PyRegex, head};
use jobpipe_core::queue::{Queue, Task, Want};
use jobpipe_core::{Error, Result, db, log};
use jobpipe_mail::inbox::{self, Connect, PROCESS, TG_DRAFT, mailbox_factory, owner_addresses};
use jobpipe_mail::message::InMessage;
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::http::{Fail, Request, Response, Router, guarded};

mod heartbeat;

pub use heartbeat::{CODE_CHECKED, CODE_OFFERED, CODE_PENDING, CODE_SINCE, CODE_VALUE, VIEW_FLAG, moment};

/// They never mail a security code (seen so far), so their submits run side by side.
const NO_CODE_PLATFORMS: [&str; 2] = ["ashby", "lever"];
/// What the browser worker takes when it does not say.
const TASK_TYPES: [&str; 5] = [FILL, SUBMIT, WEB_SCAN, RAISE, CHATS];
const LONGEST_WAIT_S: f64 = 25.0;
const ACTOR: &str = "worker";

/// Signs in to the mailbox where security codes arrive; None when it is not configured.
pub type Mail = dyn Fn(&Config, Option<&Kb>) -> Option<Box<Connect<'static>>> + Send + Sync;

pub struct WorkerApi {
    cfg: Arc<Config>,
    clock: Arc<dyn Clock + Send + Sync>,
    notifier: Arc<dyn Notifier + Send + Sync>,
    mail: Option<Arc<Mail>>,
    /// The captchas and code prompts the owner has heard of: (url, kind).
    alerted: Mutex<HashSet<(String, &'static str)>>,
    /// Held while a submit is picked: an inline one looks for a running one first, then takes its own.
    picking: Mutex<()>,
}

fn invalid(what: impl Into<String>) -> Error {
    Error::Invalid(what.into())
}

/// `v[key]`
fn must<'v>(v: &'v Value, key: &str) -> Result<&'v Value> {
    v.get(key).ok_or_else(|| invalid(format!("no {key:?}")))
}

fn read<T: DeserializeOwned>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|e| invalid(e.to_string()))
}

/// `(v.get(key) or [])[:n]`
fn list<'v>(v: &'v Value, key: &str, n: usize) -> Result<&'v [Value]> {
    match some(v, key) {
        None => Ok(&[]),
        Some(Value::Array(items)) => Ok(&items[..items.len().min(n)]),
        Some(_) => Err(invalid(format!("{key:?} is not a list"))),
    }
}

/// One path component from an id the worker sent: no separators, no leading dots.
fn safe_name(value: &str) -> String {
    static ODD: LazyLock<PyRegex> =
        LazyLock::new(|| PyRegex::new(r"[^\w.-]+", false).expect("a valid built-in pattern"));
    match ODD.replace(value, "_").trim_start_matches('.') {
        "" => "_".into(),
        name => name.into(),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner) // nothing is half done after a panic
}

/// The pages of a scan are here already.
struct Offline;

impl Transport for Offline {
    fn send(&self, _: &web::Request) -> std::result::Result<web::Response, String> {
        Err("no requests while a scan is stored".into())
    }
}

/// `{"task_id", "type", **payload}`
fn handed(t: Task) -> Value {
    let mut out = Map::from_iter([("task_id".into(), t.id.into()), ("type".into(), t.kind.into())]);
    if let Value::Object(payload) = t.payload {
        out.extend(payload);
    }
    out.into()
}

impl WorkerApi {
    /// `mail` is for tests; None is the owner's Gmail, when it is configured.
    pub fn new(
        cfg: Arc<Config>,
        clock: Arc<dyn Clock + Send + Sync>,
        notifier: Arc<dyn Notifier + Send + Sync>,
        mail: Option<Arc<Mail>>,
    ) -> Self {
        Self {
            cfg,
            clock,
            notifier,
            mail,
            alerted: Mutex::default(),
            picking: Mutex::default(),
        }
    }

    fn open(&self) -> Result<Connection> {
        db::open(&self.cfg.db_path)
    }

    fn queue<'a>(&'a self, conn: &'a Connection) -> Queue<'a> {
        Queue {
            conn,
            clock: &*self.clock,
            cfg: &self.cfg.settings.queue,
        }
    }

    fn effects<'a>(&'a self, conn: &'a Connection) -> SideEffects<'a> {
        SideEffects {
            conn,
            clock: &*self.clock,
            run_id: None,
        }
    }

    /// Read anew for every call: the owner edits the files while the process runs.
    fn kb(&self) -> Option<Kb> {
        kb::load(&self.cfg.home.join("kb"))
            .inspect_err(|e| {
                let data = json!({"error": e.to_string()});
                log::error("api.worker", "knowledge base could not be loaded", data);
            })
            .ok()
    }

    fn mailbox(&self, kb: Option<&Kb>) -> Option<Box<Connect<'static>>> {
        match &self.mail {
            Some(mail) => mail(&self.cfg, kb),
            None => mailbox_factory(&self.cfg, kb),
        }
    }

    fn event(&self, conn: &Connection, entity: &str, id: &str, kind: &str, data: &Value) -> Result<()> {
        let event = Event {
            entity,
            entity_id: id,
            kind,
            actor: ACTOR,
            data: Some(data),
            ..Event::default()
        };
        record(conn, &*self.clock, &event)?;
        Ok(())
    }

    // --- handing out -------------------------------------------------------------------------------------------

    /// The next task of these types and platforms; empty lists mean the browser worker's types and any platform.
    pub fn lease_once(&self, worker: &str, types: &[String], platforms: &[String]) -> Result<Option<Value>> {
        let conn = &self.open()?;
        if is_paused(conn)? {
            return Ok(None);
        }
        let ours = |t: &&str| TASK_TYPES.contains(t) || *t == TG_DRAFT;
        let asked: Vec<&str> = types.iter().map(String::as_str).filter(ours).collect();
        let want = Want {
            types: if asked.is_empty() { &TASK_TYPES } else { &asked },
            platforms,
            // one submit at a time where a code may be mailed: the prompt and the mailbox lookup serve one
            single: &[SUBMIT],
            single_except: &NO_CODE_PLATFORMS,
        };
        let queue = self.queue(conn);
        for dead in queue.reclaim_expired()?.1 {
            self.fill_died(conn, &dead)?;
        }
        let owner = format!("worker:{}", head(worker, 64));
        loop {
            let task = {
                let _picking = lock(&self.picking);
                queue.lease(&owner, &want)?
            };
            let Some(t) = task else { return Ok(None) };
            if t.kind == SUBMIT && reclaims(conn, t.id)? > 0 {
                // Its lease ran out with no result, so the click may have happened. Never handed out again: the owner
                // decides.
                let app_id = py_str(must(&t.payload, "app_id")?);
                submit_lost(conn, &*self.clock, &self.cfg, &*self.notifier, &app_id)?;
                queue.complete(t.id)?;
                continue;
            }
            if t.kind != TG_DRAFT {
                return Ok(Some(handed(t)));
            }
            if let Some(out) = self.draft_task(conn, &queue, &t)? {
                return Ok(Some(out));
            }
        }
    }

    /// A fill that killed the worker three times: its application must not stay in `filling` for ever.
    fn fill_died(&self, conn: &Connection, dead: &Task) -> Result<()> {
        let Some(app_id) = text(&dead.payload, "app_id").filter(|_| dead.kind == FILL) else {
            return Ok(());
        };
        let sql = "SELECT state FROM applications WHERE id = ?";
        let state: Option<String> = conn.query_row(sql, [&app_id], |r| r.get(0)).optional()?;
        if state.as_deref() != Some("filling") {
            return Ok(());
        }
        let error = dead.last_error.as_deref().unwrap_or("");
        worker_broken(conn, &*self.clock, &*self.notifier, &app_id, error, "filling")
    }

    /// Reserves the key, then hands out the chat and the text. A key that exists means it happened already, or nobody
    /// knows: the task ends without acting.
    fn draft_task(&self, conn: &Connection, queue: &Queue, t: &Task) -> Result<Option<Value>> {
        let conv_id = must(&t.payload, "conv_id")?;
        let sql = "SELECT data_json FROM conversations WHERE id = ?";
        let data: Option<String> = conn.query_row(sql, [py_str(conv_id)], |r| r.get(0)).optional()?;
        let data = data.filter(|d| !d.is_empty()).unwrap_or_else(|| "{}".into());
        let data: Value =
            serde_json::from_str(&data).map_err(|e| invalid(format!("data of a conversation: {e}")))?;
        let key = py_str(must(&t.payload, "key")?);
        let effects = self.effects(conn);
        let draft = some(&data, "draft");
        let reserved = match draft {
            Some(_) => effects.plan(&key, "tg_draft", &json!({"conv_id": conv_id}))?,
            None => false,
        };
        let Some(draft) = draft.filter(|_| reserved) else {
            if effects.status(&key)?.as_deref() == Some("planned") {
                // handed out before and never reported: the userbot died
                effects.mark(&key, "unknown")?;
                let text = format!(
                    "❓ Userbot пропал, не сообщив, сохранён ли черновик в Telegram. Проверь чат; повторить: jobpipe \
                     effects resolve {key} reset"
                );
                self.notifier.send(&text, false);
            }
            queue.complete(t.id)?;
            return Ok(None);
        };
        let chat = must(draft, "reply_to")?.get("thread_key");
        Ok(Some(
            json!({"task_id": t.id, "type": t.kind, "app_id": conv_id, "key": key, "chat_id": chat,
                   "text": must(draft, "text")?}),
        ))
    }

    /// Answers for the scanned fields. 503 without a knowledge base: the worker asks again.
    pub fn resolve(&self, app_id: &str, fields: &Value) -> std::result::Result<Value, Fail> {
        let kb = self
            .kb()
            .ok_or_else(|| Response::text(503, "knowledge base not available"))?;
        let fields: Vec<FormField> = read(fields.clone())?;
        let res = resolve_for(&self.open()?, &*self.clock, &self.cfg, &kb, app_id, &fields)?;
        Ok(json!({"answers": res.answers, "unanswered": res.unanswered, "hash": res.manifest_hash()}))
    }

    /// The CV (`pdf`, `tex`) or the letter of an application. `name` is looked up among its files, never a path.
    pub fn artifact_path(&self, app_id: &str, name: &str) -> Result<Option<PathBuf>> {
        let data = match app_data::load(&self.open()?, app_id) {
            Err(Error::NotFound(_)) => return Ok(None),
            data => data?,
        };
        Ok(data.artifact(name).map(PathBuf::from).filter(|p| p.exists()))
    }

    // --- taking in ---------------------------------------------------------------------------------------------

    /// Messages of the job-only Telegram account, or of the hh chats the worker reads: stored, and triaged at once.
    pub fn inbound(&self, messages: &[Value]) -> Result<Value> {
        Ok(json!({"stored": self.take_messages(&self.open()?, messages)?}))
    }

    fn take_messages(&self, conn: &Connection, messages: &[Value]) -> Result<usize> {
        let owner = owner_addresses(&self.cfg, self.kb().as_ref());
        let mut stored = Vec::new();
        for raw in &messages[..messages.len().min(200)] {
            let mut m = match self.message(raw) {
                Ok(m) => m,
                // one odd message must not hold up the others
                Err(e) => {
                    let data = json!({"error": e.to_string()});
                    log::warning("api.worker", "a message without an id was left out", data);
                    continue;
                }
            };
            stored.extend(inbox::store(conn, &*self.clock, &self.cfg, &mut m, &owner, true)?);
        }
        if let Some(first) = stored.first() {
            let key = format!("{PROCESS}:{first}");
            self.queue(conn).enqueue(PROCESS, &json!({}), Some(&key), 0.0)?;
        }
        Ok(stored.len())
    }

    fn message(&self, raw: &Value) -> Result<InMessage> {
        let chat = py_str(must(raw, "chat_id")?);
        let said = |key| text(raw, key);
        let cut = |s: Option<String>, n| head(&s.unwrap_or_default(), n).to_owned();
        let hh = raw.get("channel").is_some_and(|c| c == "hh");
        let (from_addr, from_name) = if hh {
            let company = cut(said("company"), 80);
            (
                format!("hh:{company}"),
                said("from_name").or_else(|| said("company")),
            )
        } else {
            let id = || py_str(raw.get("from_id").unwrap_or(&Value::Null));
            let addr = said("username").map_or_else(|| format!("tg:{}", id()), |u| format!("@{u}"));
            (addr, said("from_name"))
        };
        Ok(InMessage {
            channel: if hh { "hh" } else { "telegram" }.into(),
            ext_id: format!("{chat}:{}", py_str(must(raw, "msg_id")?)),
            ts: said("ts").unwrap_or_else(|| iso(self.clock.now())),
            from_addr,
            from_name: cut(from_name, 120),
            text: cut(said("text"), 6000),
            thread_key: Some(if hh { format!("hh:{chat}") } else { chat }),
            outgoing: some(raw, "out").is_some(),
            ..InMessage::default()
        })
    }

    /// What came of a task. The task ends here, also with a result that comes too late: a 500 would only make the
    /// worker send it again.
    pub fn result(&self, payload: &Value, screenshot: Option<&Path>) -> Result<Value> {
        let kind = py_str(must(payload, "kind")?);
        let app_id = py_str(must(payload, "app_id")?);
        let task_id = match must(payload, "task_id")? {
            Value::String(s) => pystr::int(s),
            v => v.as_i64(),
        };
        let task_id = task_id.ok_or_else(|| invalid("task_id is not a number"))?;
        let r = must(payload, "result")?;
        let conn = &self.open()?;
        let queue = self.queue(conn);
        let out = match kind.as_str() {
            "scan" => self.scanned(conn, r)?,
            "chats" => self.chats_read(conn, r)?,
            "raise" => self.raised(conn, r)?,
            "tg_draft" => self.draft_saved(conn, r)?,
            "fill" => return self.filled(conn, &queue, &app_id, task_id, payload, with_shot(r, screenshot)?),
            _ => self.submitted(conn, &app_id, with_shot(r, screenshot)?)?,
        };
        queue.complete(task_id)?;
        Ok(out)
    }

    fn scanned(&self, conn: &Connection, r: &Value) -> Result<Value> {
        let http = Http::new(&Offline, self.cfg.sources.http.http_cfg()?);
        let today = local(self.clock.now(), &self.cfg.settings.timezone)?.date();
        let collector = Collector::new(conn, &*self.clock, &self.cfg, &http, &*self.notifier, today)?;
        let source = py_str(r.get("source").unwrap_or(&Value::Null));
        let res = collector.ingest_web_scan(&source, list(r, "pages", 50)?)?;
        Ok(json!({"outcome": res.status, "new": res.new}))
    }

    fn chats_read(&self, conn: &Connection, r: &Value) -> Result<Value> {
        let messages = list(r, "messages", 200)?;
        let stored = if messages.is_empty() {
            0
        } else {
            self.take_messages(conn, messages)?
        };
        let error = text(r, "error").unwrap_or_default();
        let data = json!({"chats": r.get("chats"), "stored": stored, "error": head(&error, 200)});
        self.event(conn, "hh", "chats", "read", &data)?;
        note_login(conn, &*self.clock, &*self.notifier, &error)?;
        Ok(json!({"outcome": "ok", "stored": stored}))
    }

    fn raised(&self, conn: &Connection, r: &Value) -> Result<Value> {
        let raised = r.get("raised").unwrap_or(&Value::Null);
        let key = py_str(r.get("key").unwrap_or(&Value::Null));
        let status = if raised.is_null() { "unknown" } else { "done" };
        self.effects(conn).mark(&key, status)?;
        let error = text(r, "error").unwrap_or_default();
        if truthy(raised) || !error.is_empty() {
            // a look that found nothing free is no news (ADR 0039)
            let data = json!({"raised": raised, "error": head(&error, 200)});
            self.event(conn, "hh", "resumes", "raised", &data)?;
        }
        note_login(conn, &*self.clock, &*self.notifier, &error)?;
        if some(r, "captcha").is_some() {
            // hh wants a captcha: raising stops, the owner is told once (ADR 0041)
            hold_raise(conn, &*self.clock, &*self.notifier, raised)?;
        } else if truthy(raised) {
            end_raise_episode(conn, &*self.clock)?;
        }
        Ok(json!({"outcome": "ok"}))
    }

    fn draft_saved(&self, conn: &Connection, r: &Value) -> Result<Value> {
        let ok = some(r, "ok").is_some();
        let key = py_str(must(r, "key")?);
        let outcome = if ok { "done" } else { "unknown" };
        self.effects(conn).mark(&key, outcome)?;
        let text = if ok {
            "📝 Черновик ответа лежит в чате Telegram: проверь и отправь сам.".into()
        } else {
            let error = py_str(r.get("error").unwrap_or(&Value::Null));
            format!(
                "❓ Черновик в Telegram мог не сохраниться: {error}. Проверь чат; jobpipe effects resolve {key} reset, \
                 чтобы повторить."
            )
        };
        self.notifier.send(&text, ok);
        Ok(json!({"outcome": outcome}))
    }

    fn filled(
        &self,
        conn: &Connection,
        queue: &Queue,
        app_id: &str,
        task_id: i64,
        payload: &Value,
        r: Value,
    ) -> Result<Value> {
        let r = read(r)?;
        let route = on_fill_result(conn, &*self.clock, &self.cfg, queue, &*self.notifier, app_id, &r);
        let route = match route {
            Err(Error::StaleState(why)) => {
                // the task was leased again, or a newer attempt has dealt with this application
                let data = json!({"app_id": app_id, "error": why});
                log::info("api.worker", "stale fill result ignored", data);
                queue.complete(task_id)?;
                return Ok(json!({"outcome": "stale"}));
            }
            route => route?,
        };
        queue.complete(task_id)?;
        let mut out = json!({"outcome": route.map_or("failed", Route::as_str)});
        if route == Some(Route::Submit) && some(payload, "inline").is_some() {
            // the worker still holds the filled form and clicks in the same page (ADR 0035)
            let worker = text(payload, "worker").unwrap_or_else(|| "inline".into());
            if let Some(submit) = self.inline_submit(conn, queue, app_id, &worker)? {
                out["submit"] = submit;
            }
        }
        Ok(out)
    }

    /// The submit just queued for `app_id`, leased to the worker that filled it. None while another submit runs that may
    /// ask for a code: then it waits in the queue.
    fn inline_submit(
        &self,
        conn: &Connection,
        queue: &Queue,
        app_id: &str,
        worker: &str,
    ) -> Result<Option<Value>> {
        let sql = "SELECT idempotency_key, COALESCE(json_extract(payload_json, '$.platform'), '') FROM tasks \
                   WHERE type = ? AND status = 'pending' AND json_extract(payload_json, '$.app_id') = ? \
                   ORDER BY id DESC LIMIT 1";
        let row = conn.query_row(sql, [SUBMIT, app_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        });
        let Some((key, platform)) = row.optional()? else {
            return Ok(None);
        };
        let _picking = lock(&self.picking);
        if !NO_CODE_PLATFORMS.contains(&platform.as_str()) {
            let [a, b] = NO_CODE_PLATFORMS;
            let sql = "SELECT 1 FROM tasks WHERE status = 'running' AND type = ? \
                       AND COALESCE(json_extract(payload_json, '$.platform'), '') NOT IN (?, ?) LIMIT 1";
            if conn
                .query_row(sql, [SUBMIT, a, b], |_| Ok(()))
                .optional()?
                .is_some()
            {
                return Ok(None);
            }
        }
        let task = queue.lease_key(&key, &format!("worker:{}", head(worker, 64)))?;
        Ok(task.map(handed))
    }

    fn submitted(&self, conn: &Connection, app_id: &str, r: Value) -> Result<Value> {
        let r = read(r)?;
        let kb = self.kb();
        let done = on_submit_result(
            conn,
            &*self.clock,
            &self.cfg,
            kb.as_ref(),
            &*self.notifier,
            app_id,
            &r,
        );
        match done {
            Err(Error::StaleState(why)) => {
                // The answer to the first post was lost and it came again, or it is of an attempt that was given up. A
                // side effect marked before stays marked: nothing is sent twice.
                let error = head(r.report.error.as_deref().unwrap_or(""), 200);
                let mut data = json!({"kind": "submit", "clicked": r.clicked, "confirmed": r.confirmed,
                                      "error": error});
                self.event(conn, "application", app_id, "late_result", &data)?;
                data["app_id"] = app_id.into();
                data["error"] = why.into();
                log::warning("api.worker", "stale submit result ignored", data);
                Ok(json!({"outcome": "stale"}))
            }
            done => Ok(json!({"outcome": done?})),
        }
    }

    /// Where the pictures of an application are kept.
    pub fn screenshot_dir(&self, app_id: &str) -> Result<PathBuf> {
        let dir = self.cfg.data_dir().join("artifacts").join(safe_name(app_id));
        std::fs::create_dir_all(&dir).map_err(|e| invalid(format!("{}: {e}", dir.display())))?;
        Ok(dir)
    }

    // --- HTTP --------------------------------------------------------------------------------------------------

    fn save_screenshot(&self, payload: &Value, png: &[u8]) -> Result<PathBuf> {
        let dir = self.screenshot_dir(&py_str(must(payload, "app_id")?))?;
        let kind = safe_name(&py_str(payload.get("kind").unwrap_or(&Value::Null)));
        let path = dir.join(format!("{kind}-{}.png", self.clock.now().as_second()));
        std::fs::write(&path, png).map_err(|e| invalid(format!("{}: {e}", path.display())))?;
        Ok(path)
    }

    fn post_result(&self, r: &mut Request) -> std::result::Result<Value, Fail> {
        let form = r.multipart()?;
        let (mut payload, mut shot) = (None, None);
        for part in form.parts() {
            match (part.name, &payload) {
                ("json", _) => payload = Some(serde_json::from_slice::<Value>(part.data)?),
                ("screenshot", Some(payload)) => shot = Some(self.save_screenshot(payload, part.data)?),
                _ => {}
            }
        }
        drop(form); // up to 20 MB, and the result may wait for Telegram
        let payload = payload.ok_or_else(|| Response::text(400, "json part required first"))?;
        Ok(self.result(&payload, shot.as_deref())?)
    }

    fn poll(&self, r: &Request) -> std::result::Result<Value, Fail> {
        let words = |name| -> Vec<String> {
            let words = r.query(name).unwrap_or("").split(',');
            words.filter(|w| !w.is_empty()).map(str::to_owned).collect()
        };
        let (types, platforms) = (words("types"), words("platforms"));
        let worker = r.query("worker").unwrap_or("?");
        let wait = match r.query("wait") {
            Some(wait) => pystr::strip(wait).parse::<f64>()?,
            None => LONGEST_WAIT_S,
        };
        let wait = Duration::try_from_secs_f64(wait.clamp(0.0, LONGEST_WAIT_S))?;
        let look = || Ok(self.lease_once(worker, &types, &platforms)?);
        let task = r.wait_for(wait, Duration::from_secs(1), look)?;
        Ok(json!({"task": task}))
    }

    /// Adds every `/worker/...` route behind the token. Without a `WORKER_TOKEN` there are none.
    pub fn routes(self: Arc<Self>, router: Router) -> Router {
        let Some(token) = self.cfg.secrets.get("WORKER_TOKEN").filter(|t| !t.is_empty()) else {
            return router;
        };
        let token = token.to_owned();
        let on = |f: fn(&Self, &mut Request) -> std::result::Result<Response, Fail>| {
            let api = self.clone();
            guarded(token.clone(), move |r| f(&api, r))
        };
        router
            .post(
                "/worker/inbound",
                on(|api, r| {
                    let body: Value = r.json()?;
                    Ok(Response::json(&api.inbound(list(
                        object(&body)?,
                        "messages",
                        200,
                    )?)?))
                }),
            )
            .post(
                "/worker/heartbeat",
                on(|api, r| {
                    let body: Value = r.json()?;
                    let worker = object(&body)?.get("worker").map_or("?".into(), py_str);
                    let nothing = json!({});
                    let info = object(some(&body, "info").unwrap_or(&nothing))?;
                    Ok(Response::json(&api.heartbeat(&worker, info)?))
                }),
            )
            .get("/worker/lease", on(|api, r| Ok(Response::json(&api.poll(r)?))))
            .get(
                "/worker/code",
                on(|api, _| Ok(Response::json(&json!({"code": api.take_code()?})))),
            )
            .post(
                "/worker/resolve",
                on(|api, r| {
                    let body: Value = r.json()?;
                    let app_id = py_str(must(&body, "app_id")?);
                    Ok(Response::json(&api.resolve(&app_id, must(&body, "fields")?)?))
                }),
            )
            .get(
                "/worker/artifact/{app}/{name}",
                on(|api, r| {
                    let path = api.artifact_path(r.param("app"), r.param("name"))?;
                    Ok(path.map_or_else(|| Response::status(404), |p| Response::file(&p)))
                }),
            )
            .post(
                "/worker/result",
                on(|api, r| Ok(Response::json(&api.post_result(r)?))),
            )
    }
}

fn object(v: &Value) -> Result<&Value> {
    v.is_object()
        .then_some(v)
        .ok_or_else(|| invalid("a JSON object is expected"))
}

fn reclaims(conn: &Connection, task_id: i64) -> Result<i64> {
    let sql = "SELECT reclaims FROM tasks WHERE id = ?";
    Ok(conn.query_row(sql, params![task_id], |r| r.get(0))?)
}

/// The path is ours; one the worker names is not looked at.
fn with_shot(r: &Value, screenshot: Option<&Path>) -> Result<Value> {
    let mut r = object(r)?.clone();
    r["screenshot"] = json!(screenshot.map(Path::to_string_lossy));
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_stays_inside_its_folder() {
        let cases = [
            ("..", "_"),
            ("../../etc/passwd", "_.._etc_passwd"),
            ("a/b\\c", "a_b_c"),
            ("app-123", "app-123"),
            ("app:gh:я:1", "app_gh_я_1"),
            ("", "_"),
        ];
        for (given, want) in cases {
            assert_eq!(safe_name(given), want, "{given}");
        }
    }
}
