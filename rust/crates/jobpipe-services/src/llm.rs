//! LLM router (`services/llm_router.py`, `adapters/llm/openai_compat.py`, ADR 0004): per-task provider chains with
//! quotas, cooldowns, a circuit breaker, checked output with one repair, and a usage ledger.

use std::path::Path;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use jobpipe_core::clock::{Clock, day_start, iso, shift};
use jobpipe_core::config::{
    Config, LlmConfig, LlmModel, LlmProvider, LlmTask, QuotaScope, Redaction, Secrets,
};
use jobpipe_core::db::tx;
use jobpipe_core::http::{Request, Transport};
use jobpipe_core::pystr::{head, strip};
use jobpipe_core::queue::random;
use jobpipe_core::{Error, log};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter, types::Value as Sql};
use serde_json::{Value, json};

use crate::lax::{self, Answer};
use crate::prompts::{self, Pseudonymizer};

const USER_AGENT: &str = "jobpipe/0.1";
const MAX_ANSWER: u64 = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    /// No provider in the chain gave a valid answer; each line says why one did not.
    #[error("{task}: no provider succeeded ({})", if .attempts.is_empty() { "chain empty".to_owned() } else { .attempts.join("; ") })]
    Unavailable { task: String, attempts: Vec<String> },
    #[error(transparent)]
    Other(#[from] Error),
}

impl From<rusqlite::Error> for LlmError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Other(e.into())
    }
}

type Result<T, E = LlmError> = std::result::Result<T, E>;

#[derive(Debug)]
pub struct Completion<T> {
    pub text: String,
    pub data: T,
    pub provider: String,
    pub model: String,
    pub latency_ms: i64,
    pub attempts: Vec<String>,
}

/// One (provider, model) pair of a task's chain; None when the config does not have it.
struct Target<'a> {
    name: &'a str,
    provider: Option<&'a LlmProvider>,
    model: Option<LlmModel>,
}

impl Target<'_> {
    fn key(&self) -> String {
        match &self.model {
            Some(m) => format!("{}/{}", self.name, m.id),
            None => self.name.to_owned(),
        }
    }
}

struct Reply {
    text: String,
    tokens_in: i64,
    tokens_out: i64,
}

enum CallError {
    Timeout(String),
    Http {
        status: u16,
        message: String,
        retry_after_s: Option<f64>,
    },
}

pub struct Router<'a> {
    pub conn: &'a Connection,
    pub clock: &'a dyn Clock,
    pub cfg: &'a LlmConfig,
    pub secrets: &'a Secrets,
    pub transport: &'a dyn Transport,
    pub prompts_dir: &'a Path,
    /// Personal values of the knowledge base, hidden in personal requests besides those of the config.
    pub pii: Vec<(String, Vec<String>)>,
    pub sleep: fn(Duration),
}

impl<'a> Router<'a> {
    pub fn new(
        cfg: &'a Config,
        conn: &'a Connection,
        clock: &'a dyn Clock,
        transport: &'a dyn Transport,
    ) -> Self {
        Self {
            conn,
            clock,
            cfg: &cfg.llm,
            secrets: &cfg.secrets,
            transport,
            prompts_dir: &cfg.prompts_dir,
            pii: cfg.llm.pii_values.0.clone(),
            sleep: std::thread::sleep,
        }
    }

    /// Plain text, whatever it is.
    pub fn complete(&self, task: &str, variables: &[(&str, &str)], personal: bool) -> Result<Completion<()>> {
        self.run(task, variables, personal, false, None, |_| Ok(()))
    }

    /// The daily question of the self-check to one provider, past the task's own chain.
    pub fn ping(&self, provider: &str) -> Result<Completion<()>> {
        let chain = [provider.to_owned()];
        self.run(
            "ping",
            &[("word", "selfcheck")],
            false,
            false,
            Some(&chain),
            |_| Ok(()),
        )
    }

    /// A JSON answer read into `T`; an answer that does not fit is sent back once to be repaired.
    pub fn complete_as<T: Answer>(
        &self,
        task: &str,
        variables: &[(&str, &str)],
        personal: bool,
    ) -> Result<Completion<T>> {
        self.run(task, variables, personal, true, None, parse)
    }

    fn run<T>(
        &self,
        task: &str,
        variables: &[(&str, &str)],
        personal: bool,
        json_mode: bool,
        chain: Option<&[String]>,
        parse: fn(&str) -> std::result::Result<T, String>,
    ) -> Result<Completion<T>> {
        let cfg = self
            .cfg
            .tasks
            .get(task)
            .ok_or_else(|| Error::Invalid(format!("no LLM task {task:?} in llm.yaml")))?;
        let mut messages = prompts::render(self.prompts_dir, task, &cfg.prompt_version, variables)?;
        let mut pseudo = None;
        if personal && self.cfg.pii_redaction == Redaction::Required {
            let p = Pseudonymizer::new(&self.pii)?;
            for m in &mut messages {
                m["content"] = p.redact(m["content"].as_str().unwrap_or_default()).into();
            }
            pseudo = Some(p);
        }
        let chars: usize = messages
            .iter()
            .map(|m| m["content"].as_str().unwrap_or_default().chars().count())
            .sum();
        let estimate = (chars / 4) as i64 + cfg.max_tokens;
        let mut attempts: Vec<String> = Vec::new();
        for target in self.expand(chain.unwrap_or(&cfg.chain)) {
            let (Some(provider), Some(model)) = (target.provider, &target.model) else {
                note_once(
                    &mut attempts,
                    format!("{}: skipped (not configured)", target.name),
                );
                continue;
            };
            let key = match self.usable_key(provider, personal) {
                Ok(key) => key,
                Err(why) => {
                    note_once(&mut attempts, format!("{}: skipped ({why})", target.name));
                    continue;
                }
            };
            if let Some(why) = self.skip_model(&target, provider, model, estimate)? {
                attempts.push(format!("{}: skipped ({why})", target.key()));
                continue;
            }
            let call = Call {
                router: self,
                task,
                cfg,
                key,
                provider,
                model,
                name: target.key(),
                provider_name: target.name,
                json_mode,
                pseudo: pseudo.as_ref(),
            };
            if let Some(mut done) = call.run(messages.clone(), parse, &mut attempts)? {
                done.attempts = attempts;
                return Ok(done);
            }
        }
        Err(LlmError::Unavailable {
            task: task.to_owned(),
            attempts,
        })
    }

    /// The chain as single models; `g` plus `g/big` does not call big twice.
    fn expand<'c>(&'c self, chain: &'c [String]) -> Vec<Target<'c>> {
        let mut out: Vec<Target> = Vec::new();
        for entry in chain {
            let (name, model) = entry.split_once('/').unwrap_or((entry, ""));
            let provider = self.cfg.providers.get(name);
            let mut models: Vec<Option<LlmModel>> = match provider {
                None => vec![None],
                Some(p) => p.resolved_models().into_iter().map(Some).collect(),
            };
            if provider.is_some() && !model.is_empty() {
                models.retain(|m| m.as_ref().is_some_and(|m| m.id == model));
            }
            for model in models {
                let t = Target {
                    name,
                    provider,
                    model,
                };
                if !out.iter().any(|o| o.key() == t.key()) {
                    out.push(t);
                }
            }
        }
        out
    }

    fn usable_key(&self, p: &LlmProvider, personal: bool) -> std::result::Result<&str, String> {
        if !p.enabled {
            return Err("disabled".into());
        }
        let key = self
            .secrets
            .get(&p.key_env)
            .ok_or_else(|| format!("no key {}", p.key_env))?;
        if personal && p.trains_on_data && !self.cfg.personal_on_training_providers {
            return Err("trains on data".into());
        }
        Ok(key)
    }

    fn skip_model(&self, t: &Target, p: &LlmProvider, m: &LlmModel, estimate: i64) -> Result<Option<String>> {
        if !m.enabled {
            return Ok(Some("model disabled or not configured".into()));
        }
        let now = self.clock.now();
        let stamp = iso(now);
        let state = self.state(&t.key())?;
        if let Some(until) = state.cooldown_until.filter(|u| *u > stamp) {
            return Ok(Some(format!("cooldown until {until}")));
        }
        if let Some(until) = state.breaker_until.filter(|u| *u > stamp) {
            return Ok(Some(format!("breaker open until {until}")));
        }
        let shared = p.quota_scope == QuotaScope::Provider;
        let limits = if shared { &p.limits } else { &m.limits };
        let used = |since: Timestamp| -> Result<(i64, i64)> {
            let mut args: Vec<Sql> = vec![t.name.to_owned().into()];
            let mut of_model = "";
            if !shared {
                of_model = " AND model = ?";
                args.push(m.id.clone().into());
            }
            args.push(iso(since).into());
            let sql = format!(
                "SELECT COUNT(*), COALESCE(SUM(tokens_in + tokens_out), 0) FROM llm_calls \
                 WHERE provider = ?{of_model} AND ts >= ?"
            );
            Ok(self
                .conn
                .query_row(&sql, params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?)))?)
        };
        let (calls_min, tokens_min) = used(shift(now, -60.0))?;
        let (calls_day, tokens_day) = used(day_start(now, &p.day_reset_tz)?)?;
        let over = |limit: Option<i64>, would_be: i64| limit.is_some_and(|l| would_be > l);
        Ok([
            (over(limits.rpm, calls_min + 1), "rpm quota"),
            (over(limits.rpd, calls_day + 1), "rpd quota"),
            (over(limits.tpm, tokens_min + estimate), "tpm quota"),
            (over(limits.tpd, tokens_day + estimate), "tpd quota"),
        ]
        .into_iter()
        .find(|(over, _)| *over)
        .map(|(_, why)| why.to_owned()))
    }

    // --- provider state ------------------------------------------------------------------------------------------

    fn state(&self, name: &str) -> Result<ProviderState> {
        let read = || {
            self.conn
                .query_row(
                    "SELECT cooldown_until, consecutive_failures, breaker_until FROM provider_state WHERE provider = ?",
                    [name],
                    |r| {
                        Ok(ProviderState {
                            cooldown_until: r.get(0)?,
                            failures: r.get(1)?,
                            breaker_until: r.get(2)?,
                        })
                    },
                )
                .optional()
        };
        if let Some(s) = read()? {
            return Ok(s);
        }
        self.write(
            "INSERT OR IGNORE INTO provider_state(provider) VALUES (?)",
            &[name.to_owned().into()],
        )?;
        Ok(read()?.unwrap_or_default())
    }

    fn write(&self, sql: &str, args: &[Sql]) -> Result<()> {
        tx(self.conn, |c| {
            c.execute(sql, params_from_iter(args))?;
            Ok(())
        })?;
        Ok(())
    }

    fn cool_down(&self, name: &str, seconds: f64) -> Result<()> {
        self.state(name)?;
        let until = iso(shift(self.clock.now(), seconds));
        self.write(
            "UPDATE provider_state SET cooldown_until = ? WHERE provider = ?",
            &[until.into(), name.to_owned().into()],
        )
    }

    fn failure(&self, name: &str) -> Result<()> {
        let s = self.state(name)?;
        let (mut n, mut breaker) = (s.failures + 1, s.breaker_until);
        if n >= self.cfg.breaker_threshold {
            let until = iso(shift(self.clock.now(), self.cfg.breaker_minutes * 60.0));
            log::warning(
                "llm",
                "llm breaker open",
                json!({"provider": name, "until": until}),
            );
            (n, breaker) = (0, Some(until));
        }
        self.write(
            "UPDATE provider_state SET consecutive_failures = ?, breaker_until = ? WHERE provider = ?",
            &[n.into(), breaker.into(), name.to_owned().into()],
        )
    }

    fn success(&self, name: &str) -> Result<()> {
        self.state(name)?;
        self.write(
            "UPDATE provider_state SET consecutive_failures = 0, breaker_until = NULL WHERE provider = ?",
            &[name.to_owned().into()],
        )
    }
}

#[derive(Default)]
struct ProviderState {
    cooldown_until: Option<String>,
    failures: i64,
    breaker_until: Option<String>,
}

/// How an attempt ends when the model never gave the JSON it was asked for: the labeler splits the batch then.
pub const INVALID_OUTPUT: &str = "invalid output after repair";

/// Once per provider, not once per model.
fn note_once(attempts: &mut Vec<String>, line: String) {
    if !attempts.contains(&line) {
        attempts.push(line);
    }
}

/// One model asked for one answer: the call, its retry after a passing failure, its repair.
struct Call<'a> {
    router: &'a Router<'a>,
    task: &'a str,
    cfg: &'a LlmTask,
    key: &'a str,
    provider: &'a LlmProvider,
    model: &'a LlmModel,
    name: String,
    provider_name: &'a str,
    json_mode: bool,
    pseudo: Option<&'a Pseudonymizer>,
}

impl Call<'_> {
    fn run<T>(
        &self,
        mut messages: Vec<Value>,
        parse: fn(&str) -> std::result::Result<T, String>,
        attempts: &mut Vec<String>,
    ) -> Result<Option<Completion<T>>> {
        let router = self.router;
        let (mut may_retry, mut repaired) = (true, false);
        loop {
            let start = Instant::now();
            let answer = self.send(&messages);
            let latency = start.elapsed().as_millis() as i64;
            let reply = match answer {
                Ok(reply) => reply,
                Err(CallError::Http {
                    status: 429,
                    message,
                    retry_after_s,
                }) => {
                    self.record(
                        "rate_limited",
                        latency,
                        None,
                        Some(&format!("HTTP 429: {message}")),
                    )?;
                    let cooldown = retry_after_s.unwrap_or(router.cfg.default_cooldown_s);
                    router.cool_down(&self.name, cooldown)?;
                    attempts.push(format!("{}: 429, cooldown {cooldown:.0}s", self.name));
                    return Ok(None);
                }
                Err(e) => {
                    let (status, error, line, passing) = match e {
                        CallError::Timeout(e) => ("timeout", e, "timeout".to_owned(), true),
                        CallError::Http { status, message, .. } => {
                            let e = format!("HTTP {status}: {message}");
                            ("error", e.clone(), e, status == 0 || status >= 500)
                        }
                    };
                    self.record(status, latency, None, Some(&error))?;
                    if passing && may_retry {
                        may_retry = false;
                        let wait = router.cfg.retry_backoff_s * (1.0 + random());
                        (router.sleep)(Duration::from_secs_f64(wait.max(0.0)));
                        continue;
                    }
                    router.failure(&self.name)?;
                    attempts.push(format!("{}: {line}", self.name));
                    return Ok(None);
                }
            };
            let text = self
                .pseudo
                .map_or_else(|| reply.text.clone(), |p| p.restore(&reply.text));
            match parse(&text) {
                Ok(data) => {
                    self.record("ok", latency, Some(&reply), None)?;
                    router.success(&self.name)?;
                    attempts.push(format!("{}: ok", self.name));
                    return Ok(Some(Completion {
                        text,
                        data,
                        provider: self.provider_name.to_owned(),
                        model: self.model.id.clone(),
                        latency_ms: latency,
                        attempts: Vec::new(),
                    }));
                }
                Err(why) => {
                    self.record("invalid_output", latency, Some(&reply), Some(&why))?;
                    if repaired {
                        router.failure(&self.name)?;
                        attempts.push(format!("{}: {INVALID_OUTPUT}", self.name));
                        return Ok(None);
                    }
                    repaired = true;
                    messages.push(json!({"role": "assistant", "content": reply.text}));
                    let ask = format!(
                        "That reply was not valid JSON for the required format ({why}). Reply again with the \
                         corrected JSON object only."
                    );
                    messages.push(json!({"role": "user", "content": ask}));
                }
            }
        }
    }

    fn send(&self, messages: &[Value]) -> std::result::Result<Reply, CallError> {
        let mut body = json!({"model": self.model.id, "messages": messages, "temperature": self.cfg.temperature,
                              "max_tokens": self.cfg.max_tokens});
        if self.json_mode && self.provider.json_mode {
            body["response_format"] = json!({"type": "json_object"});
        }
        let auth = format!("Bearer {}", self.key);
        let seconds = self.model.timeout_s.unwrap_or(self.provider.timeout_s);
        let request = Request {
            url: &format!(
                "{}/chat/completions",
                self.provider.base_url.trim_end_matches('/')
            ),
            body: Some(&body),
            headers: &[("authorization", &auth), ("user-agent", USER_AGENT)],
            timeout: Duration::try_from_secs_f64(seconds).unwrap_or(Duration::from_secs(60)),
            follow_redirects: false,
        };
        let http = |status, message: String, retry_after_s| CallError::Http {
            status,
            message: head(&message, 200).to_owned(),
            retry_after_s,
        };
        let failed = |e: String| match e.as_str() {
            "timeout" => CallError::Timeout(e),
            _ => http(0, format!("transport: {e}"), None),
        };
        let mut r = self.router.transport.send(&request).map_err(failed)?;
        let retry_after = r
            .retry_after
            .as_deref()
            .and_then(|v| parse_retry_after(v, Timestamp::now()));
        let text = r.text(MAX_ANSWER).map_err(|e| {
            failed(match e.kind() {
                std::io::ErrorKind::TimedOut => "timeout".into(),
                kind => format!("the answer broke off: {kind}"),
            })
        })?;
        let data: Option<Value> = serde_json::from_str(&text).ok();
        if r.status != 200 {
            return Err(http(r.status, error_message(data, &text), retry_after));
        }
        let malformed = || http(502, "malformed response".into(), None);
        let data = data.ok_or_else(malformed)?;
        let content = match data.pointer("/choices/0/message/content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) => String::new(),
            _ => return Err(malformed()),
        };
        let tokens = |name: &str| data["usage"][name].as_i64().unwrap_or(0);
        Ok(Reply {
            text: content,
            tokens_in: tokens("prompt_tokens"),
            tokens_out: tokens("completion_tokens"),
        })
    }

    fn record(&self, status: &str, latency: i64, reply: Option<&Reply>, error: Option<&str>) -> Result<()> {
        let (tokens_in, tokens_out) = reply.map_or((0, 0), |r| (r.tokens_in, r.tokens_out));
        let router = self.router;
        tx(router.conn, |c| {
            c.execute(
                "INSERT INTO llm_calls(ts, task, provider, model, prompt_version, status, tokens_in, tokens_out, \
                 latency_ms, error) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    iso(router.clock.now()),
                    self.task,
                    self.provider_name,
                    self.model.id,
                    self.cfg.prompt_version,
                    status,
                    tokens_in,
                    tokens_out,
                    latency,
                    error
                ],
            )?;
            Ok(())
        })?;
        if status != "ok" {
            let data = json!({"task": self.task, "target": self.name, "status": status,
                              "error": head(error.unwrap_or(""), 200)});
            log::warning("llm", "llm call failed", data);
        }
        Ok(())
    }
}

/// The JSON object in a reply, which may stand in a code fence or between words.
pub fn parse<T: Answer>(text: &str) -> std::result::Result<T, String> {
    let mut raw = strip(text);
    if raw.starts_with("```") {
        raw = raw.trim_matches('`');
    }
    let (Some(start), Some(end)) = (raw.find('{'), raw.rfind('}')) else {
        return Err("no JSON object in reply".into());
    };
    let object = raw.get(start..=end).unwrap_or("");
    let object = serde_json::from_str(object).map_err(|e| format!("not valid JSON: {e}"))?;
    lax::read(&object)
}

fn error_message(data: Option<Value>, text: &str) -> String {
    let said = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_owned);
    let data = match data {
        None => return text.to_owned(),
        Some(Value::Array(mut items)) if !items.is_empty() => items.swap_remove(0),
        Some(v) => v,
    };
    let error = data.get("error").unwrap_or(&data);
    let message = error.get("message").filter(|m| !m.is_null() && *m != "");
    said(message.unwrap_or(error))
}

/// Seconds, or an HTTP date.
fn parse_retry_after(value: &str, now: Timestamp) -> Option<f64> {
    let seconds = value.trim().parse::<f64>().ok().filter(|s| s.is_finite());
    let at = || jiff::fmt::rfc2822::parse(value).ok().map(|z| z.timestamp());
    seconds
        .or_else(|| Some(at()?.duration_since(now).as_secs_f64()))
        .map(|s| s.max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_is_seconds_or_a_date() {
        let now = "2026-11-26T06:00:00Z".parse().unwrap();
        assert_eq!(parse_retry_after("7.5", now), Some(7.5));
        assert_eq!(parse_retry_after("-3", now), Some(0.0));
        assert_eq!(
            parse_retry_after("Thu, 26 Nov 2026 06:01:00 GMT", now),
            Some(60.0)
        );
        assert_eq!(parse_retry_after("soon", now), None);
    }

    #[test]
    fn what_a_provider_says_about_an_error() {
        let m = |s: &str| error_message(serde_json::from_str(s).ok(), s);
        assert_eq!(m(r#"{"error": {"message": "busy"}}"#), "busy");
        assert_eq!(m(r#"[{"error": {"message": "listed"}}]"#), "listed");
        assert_eq!(m(r#"{"error": "plain"}"#), "plain");
        assert_eq!(m("<html>"), "<html>");
    }
}
