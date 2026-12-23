//! Telegram for the resident bot, in place of aiogram (`bot/app.py: build_dispatcher, run_bot`): long polling, the
//! updates the bot reads and the calls its handlers make. Messages of the jobs go through `jobpipe_core::notifier`.
//!
//! The token is a part of every URL, so no error or log line holds a URL.

use std::collections::VecDeque;
use std::error::Error;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use jobpipe_core::http::{Request, Response, Transport};
use jobpipe_core::log;
use jobpipe_core::notifier::{Buttons, keyboard};
use jobpipe_core::pystr::is_space;
use serde::Deserialize;
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(60); // aiogram's
const MAX_ANSWER: u64 = 8 * 1024 * 1024;

// --- what comes in ---------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub id: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Chat {
    pub id: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Message {
    pub message_id: i64,
    pub chat: Chat,
    #[serde(default)]
    pub from: Option<User>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
}

/// `/name@mention args`
#[derive(Debug, PartialEq, Eq)]
pub struct Command<'a> {
    pub name: &'a str,
    pub mention: Option<&'a str>,
    pub args: &'a str,
}

impl Message {
    /// The command it starts with. One with a `mention` counts only if [`Api::is_me`] says so.
    pub fn command(&self) -> Option<Command<'_>> {
        let text = self.text.as_deref().filter(|t| !t.is_empty());
        let text = text.or(self.caption.as_deref())?.trim_start_matches(is_space);
        let (word, args) = text.split_once(is_space).unwrap_or((text, ""));
        let word = word.strip_prefix('/')?;
        let (name, mention) = word.split_once('@').unwrap_or((word, ""));
        Some(Command {
            name,
            mention: Some(mention).filter(|m| !m.is_empty()),
            args: args.trim_start_matches(is_space),
        })
    }
}

/// A tap on a button.
#[derive(Debug, Clone, Deserialize)]
pub struct CallbackQuery {
    pub id: String,
    pub from: User,
    /// The message with the button. A very old one comes without its text.
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub data: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Event {
    Message(Message),
    Callback(CallbackQuery),
}

impl Event {
    /// None: an update of another kind, or one that cannot be read.
    fn read(update: &mut Value) -> Option<Self> {
        let mut take = |name| update.get_mut(name).map(Value::take).filter(|v| !v.is_null());
        if let Some(m) = take("message") {
            return serde_json::from_value(m).ok().map(Self::Message);
        }
        serde_json::from_value(take("callback_query")?)
            .ok()
            .map(Self::Callback)
    }

    fn sender(&self) -> Option<i64> {
        match self {
            Self::Message(m) => m.from.as_ref().map(|u| u.id),
            Self::Callback(c) => Some(c.from.id),
        }
    }
}

// --- calls -----------------------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum ApiError {
    #[error("telegram refused {method}: {code} {why}")]
    Refused {
        method: &'static str,
        code: i64,
        /// Telegram's words, e.g. "Bad Request: message is not modified".
        why: String,
        retry_after: Option<f64>,
    },
    #[error("telegram did not answer {method}: {why}")]
    NoAnswer { method: &'static str, why: String },
}

/// The Bot API with the bot's token. One for all threads: they share its connections.
pub struct Api {
    transport: Arc<dyn Transport + Send + Sync>,
    token: String,
    username: OnceLock<String>,
}

impl Api {
    pub fn new(transport: Arc<dyn Transport + Send + Sync>, token: impl Into<String>) -> Self {
        Self {
            transport,
            token: token.into(),
            username: OnceLock::new(),
        }
    }

    /// Any method; the `result` of the answer. One attempt: a send that may have arrived is not repeated.
    pub fn call(&self, method: &'static str, body: &Value) -> Result<Value, ApiError> {
        self.call_within(method, body, TIMEOUT)
    }

    fn call_within(&self, method: &'static str, body: &Value, timeout: Duration) -> Result<Value, ApiError> {
        self.request(method, timeout, |r| {
            self.transport.send(&Request {
                body: Some(body),
                ..*r
            })
        })
    }

    fn request(
        &self,
        method: &'static str,
        timeout: Duration,
        send: impl FnOnce(&Request) -> Result<Response, String>,
    ) -> Result<Value, ApiError> {
        let no_answer = |why: String| ApiError::NoAnswer { method, why };
        let mut r = send(&Request {
            url: &format!("https://api.telegram.org/bot{}/{method}", self.token),
            body: None,
            headers: &[],
            timeout,
            follow_redirects: false,
        })
        .map_err(no_answer)?;
        let text = r
            .text(MAX_ANSWER)
            .map_err(|_| no_answer("the answer broke off".into()))?;
        let mut answer: Value =
            serde_json::from_str(&text).map_err(|_| no_answer(format!("HTTP {}, not JSON", r.status)))?;
        if answer["ok"] == json!(true) {
            return Ok(answer["result"].take());
        }
        Err(ApiError::Refused {
            method,
            code: answer["error_code"].as_i64().unwrap_or(r.status.into()),
            why: answer["description"].as_str().unwrap_or("").to_owned(),
            retry_after: answer["parameters"]["retry_after"].as_f64(),
        })
    }

    /// `message.answer(...)`; the id of the new message. Not retried and not cut, as aiogram.
    pub fn send_message(
        &self,
        chat: i64,
        text: &str,
        buttons: &Buttons,
        preview: bool,
    ) -> Result<i64, ApiError> {
        let body = with_text(json!({"chat_id": chat}), text, buttons, preview);
        Ok(self.call("sendMessage", &body)?["message_id"]
            .as_i64()
            .unwrap_or(0))
    }

    /// `message.edit_text(...)`; without buttons the old ones go away. The same text again is an error too: the
    /// handlers send a new message then.
    pub fn edit_text(
        &self,
        m: &Message,
        text: &str,
        buttons: &Buttons,
        preview: bool,
    ) -> Result<(), ApiError> {
        let body = json!({"chat_id": m.chat.id, "message_id": m.message_id});
        self.call("editMessageText", &with_text(body, text, buttons, preview))
            .map(drop)
    }

    /// `message.edit_reply_markup(...)`; no buttons removes them.
    pub fn edit_buttons(&self, m: &Message, buttons: &Buttons) -> Result<(), ApiError> {
        let mut body = json!({"chat_id": m.chat.id, "message_id": m.message_id});
        if !buttons.is_empty() {
            body["reply_markup"] = keyboard(buttons);
        }
        self.call("editMessageReplyMarkup", &body).map(drop)
    }

    /// Ends the tap's waiting circle, with a short notice if there is a text (at most 200 characters).
    pub fn answer_callback(&self, tap: &CallbackQuery, text: &str) -> Result<(), ApiError> {
        let mut body = json!({"callback_query_id": tap.id});
        if !text.is_empty() {
            body["text"] = text.into();
        }
        self.call("answerCallbackQuery", &body).map(drop)
    }

    /// `message.reply_photo(FSInputFile(path), caption=...)`
    pub fn reply_photo(&self, to: &Message, path: &Path, caption: &str) -> Result<(), ApiError> {
        let method = "sendPhoto";
        let file = std::fs::read(path).map_err(|e| ApiError::NoAnswer {
            method,
            why: format!("the file could not be read: {}", e.kind()),
        })?;
        let boundary = format!("jobpipe{:016x}", RandomState::new().build_hasher().finish());
        let fields = [
            ("chat_id", to.chat.id.to_string()),
            ("caption", caption.to_owned()),
            (
                "reply_parameters",
                json!({"message_id": to.message_id}).to_string(),
            ),
        ];
        let mut form = Vec::with_capacity(file.len() + 1024);
        for (name, value) in fields {
            let head = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n");
            form.extend_from_slice(format!("{head}{value}\r\n").as_bytes());
        }
        let head = "Content-Disposition: form-data; name=\"photo\"; filename=\"photo.png\"\r\nContent-Type: image/png";
        form.extend_from_slice(format!("--{boundary}\r\n{head}\r\n\r\n").as_bytes());
        form.extend_from_slice(&file);
        form.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let kind = format!("multipart/form-data; boundary={boundary}");
        self.request(method, TIMEOUT, |r| self.transport.send_raw(r, &kind, &form))
            .map(drop)
    }

    /// The menu of commands: (name, description).
    pub fn set_commands(&self, commands: &[(&str, &str)]) -> Result<(), ApiError> {
        let row = |(name, about): &(&str, &str)| json!({"command": name, "description": about});
        let commands: Vec<Value> = commands.iter().map(row).collect();
        self.call("setMyCommands", &json!({"commands": commands}))
            .map(drop)
    }

    /// Whether `/command@mention` is for this bot. Asks Telegram for the bot's name once; unknown counts as yes, for
    /// only the owner's commands come this far.
    pub fn is_me(&self, mention: &str) -> bool {
        if self.username.get().is_none()
            && let Ok(me) = self.call("getMe", &json!({}))
        {
            let _ = self
                .username
                .set(me["username"].as_str().unwrap_or("").to_lowercase());
        }
        self.username
            .get()
            .is_none_or(|me| me.is_empty() || *me == mention.to_lowercase())
    }

    /// Confirms what came before `offset`, and holds for up to `wait` when there is nothing after it.
    fn updates(&self, offset: Option<i64>, wait: Duration) -> Result<Vec<Value>, ApiError> {
        let allowed = json!(["message", "callback_query"]);
        let mut body = json!({"timeout": wait.as_secs(), "allowed_updates": allowed});
        if let Some(offset) = offset {
            body["offset"] = offset.into();
        }
        let slack = Duration::from_secs(if wait.is_zero() { 5 } else { 20 });
        match self.call_within("getUpdates", &body, wait + slack)? {
            Value::Array(updates) => Ok(updates),
            _ => Ok(Vec::new()),
        }
    }
}

fn with_text(mut body: Value, text: &str, buttons: &Buttons, preview: bool) -> Value {
    body["text"] = text.into();
    if !preview {
        body["disable_web_page_preview"] = true.into();
    }
    if !buttons.is_empty() {
        body["reply_markup"] = keyboard(buttons);
    }
    body
}

// --- polling ---------------------------------------------------------------------------------------------------------

pub struct PollCfg {
    /// How long Telegram holds a request without news.
    pub wait: Duration,
    /// Updates handled at once. More than one, or a slow command would delay the next tap past Telegram's 15 s.
    pub handlers: usize,
    /// Pauses after errors grow from the first to the last by the factor (aiogram's numbers).
    pub backoff: (Duration, Duration),
    pub factor: f64,
}

impl Default for PollCfg {
    fn default() -> Self {
        Self {
            wait: Duration::from_secs(10),
            handlers: 4,
            backoff: (Duration::from_secs(1), Duration::from_secs(5)),
            factor: 1.3,
        }
    }
}

/// What to do with one update of the owner. An error is logged and the update is not repeated.
pub type Handler = dyn Fn(&Api, Event) -> Result<(), Box<dyn Error>> + Send + Sync;

#[derive(Default)]
struct State {
    stopping: bool,
    /// The first update not seen yet.
    offset: Option<i64>,
    /// Telegram knows that everything before `offset` was taken.
    confirmed: bool,
    waiting: VecDeque<Event>,
}

struct Shared {
    api: Arc<Api>,
    owner: i64,
    cfg: PollCfg,
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        // nothing under this lock can stop half-way
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One thread asks Telegram for updates, a few others handle them.
///
/// Every update is handled at most once, as with aiogram: it is confirmed by the next request, which goes out while it is
/// still being handled. [`Polling::stop`] confirms the last ones too; aiogram does not and gets them again after a
/// restart.
pub struct Polling {
    shared: Arc<Shared>,
    handlers: Vec<JoinHandle<()>>,
}

impl Polling {
    pub fn start(api: Arc<Api>, owner: i64, cfg: PollCfg, handle: Arc<Handler>) -> std::io::Result<Self> {
        let count = cfg.handlers.max(1);
        let shared = Arc::new(Shared {
            api,
            owner,
            cfg,
            state: Mutex::new(State {
                confirmed: true,
                ..State::default()
            }),
            changed: Condvar::new(),
        });
        let spawn = |name: String, run: Box<dyn FnOnce(&Shared) + Send>| {
            let shared = shared.clone();
            std::thread::Builder::new().name(name).spawn(move || run(&shared))
        };
        let handlers = (0..count)
            .map(|i| {
                let handle = handle.clone();
                spawn(format!("bot-{i}"), Box::new(move |s| work(s, &*handle)))
            })
            .collect::<std::io::Result<_>>()?;
        spawn("poll".into(), Box::new(poll))?;
        Ok(Self { shared, handlers })
    }

    /// Takes no more updates; those already taken may be finished within `grace`. False when some were not. The request
    /// that waits at Telegram is left alone: what it still brings is not touched and comes again after the start.
    pub fn stop(self, grace: Duration) -> bool {
        let until = Instant::now() + grace;
        let (offset, confirmed) = {
            let mut state = self.shared.state();
            state.stopping = true;
            (state.offset, state.confirmed)
        };
        self.shared.changed.notify_all();
        if !confirmed && let Err(e) = self.shared.api.updates(offset, Duration::ZERO) {
            let data = json!({"error": e.to_string()});
            log::warning(
                "poll",
                "the last updates are not confirmed and may come again",
                data,
            );
        }
        while !self.handlers.iter().all(JoinHandle::is_finished) {
            if Instant::now() >= until {
                let left = self.shared.state().waiting.len();
                log::warning(
                    "poll",
                    "stopped with updates in work",
                    json!({"not_started": left}),
                );
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

fn work(shared: &Shared, handle: &Handler) {
    let mut state = shared.state();
    loop {
        if let Some(event) = state.waiting.pop_front() {
            drop(state);
            let error = match catch_unwind(AssertUnwindSafe(|| handle(&shared.api, event))) {
                Ok(done) => done.err().map(|e| e.to_string()),
                Err(_) => Some("panic".into()),
            };
            if let Some(error) = error {
                log::error("poll", "an update was not handled", json!({"error": error}));
            }
            state = shared.state();
        } else if state.stopping {
            return;
        } else {
            state = shared.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

fn poll(shared: &Shared) {
    let mut failures = 0u32;
    let mut said = String::new();
    loop {
        let offset = {
            let state = shared.state();
            if state.stopping {
                return;
            }
            state.offset
        };
        match shared.api.updates(offset, shared.cfg.wait) {
            Ok(updates) => {
                if failures > 0 {
                    log::info("poll", "connection established", json!({"tries": failures}));
                    (failures, said) = (0, String::new());
                }
                if !take(shared, updates) {
                    return;
                }
            }
            Err(e) => {
                // a long outage must not fill the log: a new reason, then every 50th try
                let reason = e.to_string();
                if reason != said || failures.is_multiple_of(50) {
                    let data = json!({"error": reason, "tries": failures});
                    log::error("poll", "failed to fetch updates", data);
                    said = reason;
                }
                let pause = pause(&shared.cfg, failures, &e);
                failures += 1;
                let state = shared.state();
                let _ = shared.changed.wait_timeout_while(state, pause, |s| !s.stopping);
            }
        }
    }
}

fn pause(cfg: &PollCfg, failures: u32, e: &ApiError) -> Duration {
    let (first, most) = cfg.backoff;
    let grown = first.as_secs_f64() * cfg.factor.powi(failures.min(100) as i32);
    let asked = match e {
        ApiError::Refused { retry_after, .. } => retry_after.unwrap_or(0.0).clamp(0.0, 3600.0),
        ApiError::NoAnswer { .. } => 0.0,
    };
    Duration::from_secs_f64(grown.min(most.as_secs_f64()).max(asked))
}

/// Hands the owner's updates over; false when the bot is stopping and nothing was taken.
fn take(shared: &Shared, updates: Vec<Value>) -> bool {
    let mut state = shared.state();
    if state.stopping {
        return false;
    }
    state.confirmed = updates.is_empty();
    for mut update in updates {
        if let Some(id) = update["update_id"].as_i64() {
            state.offset = Some(id + 1);
        }
        let Some(event) = Event::read(&mut update) else {
            log::warning(
                "poll",
                "an update could not be read",
                json!({"id": update["update_id"]}),
            );
            continue;
        };
        if event.sender() != Some(shared.owner) {
            log::warning(
                "poll",
                "update from non-owner ignored",
                json!({"user_id": event.sender()}),
            );
            continue;
        }
        state.waiting.push_back(event);
    }
    drop(state);
    shared.changed.notify_all();
    true
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const TOKEN: &str = "123:secret";

    /// Answers `getUpdates` from a script, then with nothing new; any other method with `other`.
    #[derive(Default)]
    struct Script {
        updates: Mutex<VecDeque<Result<(u16, String), String>>>,
        other: Mutex<Option<(u16, String)>>,
        seen: Mutex<Vec<(String, Value)>>,
    }

    impl Script {
        fn new(updates: impl IntoIterator<Item = Result<(u16, Value), &'static str>>) -> Arc<Self> {
            let text = |r: Result<(u16, Value), &str>| match r {
                Ok((status, v)) => Ok((status, v.to_string())),
                Err(e) => Err(e.to_owned()),
            };
            Arc::new(Self {
                updates: Mutex::new(updates.into_iter().map(text).collect()),
                ..Self::default()
            })
        }

        fn calls(&self, method: &str) -> Vec<Value> {
            let seen = self.seen.lock().unwrap();
            seen.iter()
                .filter(|(m, _)| m == method)
                .map(|(_, b)| b.clone())
                .collect()
        }
    }

    impl Transport for Script {
        fn send(&self, r: &Request) -> Result<Response, String> {
            let method = r
                .url
                .strip_prefix("https://api.telegram.org/bot123:secret/")
                .unwrap();
            let body = r.body.unwrap().clone();
            let holds = body["timeout"] != 0;
            self.seen.lock().unwrap().push((method.to_owned(), body));
            let answer = if method == "getUpdates" {
                let next = self.updates.lock().unwrap().pop_front();
                next.unwrap_or_else(|| {
                    std::thread::sleep(if holds { MS * 20 } else { MS });
                    Ok((200, r#"{"ok": true, "result": []}"#.into()))
                })
            } else {
                let other = self.other.lock().unwrap().clone();
                Ok(other.unwrap_or((200, r#"{"ok": true, "result": {"message_id": 9}}"#.into())))
            };
            let (status, text) = answer?;
            Ok(Response {
                status,
                content_type: "application/json".into(),
                location: None,
                retry_after: None,
                body: Box::new(Cursor::new(text)),
            })
        }

        fn send_raw(&self, r: &Request, kind: &str, body: &[u8]) -> Result<Response, String> {
            let body = json!([kind, String::from_utf8_lossy(body)]);
            self.send(&Request {
                body: Some(&body),
                ..*r
            })
        }
    }

    fn text(id: i64, from: i64, text: &str) -> Value {
        json!({"update_id": id, "message": {"message_id": id, "date": 1, "text": text, "from": {"id": from,
               "is_bot": false, "first_name": "A"}, "chat": {"id": from, "type": "private"}}})
    }

    fn tap(id: i64, data: &str) -> Value {
        json!({"update_id": id, "callback_query": {"id": "q", "from": {"id": 1}, "chat_instance": "c", "data": data,
               "message": {"message_id": 5, "date": 0, "chat": {"id": 1}}}})
    }

    fn ok(updates: Value) -> Result<(u16, Value), &'static str> {
        Ok((200, json!({"ok": true, "result": updates})))
    }

    fn fast() -> PollCfg {
        PollCfg {
            backoff: (MS, MS * 5),
            ..PollCfg::default()
        }
    }

    fn api(t: &Arc<Script>) -> Arc<Api> {
        Arc::new(Api::new(t.clone(), TOKEN))
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + MS * 5000;
        while !done() {
            assert!(Instant::now() < end, "never: {what}");
            std::thread::sleep(MS);
        }
    }

    type Seen = Arc<Mutex<Vec<String>>>;

    /// Notes every update; "fail" and "panic" do that afterwards.
    fn noting() -> (Seen, Arc<Handler>) {
        let seen = Seen::default();
        let notes = seen.clone();
        let handle = move |_: &Api, e: Event| {
            let note = match e {
                Event::Message(m) => m.text.unwrap_or_default(),
                Event::Callback(c) => format!("tap {}", c.data.unwrap_or_default()),
            };
            notes.lock().unwrap().push(note.clone());
            match note.as_str() {
                "fail" => Err("no such job".into()),
                "panic" => panic!("on purpose"),
                _ => Ok(()),
            }
        };
        (seen, Arc::new(handle))
    }

    #[test]
    fn only_the_owners_updates_each_once() {
        let first = json!([text(10, 1, "a"), text(11, 2, "stranger"), tap(12, "t:go:3"), {"update_id": 13, "poll": {}},
                           {"update_id": 14, "message": {"no": "chat"}}]);
        let more = json!([
            text(20, 1, "fail"),
            text(21, 1, "panic"),
            text(22, 1, "b"),
            text(23, 1, "panic"),
            text(24, 1, "panic"),
            text(25, 1, "panic"),
            text(26, 1, "c")
        ]);
        let t = Script::new([ok(first), ok(json!([])), ok(more)]);
        let (seen, handle) = noting();
        let p = Polling::start(api(&t), 1, fast(), handle).unwrap();
        until("all handled", || seen.lock().unwrap().len() == 9);
        until("confirmed", || t.calls("getUpdates").len() > 4);
        assert!(p.stop(MS * 2000));
        let mut got = seen.lock().unwrap().clone();
        got.sort();
        assert_eq!(
            got,
            [
                "a",
                "b",
                "c",
                "fail",
                "panic",
                "panic",
                "panic",
                "panic",
                "tap t:go:3"
            ]
        );
        let calls = t.calls("getUpdates");
        let offsets: Vec<&Value> = calls.iter().take(4).map(|c| &c["offset"]).collect();
        assert_eq!(offsets, [&Value::Null, &json!(15), &json!(15), &json!(27)]);
        assert_eq!(calls[0]["allowed_updates"], json!(["message", "callback_query"]));
        assert_eq!(calls[0]["timeout"], 10);
    }

    #[test]
    fn errors_are_waited_out_and_lose_nothing() {
        let conflict = json!({"ok": false, "error_code": 409, "description": "Conflict: terminated by other getUpdates"});
        let limit = json!({"ok": false, "error_code": 429, "description": "Too Many Requests",
                           "parameters": {"retry_after": 0.05}});
        let t = Script::new([
            ok(json!([text(1, 1, "a")])),
            Err("timeout"),
            Ok((409, conflict)),
            Ok((429, limit)),
            Ok((502, json!("<html>"))),
            ok(json!([text(2, 1, "b")])),
        ]);
        let (seen, handle) = noting();
        let began = Instant::now();
        let p = Polling::start(api(&t), 1, fast(), handle).unwrap();
        until("the second", || seen.lock().unwrap().len() == 2);
        assert!(began.elapsed() >= MS * 50, "as long as Telegram asked");
        assert!(p.stop(MS * 2000));
        let offsets: Vec<Value> = t
            .calls("getUpdates")
            .iter()
            .map(|c| c["offset"].clone())
            .take(6)
            .collect();
        assert_eq!(
            offsets,
            [json!(null), json!(2), json!(2), json!(2), json!(2), json!(2)]
        );
    }

    #[test]
    fn pauses_grow_to_a_limit() {
        let cfg = PollCfg::default();
        let e = ApiError::NoAnswer {
            method: "getUpdates",
            why: String::new(),
        };
        let ms: Vec<u128> = (0..9).map(|n| pause(&cfg, n, &e).as_millis()).collect();
        assert_eq!(ms, [1000, 1300, 1690, 2197, 2856, 3712, 4826, 5000, 5000]);
        assert_eq!(pause(&cfg, u32::MAX, &e).as_secs(), 5);
        let asked = |s| ApiError::Refused {
            method: "getUpdates",
            code: 429,
            why: String::new(),
            retry_after: Some(s),
        };
        assert_eq!(pause(&cfg, 0, &asked(30.0)).as_secs(), 30);
        assert_eq!(pause(&cfg, 0, &asked(-1.0)).as_secs(), 1);
    }

    #[test]
    fn a_slow_command_does_not_hold_up_the_next() {
        let t = Script::new([ok(json!([text(1, 1, "slow"), text(2, 1, "quick")]))]);
        let done = Seen::default();
        let notes = done.clone();
        let handle = move |_: &Api, e: Event| {
            if let Event::Message(m) = e {
                if m.text.as_deref() == Some("slow") {
                    std::thread::sleep(MS * 200);
                }
                notes.lock().unwrap().extend(m.text);
            }
            Ok(())
        };
        let p = Polling::start(api(&t), 1, fast(), Arc::new(handle)).unwrap();
        until("quick", || done.lock().unwrap().len() == 1);
        assert!(p.stop(MS * 2000), "the slow one is waited for");
        assert_eq!(*done.lock().unwrap(), ["quick", "slow"]);
    }

    #[test]
    fn a_stop_confirms_what_was_taken_and_takes_no_more() {
        /// The second long poll is held until the test lets it bring its update.
        struct Held {
            script: Arc<Script>,
            polls: AtomicUsize,
            gate: Mutex<bool>,
            open: Condvar,
        }
        impl Transport for Held {
            fn send(&self, r: &Request) -> Result<Response, String> {
                let holds = r.body.unwrap()["timeout"] != 0;
                if holds && self.polls.fetch_add(1, SeqCst) == 1 {
                    drop(
                        self.open
                            .wait_while(self.gate.lock().unwrap(), |open| !*open)
                            .unwrap(),
                    );
                    self.script.updates.lock().unwrap().push_back(Ok((
                        200,
                        json!({"ok": true, "result": [text(8, 1, "too late")]}).to_string(),
                    )));
                }
                self.script.send(r)
            }
        }
        let t = Arc::new(Held {
            script: Script::new([ok(json!([text(7, 1, "last")]))]),
            polls: AtomicUsize::new(0),
            gate: Mutex::new(false),
            open: Condvar::new(),
        });
        let (seen, handle) = noting();
        let api = Arc::new(Api::new(t.clone(), TOKEN));
        let p = Polling::start(api, 1, fast(), handle).unwrap();
        until("the second poll", || t.polls.load(SeqCst) == 2);
        let began = Instant::now();
        assert!(p.stop(MS * 2000));
        assert!(
            began.elapsed() < MS * 1000,
            "it does not wait for the poll in flight"
        );
        let calls = t.script.calls("getUpdates");
        assert_eq!(
            (&calls[1]["offset"], &calls[1]["timeout"]),
            (&json!(8), &json!(0))
        );

        *t.gate.lock().unwrap() = true;
        t.open.notify_all();
        until("the late answer", || t.script.calls("getUpdates").len() == 3);
        std::thread::sleep(MS * 50);
        assert_eq!(
            *seen.lock().unwrap(),
            ["last"],
            "the late update is left for the next start"
        );
        assert_eq!(t.script.calls("getUpdates").len(), 3, "and is not confirmed");
    }

    #[test]
    fn a_stop_gives_up_on_a_stuck_handler() {
        let t = Script::new([ok(json!([text(1, 1, "a")]))]);
        let began = Arc::new(AtomicUsize::new(0));
        let count = began.clone();
        let handle = move |_: &Api, _: Event| {
            count.fetch_add(1, SeqCst);
            std::thread::sleep(MS * 3000);
            Ok(())
        };
        let p = Polling::start(api(&t), 1, fast(), Arc::new(handle)).unwrap();
        until("started", || began.load(SeqCst) == 1);
        assert!(!p.stop(MS * 100));
    }

    #[test]
    fn calls_have_the_form_aiogram_gives_them() {
        let t = Script::new([]);
        let api = api(&t);
        let Some(Event::Callback(tap)) = Event::read(&mut tap(1, "p:shot:4")) else {
            panic!("a tap");
        };
        let card = tap.message.clone().unwrap();
        let buttons = vec![vec![("Да".to_owned(), "y".to_owned())]];
        let markup = json!({"inline_keyboard": [[{"text": "Да", "callback_data": "y"}]]});
        assert_eq!(api.send_message(1, "x", &Buttons::new(), true), Ok(9));
        api.send_message(1, "x", &buttons, false).unwrap();
        api.edit_text(&card, "y", &Buttons::new(), false).unwrap();
        api.edit_buttons(&card, &Buttons::new()).unwrap();
        api.answer_callback(&tap, "").unwrap();
        api.answer_callback(&tap, "Обновлено").unwrap();
        api.set_commands(&[("todo", "Разобрать")]).unwrap();
        let off = json!({"chat_id": 1, "message_id": 5, "text": "y", "disable_web_page_preview": true});
        let want = [
            ("sendMessage", json!({"chat_id": 1, "text": "x"})),
            (
                "sendMessage",
                json!({"chat_id": 1, "text": "x", "disable_web_page_preview": true, "reply_markup": markup}),
            ),
            ("editMessageText", off),
            ("editMessageReplyMarkup", json!({"chat_id": 1, "message_id": 5})),
            ("answerCallbackQuery", json!({"callback_query_id": "q"})),
            (
                "answerCallbackQuery",
                json!({"callback_query_id": "q", "text": "Обновлено"}),
            ),
            (
                "setMyCommands",
                json!({"commands": [{"command": "todo", "description": "Разобрать"}]}),
            ),
        ];
        assert_eq!(*t.seen.lock().unwrap(), want.map(|(m, b)| (m.to_owned(), b)));

        let shot = std::env::temp_dir().join(format!("jobpipe-shot-{}.png", std::process::id()));
        std::fs::write(&shot, "PNG").unwrap();
        api.reply_photo(&card, &shot, "Страница").unwrap();
        std::fs::remove_file(&shot).unwrap();
        let sent = t.calls("sendPhoto").remove(0);
        let boundary = sent[0]
            .as_str()
            .unwrap()
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap();
        let form = sent[1].as_str().unwrap().replace(boundary, "B");
        assert_eq!(
            form,
            "--B\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n1\r\n\
             --B\r\nContent-Disposition: form-data; name=\"caption\"\r\n\r\nСтраница\r\n\
             --B\r\nContent-Disposition: form-data; name=\"reply_parameters\"\r\n\r\n{\"message_id\":5}\r\n\
             --B\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"photo.png\"\r\n\
             Content-Type: image/png\r\n\r\nPNG\r\n--B--\r\n"
        );
        assert!(api.reply_photo(&card, &shot, "").is_err(), "no such file");
    }

    #[test]
    fn a_refusal_is_one_attempt_and_never_names_the_token() {
        let t = Script::new([Err("timeout")]);
        let say = |status, text: &str| *t.other.lock().unwrap() = Some((status, text.to_owned()));
        let api = api(&t);
        let m: Message = serde_json::from_value(json!({"message_id": 5, "chat": {"id": 1}})).unwrap();
        say(
            400,
            r#"{"ok": false, "error_code": 400, "description": "Bad Request: message is not modified"}"#,
        );
        let refused = api.edit_text(&m, "x", &Buttons::new(), true).unwrap_err();
        say(200, "<html>");
        let odd = api.send_message(1, "x", &Buttons::new(), true).unwrap_err();
        let silent = api.updates(None, MS).unwrap_err();
        let texts = [refused, odd, silent].map(|e| format!("{e} {e:?}"));
        assert!(
            texts[0]
                .starts_with("telegram refused editMessageText: 400 Bad Request: message is not modified")
        );
        assert!(texts[1].starts_with("telegram did not answer sendMessage: HTTP 200, not JSON"));
        assert!(texts[2].starts_with("telegram did not answer getUpdates: timeout"));
        assert!(
            texts
                .iter()
                .all(|t| !t.contains("secret") && !t.contains("api.telegram"))
        );
        assert_eq!(t.seen.lock().unwrap().len(), 3);
    }

    #[test]
    fn commands_like_aiogram() {
        let of = |text: Value, caption: Value| -> Message {
            let v = json!({"message_id": 1, "chat": {"id": 1}, "text": text, "caption": caption});
            serde_json::from_value(v).unwrap()
        };
        let read = |s: &str| {
            let m = of(json!(s), Value::Null);
            m.command()
                .map(|c| (c.name.to_owned(), c.mention.map(str::to_owned), c.args.to_owned()))
        };
        let plain = |name: &str, args: &str| Some((name.to_owned(), None, args.to_owned()));
        assert_eq!(read("/todo"), plain("todo", ""));
        assert_eq!(read(" /mute \n до 18:00 "), plain("mute", "до 18:00 "));
        assert_eq!(read("/mute   "), plain("mute", ""));
        assert_eq!(read("/wa@My_Bot +7 x\ny").unwrap().1.as_deref(), Some("My_Bot"));
        assert_eq!(read("todo /todo"), None);
        assert_eq!(read(""), None);
        assert_eq!(of(json!(""), json!("/help me")).command().unwrap().args, "me");

        let t = Script::new([]);
        *t.other.lock().unwrap() = Some((502, String::new()));
        let api = api(&t);
        assert!(api.is_me("Other_Bot"), "the name is not known yet");
        *t.other.lock().unwrap() = Some((
            200,
            json!({"ok": true, "result": {"username": "My_Bot"}}).to_string(),
        ));
        assert!(!api.is_me("Other_Bot") && api.is_me("my_bot"));
        assert_eq!(t.calls("getMe").len(), 2);
    }
}
