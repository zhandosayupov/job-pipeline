//! Polite HTTP for sources (`adapters/http.py`): one User-Agent, robots.txt, per-host pacing, small retries.
//!
//! A refusal (robots, 401/403, 429, a captcha page) is [`FetchError::Blocked`] and is never worked around: no proxies,
//! no fingerprint changes, no captcha solving (ADR 0012).

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Read;
use std::time::{Duration, Instant};

use crate::robots::Robots;

const CAPTCHA_MARKERS: [&str; 5] = [
    "g-recaptcha",
    "h-captcha",
    "cf-challenge",
    "challenge-platform",
    "captcha-delivery",
];
/// Several times the largest board seen (42 MB). The body is a stream, so this bounds time, not memory.
const MAX_BODY: u64 = 256 * 1024 * 1024;

pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub body: Box<dyn Read>,
}

impl Response {
    /// The start of the body as text, for pages and short answers.
    pub fn text(&mut self, limit: u64) -> String {
        let mut out = Vec::new();
        let _ = self.body.by_ref().take(limit).read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }
}

/// One request on the wire. Tests replace it, so no test needs the network.
pub trait Transport {
    /// Err holds a short reason without the URL.
    fn get(&self, url: &str, user_agent: &str, timeout: Duration) -> Result<Response, String>;
    fn post_json(&self, url: &str, body: &serde_json::Value, timeout: Duration) -> Result<Response, String>;
}

#[derive(Default)]
pub struct UreqTransport {
    agent: std::cell::OnceCell<ureq::Agent>,
}

impl UreqTransport {
    fn agent(&self) -> &ureq::Agent {
        self.agent.get_or_init(|| {
            ureq::Agent::config_builder()
                .http_status_as_error(false)
                .max_redirects(20)
                .build()
                .new_agent()
        })
    }

    fn read(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<Response, String> {
        let r = r.map_err(|e| reason(&e))?;
        let status = r.status().as_u16();
        let content_type = r
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let body = Box::new(r.into_body().into_reader().take(MAX_BODY));
        Ok(Response {
            status,
            content_type,
            body,
        })
    }
}

fn reason(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Timeout(_) => "timeout".into(),
        ureq::Error::HostNotFound => "host not found".into(),
        ureq::Error::Io(e) => format!("io: {}", e.kind()),
        _ => "transport error".into(), // the text may hold the URL, and Telegram's URL holds the token
    }
}

impl Transport for UreqTransport {
    fn get(&self, url: &str, user_agent: &str, timeout: Duration) -> Result<Response, String> {
        let r = self
            .agent()
            .get(url)
            .config()
            .timeout_connect(Some(timeout))
            .timeout_recv_response(Some(timeout))
            .timeout_recv_body(Some(timeout * 4)) // for the whole body; httpx's limit is per read
            .build()
            .header("user-agent", user_agent)
            .call();
        Self::read(r)
    }

    fn post_json(&self, url: &str, body: &serde_json::Value, timeout: Duration) -> Result<Response, String> {
        let r = self
            .agent()
            .post(url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("content-type", "application/json")
            .send(body.to_string());
        Self::read(r)
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    /// The site refused us: stop this source for this run and tell the owner.
    #[error("{0}")]
    Blocked(String),
    /// Network or server error after the retries.
    #[error("{0}")]
    Failed(String),
}

pub struct HttpCfg {
    pub user_agent: String,
    pub min_interval: Duration,
    pub host_intervals: HashMap<String, Duration>,
    pub timeout: Duration,
    pub respect_robots: bool,
    pub retries: u32,
}

pub struct Http<'a> {
    transport: &'a dyn Transport,
    cfg: HttpCfg,
    sleep: Box<dyn Fn(Duration) + 'a>,
    last: RefCell<HashMap<String, Instant>>,
    robots: RefCell<HashMap<String, Option<Robots>>>,
}

/// `https://host/path?q` -> (`https`, `host`, `/path?q`)
fn split_url(url: &str) -> (&str, &str, &str) {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    (scheme, &rest[..end], &rest[end..])
}

impl<'a> Http<'a> {
    pub fn new(transport: &'a dyn Transport, cfg: HttpCfg) -> Self {
        Self::with_sleep(transport, cfg, std::thread::sleep)
    }

    pub fn with_sleep(transport: &'a dyn Transport, cfg: HttpCfg, sleep: impl Fn(Duration) + 'a) -> Self {
        Self {
            transport,
            cfg,
            sleep: Box::new(sleep),
            last: RefCell::default(),
            robots: RefCell::default(),
        }
    }

    /// GET, with the JSON body parsed while it arrives: a board is never held in memory whole. `parse` runs again
    /// after a broken transfer, so it must not keep anything from an earlier call.
    pub fn get_json<T>(
        &self,
        url: &str,
        mut parse: impl FnMut(&mut dyn Read) -> serde_json::Result<T>,
    ) -> Result<T, FetchError> {
        if !self.allowed(url) {
            return Err(FetchError::Blocked(format!("robots.txt disallows {url}")));
        }
        let host = split_url(url).1;
        let shown = url.split('?').next().unwrap_or(url); // as Python reports it
        let mut last_error = String::new();
        for attempt in 0..=self.cfg.retries {
            self.pace(host);
            match self.transport.get(url, &self.cfg.user_agent, self.cfg.timeout) {
                Err(e) => last_error = e,
                Ok(r) if matches!(r.status, 401 | 403 | 429) => {
                    return Err(FetchError::Blocked(format!("HTTP {} from {host}", r.status)));
                }
                Ok(r) if r.status >= 500 => last_error = format!("HTTP {}", r.status),
                Ok(r) if r.status >= 400 => {
                    return Err(FetchError::Failed(format!("HTTP {} for {shown}", r.status)));
                }
                Ok(mut r) if r.content_type.contains("html") => {
                    let page = r.text(80_000);
                    let page = crate::pystr::head(&page, 20_000);
                    if CAPTCHA_MARKERS.iter().any(|m| page.contains(m)) {
                        return Err(FetchError::Blocked(format!("captcha or bot check on {host}")));
                    }
                    return Err(FetchError::Failed(format!("{shown}: not JSON")));
                }
                Ok(mut r) => match parse(&mut r.body) {
                    Ok(v) => return Ok(v),
                    Err(e) if e.is_io() => last_error = "the transfer broke off".into(),
                    Err(_) => return Err(FetchError::Failed(format!("{shown}: not JSON"))),
                },
            }
            if attempt < self.cfg.retries {
                (self.sleep)(Duration::from_secs(2 * u64::from(attempt + 1)));
            }
        }
        Err(FetchError::Failed(format!("{shown}: {last_error}")))
    }

    fn pace(&self, host: &str) {
        let interval = self
            .cfg
            .host_intervals
            .get(host)
            .copied()
            .unwrap_or(self.cfg.min_interval);
        let wait = self
            .last
            .borrow()
            .get(host)
            .map(|t| interval.saturating_sub(t.elapsed()));
        if let Some(wait) = wait.filter(|w| !w.is_zero()) {
            (self.sleep)(wait);
        }
        self.last.borrow_mut().insert(host.to_owned(), Instant::now());
    }

    fn allowed(&self, url: &str) -> bool {
        if !self.cfg.respect_robots {
            return true;
        }
        let (scheme, host, path) = split_url(url);
        let site = format!("{scheme}://{host}");
        if !self.robots.borrow().contains_key(&site) {
            let rules = self.load_robots(&site, host);
            self.robots.borrow_mut().insert(site.clone(), rules);
        }
        self.robots.borrow()[&site]
            .as_ref()
            .is_none_or(|r| r.allows(&self.cfg.user_agent, path))
    }

    /// RFC 9309: 4xx means no restrictions; 5xx or unreachable means everything is disallowed.
    fn load_robots(&self, site: &str, host: &str) -> Option<Robots> {
        self.pace(host);
        match self.transport.get(
            &format!("{site}/robots.txt"),
            &self.cfg.user_agent,
            self.cfg.timeout,
        ) {
            Ok(r) if (400..500).contains(&r.status) => None,
            Ok(mut r) if r.status < 400 => Some(Robots::parse(&r.text(1 << 20))),
            _ => Some(Robots::disallow_all()),
        }
    }
}

/// Status, content type and body, or a transport error.
#[cfg(any(test, feature = "testing"))]
type Scripted = Result<(u16, String, Vec<u8>), String>;

/// Scripted answers for tests: the first rule whose text is in the URL answers.
#[cfg(any(test, feature = "testing"))]
#[derive(Default)]
pub struct FakeTransport {
    pub rules: RefCell<Vec<(String, Scripted)>>,
    pub seen: RefCell<Vec<String>>,
}

#[cfg(any(test, feature = "testing"))]
impl FakeTransport {
    pub fn on(self, part: &str, status: u16, content_type: &str, body: &[u8]) -> Self {
        self.set(part, Ok((status, content_type, body)));
        self
    }

    pub fn set(&self, part: &str, answer: Result<(u16, &str, &[u8]), &str>) {
        let answer = answer
            .map(|(s, c, b)| (s, c.to_owned(), b.to_vec()))
            .map_err(str::to_owned);
        let mut rules = self.rules.borrow_mut();
        rules.retain(|(p, _)| p != part);
        rules.push((part.to_owned(), answer));
    }

    fn answer(&self, url: &str) -> Result<Response, String> {
        let rules = self.rules.borrow();
        match rules.iter().find(|(p, _)| url.contains(p.as_str())) {
            Some((_, Ok((status, ctype, body)))) => Ok(Response {
                status: *status,
                content_type: ctype.clone(),
                body: Box::new(std::io::Cursor::new(body.clone())),
            }),
            Some((_, Err(e))) => Err(e.clone()),
            None => Ok(Response {
                status: 404,
                content_type: String::new(),
                body: Box::new(std::io::empty()),
            }),
        }
    }
}

#[cfg(any(test, feature = "testing"))]
impl Transport for FakeTransport {
    fn get(&self, url: &str, _: &str, _: Duration) -> Result<Response, String> {
        self.seen.borrow_mut().push(url.to_owned());
        self.answer(url)
    }

    fn post_json(&self, url: &str, body: &serde_json::Value, _: Duration) -> Result<Response, String> {
        self.seen.borrow_mut().push(body.to_string());
        self.answer(url)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn cfg() -> HttpCfg {
        HttpCfg {
            user_agent: "jobpipe/0.1".into(),
            min_interval: Duration::from_secs(1),
            host_intervals: HashMap::new(),
            timeout: Duration::from_secs(5),
            respect_robots: true,
            retries: 2,
        }
    }

    fn get(t: &FakeTransport, url: &str) -> (Result<Value, FetchError>, Vec<Duration>) {
        let naps = RefCell::new(Vec::new());
        let out = Http::with_sleep(t, cfg(), |d| naps.borrow_mut().push(d))
            .get_json(url, |r| serde_json::from_reader(r));
        (out, naps.into_inner())
    }

    #[test]
    fn a_refusal_is_final() {
        for status in [401, 403, 429] {
            let t = FakeTransport::default().on("/x", status, "", b"");
            let want = Err(FetchError::Blocked(format!("HTTP {status} from h")));
            assert_eq!(get(&t, "https://h/x").0, want);
            assert_eq!(t.seen.borrow().len(), 2, "robots.txt and one request, no retry");
        }
        let t = FakeTransport::default().on("/x", 200, "text/html", b"<div class=g-recaptcha>");
        assert!(matches!(get(&t, "https://h/x").0, Err(FetchError::Blocked(_))));
    }

    #[test]
    fn json_is_parsed_and_junk_is_not_retried() {
        let t = FakeTransport::default().on("/x", 200, "application/json", b"{\"a\": 1}");
        assert_eq!(get(&t, "https://h/x").0, Ok(json!({"a": 1})));
        let t = FakeTransport::default().on("/x", 200, "application/json", b"{\"a\": ");
        assert_eq!(
            get(&t, "https://h/x").0,
            Err(FetchError::Failed("https://h/x: not JSON".into()))
        );
        assert_eq!(t.seen.borrow().len(), 2);
    }

    #[test]
    fn robots_decide_before_the_request() {
        let t = FakeTransport::default().on("robots.txt", 200, "text/plain", b"User-agent: *\nDisallow: /x");
        assert!(matches!(get(&t, "https://h/x").0, Err(FetchError::Blocked(_))));
        assert_eq!(t.seen.borrow().len(), 1);
        let t = FakeTransport::default()
            .on("robots.txt", 500, "", b"")
            .on("/x", 200, "", b"ok");
        assert!(matches!(get(&t, "https://h/x").0, Err(FetchError::Blocked(_))));
    }

    #[test]
    fn server_errors_are_retried_and_requests_are_paced() {
        let t = FakeTransport::default().on("/x", 503, "", b"");
        let (out, naps) = get(&t, "https://h/x");
        assert_eq!(out, Err(FetchError::Failed("https://h/x: HTTP 503".into())));
        assert_eq!(t.seen.borrow().len(), 4);
        assert!(naps.contains(&Duration::from_secs(2)) && naps.contains(&Duration::from_secs(4)));
        assert!(
            naps[0] > Duration::from_millis(900),
            "a second between requests to one host"
        );
    }
}
