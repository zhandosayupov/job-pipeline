//! Polite HTTP for sources (`adapters/http.py`): one User-Agent, robots.txt, per-host pacing, small retries.
//!
//! A refusal (robots, 401/403, 429, a captcha page) is [`FetchError::Blocked`] and is never worked around: no proxies,
//! no fingerprint changes, no captcha solving (ADR 0012).

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Read;
use std::time::{Duration, Instant};

use serde_json::Value;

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
    pub location: Option<String>,
    pub retry_after: Option<String>,
    pub body: Box<dyn Read>,
}

impl Response {
    /// The body as text, at most `limit` bytes. UTF-8 unless the answer says it is Latin-1.
    pub fn text(&mut self, limit: u64) -> std::io::Result<String> {
        let mut out = Vec::new();
        self.body.by_ref().take(limit).read_to_end(&mut out)?;
        let kind = self.content_type.to_ascii_lowercase();
        if kind.contains("charset=iso-8859-1") || kind.contains("charset=latin-1") {
            return Ok(out.into_iter().map(char::from).collect());
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }
}

pub struct Request<'a> {
    pub url: &'a str,
    /// A POST with this body, else a GET.
    pub body: Option<&'a Value>,
    pub headers: &'a [(&'a str, &'a str)],
    pub timeout: Duration,
    pub follow_redirects: bool,
}

/// One request on the wire. Tests replace it, so no test needs the network.
pub trait Transport {
    /// Err holds a short reason without the URL.
    fn send(&self, request: &Request) -> Result<Response, String>;

    /// A POST of bytes that are not JSON (a multipart form with a file); `request.body` is not looked at.
    fn send_raw(&self, _request: &Request, _content_type: &str, _body: &[u8]) -> Result<Response, String> {
        Err("this transport sends JSON only".into())
    }
}

#[derive(Default)]
pub struct UreqTransport {
    agent: std::sync::OnceLock<ureq::Agent>, // one TLS setup and one pool for all threads of the bot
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
        let header = |name| Some(r.headers().get(name)?.to_str().ok()?.to_owned());
        let content_type = header("content-type").unwrap_or_default();
        let (location, retry_after) = (header("location"), header("retry-after"));
        let body = Box::new(r.into_body().into_reader().take(MAX_BODY));
        Ok(Response {
            status,
            content_type,
            location,
            retry_after,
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

macro_rules! configured {
    ($builder:expr, $r:expr) => {{
        let mut b = $builder
            .config()
            .max_redirects(if $r.follow_redirects { 20 } else { 0 })
            .timeout_connect(Some($r.timeout))
            .timeout_recv_response(Some($r.timeout))
            .timeout_recv_body(Some($r.timeout * 4)) // for the whole body; httpx's limit is per read
            .build();
        for (name, value) in $r.headers {
            b = b.header(*name, *value);
        }
        b
    }};
}

impl Transport for UreqTransport {
    fn send(&self, r: &Request) -> Result<Response, String> {
        Self::read(match r.body {
            None => configured!(self.agent().get(r.url), r).call(),
            Some(body) => configured!(self.agent().post(r.url), r)
                .header("content-type", "application/json")
                .send(body.to_string()),
        })
    }

    fn send_raw(&self, r: &Request, content_type: &str, body: &[u8]) -> Result<Response, String> {
        Self::read(
            configured!(self.agent().post(r.url), r)
                .header("content-type", content_type)
                .send(body),
        )
    }
}

/// Recorded answers from this machine instead of the network, to compare with Python: `https://host/path` is asked at
/// `<base>/https/host/path`.
pub struct Replay<T> {
    pub base: String,
    pub inner: T,
}

impl<T: Transport> Transport for Replay<T> {
    fn send(&self, r: &Request) -> Result<Response, String> {
        let mut at = r.url.to_owned();
        for _ in 0..20 {
            let (scheme, host, path) = split_url(&at);
            let url = format!("{}/{scheme}/{host}{path}", self.base);
            // never followed by the client: a recorded Location names the real site
            let answer = self.inner.send(&Request {
                url: &url,
                follow_redirects: false,
                ..*r
            })?;
            match &answer.location {
                Some(to) if r.follow_redirects && (300..400).contains(&answer.status) => {
                    at = join_url(&at, to)
                }
                _ => return Ok(answer),
            }
        }
        Err("too many redirects".into())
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

/// Why an answer could not be read.
enum Bad {
    BrokeOff,
    NotJson,
    Final(FetchError),
}

impl From<serde_json::Error> for Bad {
    fn from(e: serde_json::Error) -> Self {
        if e.is_io() { Bad::BrokeOff } else { Bad::NotJson }
    }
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

fn escaped(s: &str, keep: impl Fn(u8) -> bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if keep(b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `urllib.parse.urlencode`.
pub fn urlencode<K: AsRef<str>, V: AsRef<str>>(params: &[(K, V)]) -> String {
    let quote =
        |s: &str| escaped(s, |b| b.is_ascii_alphanumeric() || b"_.-~ ".contains(&b)).replace(' ', "+");
    let pairs = params
        .iter()
        .map(|(k, v)| format!("{}={}", quote(k.as_ref()), quote(v.as_ref())));
    pairs.collect::<Vec<_>>().join("&")
}

/// The URL as it goes on the wire: with the parameters, and nothing a request line cannot hold.
fn wire_url(url: &str, params: &[(&str, &str)]) -> String {
    let url = url.split('#').next().unwrap_or(url);
    let mut out = escaped(url, |b| b.is_ascii_graphic() && !b"\"<>`{}|\\^".contains(&b));
    if !params.is_empty() {
        out.truncate(out.find('?').unwrap_or(out.len()));
        out.push('?');
        out.push_str(&urlencode(params));
    }
    out
}

/// `urljoin` for what a Location header holds.
fn join_url(url: &str, location: &str) -> String {
    let (scheme, host, path) = split_url(url);
    if location.contains("://") {
        location.to_owned()
    } else if let Some(rest) = location.strip_prefix("//") {
        format!("{scheme}://{rest}")
    } else if location.starts_with('/') {
        format!("{scheme}://{host}{location}")
    } else {
        let path = path.split(['?', '#']).next().unwrap_or("");
        let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
        format!(
            "{scheme}://{host}{}{location}",
            if dir.is_empty() { "/" } else { dir }
        )
    }
}

/// `https://host/path?q` -> (`https`, `host`, `/path?q`)
pub fn split_url(url: &str) -> (&str, &str, &str) {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    (scheme, &rest[..end], &rest[end..])
}

/// `urlsplit(url).hostname` in lower case. None without a host, and for a URL Python refuses to split.
pub fn hostname(url: &str) -> Option<String> {
    let url: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let scheme_ok = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    };
    let rest = match url.split_once(':') {
        Some((scheme, rest)) if scheme_ok(scheme) => rest,
        _ => &url,
    };
    let authority = rest.strip_prefix("//")?.split(['/', '?', '#']).next()?;
    let at = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let host = match (at.split_once('['), at.contains(']')) {
        (Some((_, bracketed)), true) => bracketed.split(']').next()?,
        (None, false) => at.split(':').next()?,
        _ => return None,
    };
    Some(host.to_lowercase()).filter(|h| !h.is_empty())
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
        params: &[(&str, &str)],
        mut parse: impl FnMut(&mut dyn Read) -> serde_json::Result<T>,
    ) -> Result<T, FetchError> {
        self.fetch(url, params, None, &[], |body| parse(body).map_err(Into::into))
    }

    /// GET, the JSON answer as a value: for answers of a page or two.
    pub fn get_value(&self, url: &str, params: &[(&str, &str)]) -> Result<Value, FetchError> {
        self.get_value_with(url, params, &[])
    }

    pub fn get_value_with(
        &self,
        url: &str,
        params: &[(&str, &str)],
        headers: &[(&str, &str)],
    ) -> Result<Value, FetchError> {
        self.fetch(url, params, None, headers, |body| {
            Ok(serde_json::from_reader(body)?)
        })
    }

    /// A read-only search API that takes its query as a POST body (Workday); never for anything that changes state.
    pub fn post_json(&self, url: &str, body: &Value) -> Result<Value, FetchError> {
        self.fetch(url, &[], Some(body), &[], |body| {
            Ok(serde_json::from_reader(body)?)
        })
    }

    pub fn get_text(&self, url: &str, params: &[(&str, &str)]) -> Result<String, FetchError> {
        self.request(url, params, None, &[], |mut r| match r.text(MAX_BODY) {
            Ok(t) if r.content_type.contains("html") => {
                Self::refuse_captcha(url, &t).map(|()| t).map_err(Bad::Final)
            }
            Ok(t) => Ok(t),
            Err(_) => Err(Bad::BrokeOff),
        })
    }

    /// Where `url` redirects to, without going there; None when it answers with a page of its own. One attempt.
    pub fn redirect_target(&self, url: &str) -> Result<Option<String>, FetchError> {
        if !self.allowed(url) {
            return Err(FetchError::Blocked(format!("robots.txt disallows {url}")));
        }
        let host = split_url(url).1;
        self.pace(host);
        let r = self
            .send(&wire_url(url, &[]), None, &[], false)
            .map_err(|e| FetchError::Failed(format!("{url}: {e}")))?;
        match r.status {
            401 | 403 | 429 => Err(FetchError::Blocked(format!("HTTP {} from {host}", r.status))),
            300..=399 => Ok(r.location.filter(|l| !l.is_empty()).map(|l| join_url(url, &l))),
            _ => Ok(None),
        }
    }

    fn refuse_captcha(url: &str, page: &str) -> Result<(), FetchError> {
        let start = crate::pystr::head(page, 20_000);
        if CAPTCHA_MARKERS.iter().any(|m| start.contains(m)) {
            let host = split_url(url).1;
            return Err(FetchError::Blocked(format!("captcha or bot check on {host}")));
        }
        Ok(())
    }

    fn fetch<T>(
        &self,
        url: &str,
        params: &[(&str, &str)],
        body: Option<&Value>,
        headers: &[(&str, &str)],
        mut parse: impl FnMut(&mut dyn Read) -> Result<T, Bad>,
    ) -> Result<T, FetchError> {
        self.request(url, params, body, headers, |mut r| {
            if !r.content_type.contains("html") {
                return parse(&mut r.body);
            }
            let page = r.text(MAX_BODY).map_err(|_| Bad::BrokeOff)?;
            Self::refuse_captcha(url, &page).map_err(Bad::Final)?;
            parse(&mut page.as_bytes())
        })
    }

    fn send(
        &self,
        url: &str,
        body: Option<&Value>,
        headers: &[(&str, &str)],
        follow_redirects: bool,
    ) -> Result<Response, String> {
        let mut all = vec![("user-agent", self.cfg.user_agent.as_str())];
        all.extend_from_slice(headers);
        self.transport.send(&Request {
            url,
            body,
            headers: &all,
            timeout: self.cfg.timeout,
            follow_redirects,
        })
    }

    fn request<T>(
        &self,
        url: &str,
        params: &[(&str, &str)],
        body: Option<&Value>,
        headers: &[(&str, &str)],
        mut read: impl FnMut(Response) -> Result<T, Bad>,
    ) -> Result<T, FetchError> {
        if !self.allowed(url) {
            return Err(FetchError::Blocked(format!("robots.txt disallows {url}")));
        }
        let host = split_url(url).1;
        let wire = wire_url(url, params);
        let mut last_error = String::new();
        for attempt in 0..=self.cfg.retries {
            self.pace(host);
            match self.send(&wire, body, headers, true) {
                Err(e) => last_error = e,
                Ok(r) if matches!(r.status, 401 | 403 | 429) => {
                    return Err(FetchError::Blocked(format!("HTTP {} from {host}", r.status)));
                }
                Ok(r) if r.status >= 500 => last_error = format!("HTTP {}", r.status),
                Ok(r) if r.status >= 400 => {
                    return Err(FetchError::Failed(format!("HTTP {} for {url}", r.status)));
                }
                Ok(r) => match read(r) {
                    Ok(v) => return Ok(v),
                    Err(Bad::BrokeOff) => last_error = "the transfer broke off".into(),
                    Err(Bad::NotJson) => return Err(FetchError::Failed(format!("{url}: not JSON"))),
                    Err(Bad::Final(e)) => return Err(e),
                },
            }
            if attempt < self.cfg.retries {
                (self.sleep)(Duration::from_secs(2 * u64::from(attempt + 1)));
            }
        }
        Err(FetchError::Failed(format!("{url}: {last_error}")))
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
        match self.send(&format!("{site}/robots.txt"), None, &[], true) {
            Ok(r) if (400..500).contains(&r.status) => None,
            Ok(mut r) if r.status < 400 => Some(match r.text(1 << 20) {
                Ok(text) => Robots::parse(&text),
                Err(_) => Robots::disallow_all(),
            }),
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
                location: None,
                retry_after: None,
                body: Box::new(std::io::Cursor::new(body.clone())),
            }),
            Some((_, Err(e))) => Err(e.clone()),
            None => Ok(Response {
                status: 404,
                content_type: String::new(),
                location: None,
                retry_after: None,
                body: Box::new(std::io::empty()),
            }),
        }
    }
}

#[cfg(any(test, feature = "testing"))]
impl Transport for FakeTransport {
    fn send(&self, r: &Request) -> Result<Response, String> {
        self.seen
            .borrow_mut()
            .push(r.body.map_or_else(|| r.url.to_owned(), Value::to_string));
        self.answer(r.url)
    }

    fn send_raw(&self, r: &Request, content_type: &str, body: &[u8]) -> Result<Response, String> {
        let seen = format!("{content_type}\n{}", String::from_utf8_lossy(body));
        self.seen.borrow_mut().push(seen);
        self.answer(r.url)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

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
        let out = Http::with_sleep(t, cfg(), |d| naps.borrow_mut().push(d)).get_value(url, &[]);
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
    fn urls_on_the_wire() {
        let params = [("q", "c++ visa"), ("area[]", "NLD"), ("t", "a,b_~é")];
        assert_eq!(
            wire_url("https://h/x#top", &params),
            "https://h/x?q=c%2B%2B+visa&area%5B%5D=NLD&t=a%2Cb_~%C3%A9"
        );
        assert_eq!(
            wire_url("https://h/é b?a=1&b=%20", &[]),
            "https://h/%C3%A9%20b?a=1&b=%20"
        );
        for (location, want) in [
            ("https://o/z", "https://o/z"),
            ("//o/z", "https://o/z"),
            ("/z", "https://h/z"),
            ("z", "https://h/a/z"),
        ] {
            assert_eq!(join_url("https://h/a/b?c", location), want);
        }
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
