//! A small HTTP/1.1 server in place of aiohttp (`bot/app.py: build_web_app`, `api/worker.py: routes`).
//!
//! It serves one known client, the laptop worker (httpx, over an SSH tunnel or Tailscale), and `/healthz`. A fixed number
//! of threads each accept a connection, serve it and come back, so the listen queue is the only queue. A handler may
//! block: a long poll holds its thread. Handlers open their own SQLite connection per request, as in Python: one kept
//! open in every thread would keep a page cache of up to 2 MB each.
//!
//! Run it with `MALLOC_ARENA_MAX=2 MALLOC_MMAP_THRESHOLD_=262144`: without them glibc keeps the memory of the largest
//! upload (measured: 44 MB after a few 19 MB screenshots, 6 MB with them).

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use jobpipe_core::pystr::strip;
use jobpipe_core::{log, pyjson};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;

const MAX_HEAD: usize = 32 * 1024;
/// How often a waiting connection looks whether the server stops or needs its thread.
const LOOK: Duration = Duration::from_millis(500);
/// How long the rest of a refused body is read, so that the client sees the answer and not a reset (as aiohttp).
const LINGER: Duration = Duration::from_secs(10);

pub struct ServerCfg {
    /// Connections served at once; the others wait in the listen queue.
    pub threads: usize,
    /// Of a plain body and of each part of a form (aiohttp's `client_max_size`).
    pub max_body: usize,
    /// How long a connection may wait for its next request. httpx gives up its own idle connections after 5 s, so with
    /// more than that the server never closes one the worker is about to use.
    pub idle: Duration,
    /// For the whole head of a request, from its first byte.
    pub head: Duration,
    /// Without a single byte of the body.
    pub read: Duration,
    /// Without a single byte taken by the client.
    pub write: Duration,
}

impl Default for ServerCfg {
    fn default() -> Self {
        Self {
            threads: 16,
            max_body: 20 * 1024 * 1024, // screenshots
            idle: Duration::from_secs(30),
            head: Duration::from_secs(15),
            read: Duration::from_secs(30),
            write: Duration::from_secs(30),
        }
    }
}

// --- answers ---------------------------------------------------------------------------------------------------------

enum Content {
    Bytes(Vec<u8>),
    File(File, u64),
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    content: Content,
    close: bool,
}

impl Response {
    pub fn text(status: u16, text: impl Into<String>) -> Self {
        Self::bytes(status, "text/plain; charset=utf-8", text.into().into_bytes())
    }

    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type", content_type.to_owned())],
            content: Content::Bytes(body),
            close: false,
        }
    }

    pub fn json(value: &impl Serialize) -> Self {
        Self::json_status(200, value)
    }

    pub fn json_status(status: u16, value: &impl Serialize) -> Self {
        let body = pyjson::dumps(value).into_bytes();
        Self::bytes(status, "application/json; charset=utf-8", body)
    }

    /// `404: Not Found`: what aiohttp says when a handler raises the bare status.
    pub fn status(status: u16) -> Self {
        Self::text(status, format!("{status}: {}", reason(status)))
    }

    /// The file, read from the disk while it is sent; 404 when there is none.
    pub fn file(path: &Path) -> Self {
        let open = || {
            let file = File::open(path)?;
            let meta = file.metadata()?;
            io::Result::Ok(meta.is_file().then_some((file, meta.len())))
        };
        let Ok(Some((file, len))) = open() else {
            return Self::status(404);
        };
        let kind = match path.extension().and_then(|e| e.to_str()) {
            Some("pdf") => "application/pdf",
            Some("tex") => "application/x-tex",
            Some("txt") => "text/plain",
            Some("png") => "image/png",
            Some("json") => "application/json",
            _ => "application/octet-stream",
        };
        Self {
            content: Content::File(file, len),
            ..Self::bytes(200, kind, Vec::new())
        }
    }

    fn closing(self) -> Self {
        Self { close: true, ..self }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Request Entity Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Unknown",
    }
}

/// Why a handler has no usual answer.
pub enum Fail {
    /// Answered as it is (`raise web.HTTPNotFound()`).
    Reply(Box<Response>),
    /// Logged; the client gets a 500 without the text.
    Error(String),
}

impl From<Response> for Fail {
    fn from(r: Response) -> Self {
        Self::Reply(Box::new(r))
    }
}

impl<E: std::error::Error> From<E> for Fail {
    fn from(e: E) -> Self {
        Self::Error(e.to_string())
    }
}

pub type Reply = Result<Response, Fail>;

/// The answer to an exception nobody caught, word for word aiohttp's.
fn internal_error() -> Response {
    Response::text(500, "500 Internal Server Error\n\nServer got itself in trouble").closing()
}

// --- routes ----------------------------------------------------------------------------------------------------------

type Handler = Box<dyn Fn(&mut Request) -> Reply + Send + Sync>;

struct Route {
    method: &'static str,
    /// `/worker/artifact/{app}/{name}`
    pattern: &'static str,
    handler: Handler,
}

#[derive(Default)]
pub struct Router(Vec<Route>);

impl Router {
    /// HEAD is answered too, without the body.
    pub fn get(
        self,
        pattern: &'static str,
        f: impl Fn(&mut Request) -> Reply + Send + Sync + 'static,
    ) -> Self {
        self.on("GET", pattern, f)
    }

    pub fn post(
        self,
        pattern: &'static str,
        f: impl Fn(&mut Request) -> Reply + Send + Sync + 'static,
    ) -> Self {
        self.on("POST", pattern, f)
    }

    fn on(
        mut self,
        method: &'static str,
        pattern: &'static str,
        f: impl Fn(&mut Request) -> Reply + Send + Sync + 'static,
    ) -> Self {
        self.0.push(Route {
            method,
            pattern,
            handler: Box::new(f),
        });
        self
    }

    /// The route and its path parameters, else the answer without one.
    fn find(&self, method: &str, path: &str) -> Result<(&Route, Params), Response> {
        let method = if method == "HEAD" { "GET" } else { method };
        let mut allowed = Vec::new();
        for route in &self.0 {
            let Some(params) = matched(route.pattern, path) else {
                continue;
            };
            if route.method == method {
                return Ok((route, params));
            }
            allowed.push(route.method);
        }
        if allowed.is_empty() {
            return Err(Response::status(404));
        }
        let mut refusal = Response::status(405);
        refusal.headers.push(("Allow", allowed.join(",")));
        Err(refusal)
    }
}

/// Runs `f` only for a request with the right token; anything else gets a 401 before its body is read.
pub fn guarded(
    token: impl Into<String>,
    f: impl Fn(&mut Request) -> Reply + Send + Sync + 'static,
) -> impl Fn(&mut Request) -> Reply + Send + Sync + 'static {
    let token = token.into();
    move |r| {
        if !authorized(r.header("authorization"), &token) {
            return Err(Response::status(401).into());
        }
        f(r)
    }
}

/// `Authorization: Bearer <token>`, compared in a time that does not depend on where the texts differ. An empty token
/// lets nobody in.
pub fn authorized(header: Option<&str>, token: &str) -> bool {
    let header = header.unwrap_or("");
    let given = strip(header.strip_prefix("Bearer ").unwrap_or(header)).as_bytes();
    let token = token.as_bytes();
    let mut different = u8::from(given.len() != token.len());
    for (i, t) in token.iter().enumerate() {
        different |= std::hint::black_box(t ^ given.get(i).copied().unwrap_or(0));
    }
    !token.is_empty() && different == 0
}

type Params = Vec<(&'static str, String)>;

fn matched(pattern: &'static str, path: &str) -> Option<Params> {
    let mut params = Vec::new();
    let (mut want, mut have) = (pattern.split('/'), path.split('/'));
    loop {
        match (want.next(), have.next()) {
            (None, None) => return Some(params),
            (Some(w), Some(h)) => match w.strip_prefix('{').and_then(|w| w.strip_suffix('}')) {
                Some(name) if !h.is_empty() => params.push((name, unquote(h, false))),
                None if w == h => {}
                _ => return None,
            },
            _ => return None,
        }
    }
}

fn unquote(s: &str, plus_is_space: bool) -> String {
    let (mut out, mut rest) = (Vec::with_capacity(s.len()), s.as_bytes());
    while let [b, tail @ ..] = rest {
        rest = tail;
        let hex = |b: &u8| char::from(*b).to_digit(16);
        match (b, tail) {
            (b'%', [a, c, after @ ..]) if hex(a).is_some() && hex(c).is_some() => {
                out.extend(hex(a).zip(hex(c)).map(|(a, c)| (a * 16 + c) as u8));
                rest = after;
            }
            (b'+', _) if plus_is_space => out.push(b' '),
            _ => out.push(*b),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// --- one request -----------------------------------------------------------------------------------------------------

struct Head {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    keep_alive: bool,
}

pub struct Request<'c> {
    head: Head,
    params: Params,
    conn: &'c mut Conn,
    shared: &'c Shared,
}

impl Request<'_> {
    pub fn path(&self) -> &str {
        &self.head.path
    }

    /// `name` in lower case.
    pub fn header(&self, name: &str) -> Option<&str> {
        header(&self.head.headers, name)
    }

    pub fn query(&self, name: &str) -> Option<&str> {
        self.head
            .query
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// A `{name}` of the route's pattern; empty when it has none.
    pub fn param(&self, name: &str) -> &str {
        self.params
            .iter()
            .find(|(n, _)| *n == name)
            .map_or("", |(_, v)| v)
    }

    pub fn body(&mut self) -> Result<Vec<u8>, Fail> {
        let limit = self.shared.cfg.max_body;
        self.read_body(limit)
    }

    /// Text that is not JSON is an ordinary error, so a 500 as in Python.
    pub fn json<T: DeserializeOwned>(&mut self) -> Result<T, Fail> {
        Ok(serde_json::from_slice(&self.body()?)?)
    }

    pub fn multipart(&mut self) -> Result<Multipart, Fail> {
        let limit = self.shared.cfg.max_body;
        let kind = self.header("content-type").unwrap_or("");
        let boundary = param_of(kind, "boundary")
            .filter(|b| !b.is_empty() && b.len() <= 70 && kind.to_ascii_lowercase().starts_with("multipart/"))
            .ok_or_else(|| Response::text(400, "a multipart body is expected"))?;
        // the limit is for each part; two full parts are the most a worker has to send
        let body = self.read_body(2 * limit + MAX_HEAD)?;
        let form =
            Multipart::parse(body, &boundary).ok_or_else(|| Response::text(400, "broken multipart body"))?;
        if form.parts.iter().any(|p| p.data.len() > limit) {
            return Err(too_large(limit));
        }
        Ok(form)
    }

    fn read_body(&mut self, limit: usize) -> Result<Vec<u8>, Fail> {
        if self
            .header("expect")
            .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
            && self.conn.untouched()
        {
            self.conn.stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        }
        let declared = self.conn.left;
        if declared > limit {
            return Err(too_large(limit));
        }
        // the exact size: a growing buffer would hold the body twice
        let mut out = Vec::with_capacity(declared);
        loop {
            match self.conn.piece(&mut out, self.shared.cfg.read) {
                Ok(true) if out.len() > limit => return Err(too_large(limit)),
                Ok(true) => {}
                Ok(false) => return Ok(out),
                Err(e) => {
                    self.conn.broken = true;
                    let status = if timed_out(&e) { 408 } else { 400 };
                    return Err(Response::status(status).into());
                }
            }
        }
    }

    /// A long poll: `look` now and then every `every`, until it has something or `wait` is over. A client that has hung
    /// up gets nothing taken for it (in Python the task it leased came back only after ten minutes), and a server that
    /// stops does not wait.
    pub fn wait_for<T>(
        &self,
        wait: Duration,
        every: Duration,
        mut look: impl FnMut() -> Result<Option<T>, Fail>,
    ) -> Result<Option<T>, Fail> {
        let until = Instant::now() + wait;
        loop {
            if self.conn.hung_up() || self.stopping() {
                return Ok(None);
            }
            if let Some(found) = look()? {
                return Ok(Some(found));
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            std::thread::sleep(every.min(left));
        }
    }

    /// The server is shutting down: a handler that waits should return.
    pub fn stopping(&self) -> bool {
        self.shared.stopping.load(SeqCst)
    }
}

fn too_large(limit: usize) -> Fail {
    Response::text(413, format!("Maximum request body size {limit} exceeded.")).into()
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

/// The first `name=value` or `name="value"` after a header's main value.
fn param_of(value: &str, name: &str) -> Option<String> {
    let mut rest = value.split_once(';')?.1;
    loop {
        let (key, after) = rest.split_once('=')?;
        let (mut out, mut end) = (String::new(), after.len());
        if let Some(quoted) = after.strip_prefix('"') {
            let mut chars = quoted.char_indices();
            while let Some((i, c)) = chars.next() {
                match c {
                    '"' => {
                        end = i + 2;
                        break;
                    }
                    '\\' => out.extend(chars.next().map(|(_, c)| c)),
                    _ => out.push(c),
                }
            }
        } else {
            end = after.find(';').unwrap_or(end);
            out.push_str(after[..end].trim());
        }
        if key.trim().eq_ignore_ascii_case(name) {
            return Some(out);
        }
        rest = after[end..].trim_start().strip_prefix(';')?;
    }
}

/// A form with files. The parts are looked at inside the body, not copied out of it.
pub struct Multipart {
    body: Vec<u8>,
    parts: Vec<PartAt>,
}

struct PartAt {
    name: String,
    filename: Option<String>,
    data: Range<usize>,
}

pub struct Part<'a> {
    pub name: &'a str,
    pub filename: Option<&'a str>,
    pub data: &'a [u8],
}

impl Multipart {
    /// In the order they were sent.
    pub fn parts(&self) -> impl Iterator<Item = Part<'_>> {
        self.parts.iter().map(|p| Part {
            name: &p.name,
            filename: p.filename.as_deref(),
            data: &self.body[p.data.clone()],
        })
    }

    pub fn get(&self, name: &str) -> Option<&[u8]> {
        self.parts().find(|p| p.name == name).map(|p| p.data)
    }

    fn parse(body: Vec<u8>, boundary: &str) -> Option<Self> {
        let line = format!("\r\n--{boundary}").into_bytes();
        let mut parts = Vec::new();
        // the first boundary has no line end before it, unless there is a preamble
        let mut at = if body.starts_with(&line[2..]) {
            line.len() - 2
        } else {
            find(&body, 0, &line)? + line.len()
        };
        while !body[at..].starts_with(b"--") {
            let head = at..find(&body, at, b"\r\n\r\n")?;
            let data = head.end + 4;
            // an empty part: its last header line's end is also the start of the next boundary
            let end = find(&body, data - 2, &line)?;
            let text = String::from_utf8_lossy(&body[head]);
            let about = text.lines().find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-disposition")
                    .then_some(value)
            })?;
            parts.push(PartAt {
                name: param_of(about, "name").unwrap_or_default(),
                filename: param_of(about, "filename"),
                data: data..end.max(data),
            });
            at = end + line.len();
        }
        Some(Self { body, parts })
    }
}

fn find(body: &[u8], from: usize, what: &[u8]) -> Option<usize> {
    let mut at = from;
    loop {
        at += body.get(at..)?.iter().position(|b| *b == what[0])?;
        if body[at..].starts_with(what) {
            return Some(at);
        }
        at += 1;
    }
}

// --- the wire --------------------------------------------------------------------------------------------------------

struct Conn {
    stream: TcpStream,
    /// Bytes read and not used yet.
    buf: Vec<u8>,
    /// Bytes of the body, or of its current chunk, still to come.
    left: usize,
    chunked: bool,
    /// The body was not read to its end in a way that lets another request follow.
    broken: bool,
    started: bool,
}

fn timed_out(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

fn bad(what: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, what)
}

impl Conn {
    fn new(stream: TcpStream, cfg: &ServerCfg) -> io::Result<Self> {
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(cfg.write))?;
        Ok(Self {
            stream,
            buf: Vec::new(),
            left: 0,
            chunked: false,
            broken: false,
            started: false,
        })
    }

    /// More bytes into the buffer; 0 when the client has closed.
    fn fill(&mut self, wait: Duration) -> io::Result<usize> {
        self.stream
            .set_read_timeout(Some(wait.max(Duration::from_millis(1))))?;
        let mut chunk = [0; 16 * 1024];
        loop {
            match self.stream.read(&mut chunk) {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    return Ok(n);
                }
            }
        }
    }

    /// Waits for the first byte of the next request. False: this connection is over.
    fn next_request(&mut self, shared: &Shared) -> bool {
        let since = Instant::now();
        while self.buf.is_empty() {
            let waited = since.elapsed();
            let needed = waited > LOOK && shared.free.load(SeqCst) == 0; // others may be queueing for this thread
            if shared.stopping.load(SeqCst) || needed || waited > shared.cfg.idle {
                return false;
            }
            match self.fill(LOOK.min(shared.cfg.idle)) {
                Ok(0) => return false,
                Err(e) if !timed_out(&e) => return false,
                _ => {}
            }
        }
        true
    }

    /// The bytes up to and including `end`, taken out of the buffer.
    fn until(&mut self, end: &[u8], max: usize, deadline: Instant) -> io::Result<Vec<u8>> {
        let mut seen = 0;
        loop {
            if let Some(at) = find(&self.buf, seen, end) {
                return Ok(self.buf.drain(..at + end.len()).collect());
            }
            if self.buf.len() > max {
                return Err(bad("too long"));
            }
            seen = self.buf.len().saturating_sub(end.len() - 1);
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            if self.fill(left)? == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
        }
    }

    fn head(&mut self, wait: Duration) -> io::Result<Head> {
        while self.buf.starts_with(b"\r\n") {
            self.buf.drain(..2);
        }
        let raw = self.until(b"\r\n\r\n", MAX_HEAD, Instant::now() + wait)?;
        let head = parse_head(&String::from_utf8_lossy(&raw))?;
        let length = header(&head.headers, "content-length");
        let coding = header(&head.headers, "transfer-encoding");
        (self.left, self.chunked) = match (length, coding) {
            (None, None) => (0, false),
            (Some(n), None) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
                (n.parse().map_err(|_| bad("content length"))?, false)
            }
            (None, Some(c)) if c.eq_ignore_ascii_case("chunked") => (0, true),
            _ => return Err(bad("body framing")),
        };
        self.started = false;
        Ok(head)
    }

    fn untouched(&self) -> bool {
        !self.started && self.buf.is_empty() && (self.left > 0 || self.chunked)
    }

    /// The next bytes of the body; false at its end.
    fn piece(&mut self, out: &mut Vec<u8>, wait: Duration) -> io::Result<bool> {
        self.started = true;
        if self.left == 0 {
            if !self.chunked {
                return Ok(false);
            }
            let line = self.until(b"\r\n", 1024, Instant::now() + wait)?;
            let size = String::from_utf8_lossy(&line);
            let size = size.split(';').next().unwrap_or("").trim();
            if size.is_empty() || !size.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(bad("chunk size"));
            }
            self.left = usize::from_str_radix(size, 16).map_err(|_| bad("chunk size"))?;
            if self.left == 0 {
                while self.until(b"\r\n", MAX_HEAD, Instant::now() + wait)?.len() > 2 {} // trailers
                self.chunked = false;
                return Ok(false);
            }
        }
        if self.buf.is_empty() && self.fill(wait)? == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        let n = self.left.min(self.buf.len());
        out.extend_from_slice(&self.buf[..n]);
        self.buf.drain(..n);
        self.left -= n;
        if self.left == 0 && self.chunked && self.until(b"\r\n", 2, Instant::now() + wait)?.len() != 2 {
            return Err(bad("chunk end"));
        }
        Ok(true)
    }

    /// Reads what the handler left of the body. False: another request cannot follow.
    fn skip_body(&mut self) -> bool {
        let until = Instant::now() + LINGER;
        let mut waste = Vec::new();
        while !self.broken {
            waste.clear();
            match self.piece(&mut waste, until.saturating_duration_since(Instant::now())) {
                Ok(true) if Instant::now() < until => {}
                Ok(true) | Err(_) => break,
                Ok(false) => return true,
            }
        }
        false
    }

    /// Whether the client has closed its side.
    fn hung_up(&self) -> bool {
        if !self.buf.is_empty() || self.stream.set_nonblocking(true).is_err() {
            return false;
        }
        let seen = self.stream.peek(&mut [0]);
        let _ = self.stream.set_nonblocking(false);
        match seen {
            Ok(n) => n == 0,
            Err(e) => !timed_out(&e) && e.kind() != ErrorKind::Interrupted,
        }
    }

    /// `with_body` is false for a HEAD request.
    fn send(&mut self, r: Response, with_body: bool, keep_alive: bool) -> io::Result<()> {
        let length = match &r.content {
            Content::Bytes(b) => b.len() as u64,
            Content::File(_, len) => *len,
        };
        let mut out = format!(
            "HTTP/1.1 {} {}\r\nContent-Length: {length}\r\n",
            r.status,
            reason(r.status)
        );
        for (name, value) in &r.headers {
            out += &format!("{name}: {value}\r\n");
        }
        out += if keep_alive {
            "Connection: keep-alive\r\n\r\n"
        } else {
            "Connection: close\r\n\r\n"
        };
        let mut out = out.into_bytes();
        match r.content {
            Content::Bytes(body) if with_body => {
                if body.len() < 64 * 1024 {
                    out.extend(body); // one packet for a short answer
                    return self.stream.write_all(&out);
                }
                self.stream.write_all(&out)?;
                self.stream.write_all(&body)
            }
            Content::File(file, len) if with_body => {
                self.stream.write_all(&out)?;
                // a file cut short meanwhile must not look whole to the client
                if io::copy(&mut file.take(len), &mut self.stream)? < len {
                    return Err(ErrorKind::UnexpectedEof.into());
                }
                Ok(())
            }
            _ => self.stream.write_all(&out),
        }
    }
}

fn parse_head(text: &str) -> io::Result<Head> {
    let mut lines = text.split("\r\n");
    let mut words = lines.next().unwrap_or("").split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return Err(bad("request line"));
    };
    let old = match version {
        "HTTP/1.1" => false,
        "HTTP/1.0" => true,
        _ => return Err(bad("version")),
    };
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_uppercase()) || !target.starts_with('/') {
        return Err(bad("request line"));
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines.filter(|l| !l.is_empty()) {
        let (name, value) = line.split_once(':').ok_or_else(|| bad("header"))?;
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(bad("header"));
        }
        let name = name.to_ascii_lowercase();
        if name == "content-length" && header(&headers, &name).is_some() {
            return Err(bad("two content lengths"));
        }
        headers.push((name, value.trim().to_owned()));
    }
    let wish = header(&headers, "connection").unwrap_or("").to_ascii_lowercase();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query.split('&').filter(|p| !p.is_empty()).map(|p| {
        let (name, value) = p.split_once('=').unwrap_or((p, ""));
        (unquote(name, true), unquote(value, true))
    });
    Ok(Head {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.collect(),
        keep_alive: if old {
            wish.contains("keep-alive")
        } else {
            !wish.contains("close")
        },
        headers,
    })
}

// --- the server ------------------------------------------------------------------------------------------------------

struct Shared {
    router: Router,
    cfg: ServerCfg,
    stopping: AtomicBool,
    /// Threads waiting for a connection.
    free: AtomicUsize,
}

pub struct Server {
    addr: SocketAddr,
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Server {
    /// Listens when it returns. Port 0 takes a free one, see [`Server::addr`].
    pub fn start(addr: impl ToSocketAddrs, cfg: ServerCfg, router: Router) -> io::Result<Self> {
        let listener = Arc::new(TcpListener::bind(addr)?);
        let addr = listener.local_addr()?;
        let count = cfg.threads.max(1);
        let shared = Arc::new(Shared {
            router,
            cfg,
            stopping: AtomicBool::new(false),
            free: AtomicUsize::new(0),
        });
        let spawn = |i| {
            let (listener, shared) = (listener.clone(), shared.clone());
            let name = format!("http-{i}");
            std::thread::Builder::new()
                .name(name)
                .spawn(move || accept(&listener, &shared))
        };
        let threads = (0..count).map(spawn).collect::<io::Result<_>>()?;
        Ok(Self {
            addr,
            shared,
            threads,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// No new requests; those in work may take up to `grace`. False when some were still running after it: their
    /// threads end with the process.
    pub fn stop(self, grace: Duration) -> bool {
        self.shared.stopping.store(true, SeqCst);
        let until = Instant::now() + grace;
        let mut door = self.addr;
        if door.ip().is_unspecified() {
            door.set_ip(match door {
                SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            });
        }
        loop {
            if self.threads.iter().all(JoinHandle::is_finished) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            // a thread that waits for a connection wakes up only for one
            if self.shared.free.load(SeqCst) > 0 {
                let _ = TcpStream::connect_timeout(&door, Duration::from_millis(200));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn accept(listener: &TcpListener, shared: &Shared) {
    while !shared.stopping.load(SeqCst) {
        shared.free.fetch_add(1, SeqCst);
        let next = listener.accept();
        shared.free.fetch_sub(1, SeqCst);
        match next {
            Ok(_) if shared.stopping.load(SeqCst) => return,
            Ok((stream, _)) => {
                // nothing a client sends may cost the server a thread
                let _ = catch_unwind(AssertUnwindSafe(|| serve(stream, shared)));
            }
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::ConnectionAborted) => {}
            Err(e) => {
                log::error("http", "accept failed", json!({"error": e.to_string()}));
                std::thread::sleep(Duration::from_millis(200)); // out of file descriptors: do not spin
            }
        }
    }
}

fn serve(stream: TcpStream, shared: &Shared) {
    let Ok(mut conn) = Conn::new(stream, &shared.cfg) else {
        return;
    };
    while conn.next_request(shared) {
        let head = match conn.head(shared.cfg.head) {
            Ok(head) => head,
            Err(e) => {
                let status = match e.kind() {
                    ErrorKind::InvalidData => 400,
                    _ if timed_out(&e) => 408,
                    _ => return, // the client is gone
                };
                let _ = conn.send(Response::status(status), true, false);
                return;
            }
        };
        let (wants_more, with_body) = (head.keep_alive, head.method != "HEAD");
        let answer = answer(head, &mut conn, shared);
        let keep = wants_more && !answer.close && !conn.broken && !shared.stopping.load(SeqCst);
        if conn.send(answer, with_body, keep).is_err() || !conn.skip_body() || !keep {
            return;
        }
    }
}

fn answer(head: Head, conn: &mut Conn, shared: &Shared) -> Response {
    let (method, path) = (head.method.clone(), head.path.clone());
    let refused = |r: Response| {
        let data = json!({"method": method, "path": path, "status": r.status});
        log::warning("http", "request refused", data);
        r
    };
    let (route, params) = match shared.router.find(&method, &path) {
        Ok(found) => found,
        Err(r) => return refused(r),
    };
    let mut request = Request {
        head,
        params,
        conn,
        shared,
    };
    let error = match catch_unwind(AssertUnwindSafe(|| (route.handler)(&mut request))) {
        Ok(Ok(r)) => return r,
        Ok(Err(Fail::Reply(r))) => return refused(*r),
        Ok(Err(Fail::Error(e))) => e,
        Err(panic) => {
            let text = panic.downcast_ref::<String>().map(String::as_str);
            let text = text
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("");
            format!("panic: {text}")
        }
    };
    let data = json!({"method": method, "path": path, "error": error});
    log::error("http", "error handling a request", data);
    internal_error()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_right_token_opens() {
        assert!(authorized(Some("Bearer s3cret"), "s3cret"));
        assert!(authorized(Some("s3cret"), "s3cret") && authorized(Some("Bearer  s3cret "), "s3cret"));
        for wrong in [
            "Bearer s3cre",
            "Bearer s3cret1",
            "bearer s3cret",
            "Bearer ",
            "",
            "Bearer пароль",
        ] {
            assert!(!authorized(Some(wrong), "s3cret"), "{wrong}");
        }
        assert!(!authorized(None, "s3cret") && !authorized(None, "") && !authorized(Some("Bearer "), ""));
    }

    #[test]
    fn paths_and_their_parameters() {
        let p = "/worker/artifact/{app}/{name}";
        let got = matched(p, "/worker/artifact/app:gh%3Aa+1/%D1%8F%2F%zz").unwrap();
        assert_eq!(
            got,
            [("app", "app:gh:a+1".to_owned()), ("name", "я/%zz".to_owned())]
        );
        for other in [
            "/worker/artifact/a",
            "/worker/artifact//x",
            "/worker/artifact/a/b/",
            "/worker/artifact/a/b/c",
        ] {
            assert!(matched(p, other).is_none(), "{other}");
        }
    }

    #[test]
    fn heads() {
        let h =
            parse_head("GET /a%20b?x=1%2C2&y=a+b&x=3&z HTTP/1.1\r\nHost: h\r\nX-A:  b c \r\n\r\n").unwrap();
        assert_eq!((h.path.as_str(), h.keep_alive), ("/a%20b", true));
        let query = [("x", "1,2"), ("y", "a b"), ("x", "3"), ("z", "")];
        assert_eq!(h.query, query.map(|(a, b)| (a.to_owned(), b.to_owned())));
        assert_eq!(header(&h.headers, "x-a"), Some("b c"));
        for wrong in [
            "GET / HTTP/2\r\n",
            "GET /\r\n",
            "get / HTTP/1.1\r\n",
            "GET / HTTP/1.1\r\nno colon\r\n",
            "GET / HTTP/1.1\r\na b: c\r\n",
            "GET x HTTP/1.1\r\n",
            "\u{16}\u{3}\u{1}",
        ] {
            assert!(parse_head(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn forms() {
        let body = "preamble\r\n--b\r\nContent-Disposition: form-data; name=\"json\"\r\nContent-Type: application/json\
                    \r\n\r\n{\"a\": \"\r\n-\"}\r\n--b\r\ncontent-disposition: form-data; filename=\"a;\\\"b.png\"; \
                    name=shot\r\n\r\n\r\n--b--\r\n";
        let form = Multipart::parse(body.into(), "b").unwrap();
        let parts: Vec<_> = form.parts().map(|p| (p.name, p.filename, p.data)).collect();
        assert_eq!(
            parts,
            [
                ("json", None, "{\"a\": \"\r\n-\"}".as_bytes()),
                ("shot", Some("a;\"b.png"), b"".as_slice())
            ]
        );
        assert!(form.get("shot").is_some() && form.get("other").is_none());
        for cut in [
            "",
            "--b",
            "--b\r\n\r\n",
            "--b\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nx",
        ] {
            assert!(Multipart::parse(cut.into(), "b").is_none(), "{cut:?}");
        }
    }
}
