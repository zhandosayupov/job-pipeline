//! A raw message split into its parts the way Python's `email` splits it (`feedparser.py`, `message.py` of 3.12.16
//! with `policy.default`), and the two transfer encodings. Lenient like Python: a broken message still gives parts.

use std::cell::OnceCell;

use jobpipe_core::pystr::{is_space, strip};

use crate::charset::{self, Charset, Errors};
use crate::header::{self, Parsed, Stop};

/// Parts inside parts; Python gives up on its recursion limit.
const MAX_DEPTH: usize = 100;

pub(crate) enum Body {
    /// As it stands in the message, still encoded.
    Raw(Vec<u8>),
    Parts(Vec<usize>),
}

/// A header parameter. A tuple in Python when it was written the RFC 2231 way.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Param {
    Plain(String),
    Encoded { charset: Option<String>, text: String },
}

pub(crate) struct Part {
    /// Values without line breaks, other bytes than ASCII escaped.
    headers: Vec<(String, String)>,
    pub body: Body,
    in_digest: bool,
    content_type: OnceCell<String>,
}

pub(crate) struct Message {
    /// The first one is the message itself.
    pub parts: Vec<Part>,
}

/// `str(msg[name])` for a header that is there.
fn read_header(name: &str, raw: &str) -> Parsed<String> {
    let text = match name {
        "from" | "to" | "cc" => header::address_text(&header::address_list(raw)?)?,
        "message-id" => header::message_id(raw)?.text()?,
        "content-type" => header::parameterized(raw, true)?.0.text()?,
        "content-disposition" => header::parameterized(raw, false)?.0.text()?,
        "date" => raw.to_owned(),
        _ => header::unstructured(raw).text()?,
    };
    Ok(charset::sanitize(text))
}

impl Part {
    fn raw_header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name))?;
        Some(&found.1)
    }

    /// The first header of this (lower case) name, decoded.
    pub fn header(&self, name: &str) -> Parsed<Option<String>> {
        self.raw_header(name).map(|v| read_header(name, v)).transpose()
    }

    pub fn all_headers(&self, name: &str) -> Parsed<Vec<String>> {
        let found = self.headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name));
        found.map(|(_, v)| read_header(name, v)).collect()
    }

    /// `get_content_type()`: `text/plain` when there is none or it makes no sense.
    pub fn content_type(&self) -> Parsed<&str> {
        if let Some(known) = self.content_type.get() {
            return Ok(known);
        }
        let kind = match self.header("content-type")? {
            None if self.in_digest => "message/rfc822".to_owned(),
            None => "text/plain".to_owned(),
            Some(v) => {
                let kind = strip(v.split(';').next().unwrap_or("")).to_lowercase();
                if kind.matches('/').count() == 1 {
                    kind
                } else {
                    "text/plain".to_owned()
                }
            }
        };
        Ok(self.content_type.get_or_init(|| kind))
    }

    pub fn main_type(&self) -> Parsed<&str> {
        Ok(self.content_type()?.split('/').next().unwrap_or(""))
    }

    pub fn is_attachment(&self) -> Parsed<bool> {
        let Some(raw) = self.raw_header("content-disposition") else {
            return Ok(false);
        };
        let (tree, disposition) = header::parameterized(raw, false)?;
        tree.text()?; // Python reads the parameters at once, and a broken one raises
        Ok(disposition.as_deref() == Some("attachment"))
    }

    pub fn param(&self, name: &str, of_header: &str) -> Parsed<Option<Param>> {
        let Some(value) = self.header(of_header)? else {
            return Ok(None);
        };
        Ok(params(&value)
            .into_iter()
            .find(|(n, _)| n.to_lowercase() == name)
            .map(|(_, v)| match v {
                Param::Plain(v) => Param::Plain(unquote(&v)),
                Param::Encoded { charset, text } => Param::Encoded {
                    charset,
                    text: unquote(&text),
                },
            }))
    }

    /// `get_boundary()`
    fn boundary(&self) -> Parsed<Option<String>> {
        let found = self.param("boundary", "content-type")?;
        Ok(found.map(|b| collapse(b).trim_end_matches(is_space).to_owned()))
    }

    /// `get_filename()`
    pub fn filename(&self) -> Parsed<Option<String>> {
        let found = match self.param("filename", "content-disposition")? {
            None => self.param("name", "content-type")?,
            found => found,
        };
        Ok(found.map(|f| strip(&collapse(f)).to_owned()))
    }

    /// `get_content_charset()`
    pub fn charset(&self) -> Parsed<Option<String>> {
        let name = match self.param("charset", "content-type")? {
            None => return Ok(None),
            Some(Param::Plain(v)) => v,
            Some(Param::Encoded { charset: set, text }) => {
                let set = set.filter(|s| !s.is_empty()).unwrap_or("us-ascii".into());
                let decoded =
                    charset::lookup(&set).and_then(|s| s.decode(&raw_unicode(&text), Errors::Escape));
                decoded.filter(|d| !charset::has_escapes(d)).unwrap_or(text)
            }
        };
        Ok(name.is_ascii().then(|| name.to_lowercase()))
    }

    /// `get_payload(decode=True)`: None for a part that consists of parts.
    pub fn payload(&self) -> Parsed<Option<Vec<u8>>> {
        let Body::Raw(raw) = &self.body else {
            return Ok(None);
        };
        let how = self
            .raw_header("content-transfer-encoding")
            .map(header::transfer_encoding)
            .transpose()?;
        Ok(Some(match how.as_deref() {
            Some("quoted-printable") => decode_quoted_printable(raw),
            Some("base64") => {
                let joined: Vec<u8> = raw
                    .iter()
                    .copied()
                    .filter(|b| !matches!(b, b'\r' | b'\n'))
                    .collect();
                decode_base64(&joined)
            }
            _ => raw.clone(), // uuencode too: nobody has sent that for decades
        }))
    }
}

impl Message {
    pub fn parse(raw: &[u8]) -> Parsed<Self> {
        let mut feed = Feed {
            lines: lines(raw).rev().collect(),
            ends: Vec::new(),
            parts: Vec::new(),
            last: 0,
        };
        feed.part(None)?;
        Ok(Self { parts: feed.parts })
    }

    pub fn root(&self) -> &Part {
        &self.parts[0]
    }

    /// `walk()`: every part, outer ones first. They are made in this order.
    pub fn walk(&self) -> impl Iterator<Item = &Part> {
        self.parts.iter()
    }

    /// `get_body(preferencelist=(subtype,))`: the first `text/<subtype>` that is not an attachment.
    pub fn text_body(&self, subtype: &str) -> Parsed<Option<&Part>> {
        self.find_text(self.root(), subtype)
    }

    fn find_text<'a>(&'a self, part: &'a Part, subtype: &str) -> Parsed<Option<&'a Part>> {
        if part.is_attachment()? {
            return Ok(None);
        }
        let (main, sub) = part.content_type()?.split_once('/').unwrap_or(("text", "plain"));
        if main == "text" {
            return Ok((sub == subtype).then_some(part));
        }
        if main != "multipart" || !matches!(self.root().body, Body::Parts(_)) {
            return Ok(None);
        }
        let kids = match &part.body {
            Body::Parts(kids) => &kids[..],
            // Python takes the first character of the text for a part
            Body::Raw(raw) if sub == "related" && !raw.is_empty() => {
                return Err(Stop::Fatal("multipart/related without parts"));
            }
            Body::Raw(_) => &[],
        };
        let kids = kids.iter().map(|k| &self.parts[*k]);
        if sub != "related" {
            for kid in kids {
                if let Some(found) = self.find_text(kid, subtype)? {
                    return Ok(Some(found));
                }
            }
            return Ok(None);
        }
        let mut root = None;
        if let Some(Param::Plain(start)) = part.param("start", "content-type")?.filter(|s| !is_empty(s)) {
            for kid in kids.clone() {
                if kid.header("content-id")?.is_some_and(|id| id == start) {
                    root = Some(kid);
                    break;
                }
            }
        }
        match root.or_else(|| kids.clone().next()) {
            Some(kid) => self.find_text(kid, subtype),
            None => Ok(None),
        }
    }
}

fn is_empty(p: &Param) -> bool {
    matches!(p, Param::Plain(s) if s.is_empty())
}

// --- splitting ----------------------------------------------------------------------------------------------------

/// Lines with their ends; `\r`, `\n` and `\r\n` end a line.
fn lines(raw: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
    let mut out = Vec::new();
    let mut rest = raw;
    while !rest.is_empty() {
        let end = rest
            .iter()
            .position(|b| matches!(b, b'\r' | b'\n'))
            .map_or(rest.len(), |i| {
                i + if rest[i..].starts_with(b"\r\n") { 2 } else { 1 }
            });
        let (line, after) = rest.split_at(end);
        out.push(line);
        rest = after;
    }
    out.into_iter()
}

fn without_end(line: &[u8]) -> &[u8] {
    let cut = [&b"\r\n"[..], b"\r", b"\n"]
        .into_iter()
        .find_map(|end| line.strip_suffix(end));
    cut.unwrap_or(line)
}

/// Is the line `--boundary`? Some(true) for the closing `--boundary--`.
fn boundary_line(line: &[u8], boundary: &[u8]) -> Option<bool> {
    let rest = without_end(line).strip_prefix(b"--")?.strip_prefix(boundary)?;
    let blank = |s: &[u8]| s.iter().all(|b| matches!(b, b' ' | b'\t'));
    match rest.strip_prefix(b"--") {
        Some(after) if blank(after) => Some(true),
        _ => blank(rest).then_some(false),
    }
}

/// `headerRE`: `Name:`, a continued line, or the `From ` line of a mailbox file.
fn header_line(line: &[u8]) -> bool {
    let name = line
        .iter()
        .take_while(|b| b.is_ascii_graphic() && **b != b':')
        .count();
    line.starts_with(b"From ") || line.get(name) == Some(&b':') || matches!(line.first(), Some(b' ' | b'\t'))
}

/// What ends the part that is being read, besides the end of the message.
enum End {
    Boundary(Vec<u8>),
    BlankLine,
    /// Nothing: a message inside a message.
    Never,
}

impl End {
    fn at(&self, line: &[u8]) -> bool {
        match self {
            Self::Boundary(b) => boundary_line(line, b).is_some(),
            Self::BlankLine => matches!(line.first(), Some(b'\r' | b'\n')),
            Self::Never => false,
        }
    }
}

struct Feed<'a> {
    /// The lines still to read, the next one last.
    lines: Vec<&'a [u8]>,
    /// Of the parts around the current one.
    ends: Vec<End>,
    parts: Vec<Part>,
    /// The part whose text the newest boundary cuts.
    last: usize,
}

impl<'a> Feed<'a> {
    /// None at the end of the message or of a part around.
    fn line(&mut self) -> Option<&'a [u8]> {
        let line = *self.lines.last()?;
        if self.ends.iter().any(|e| e.at(line)) {
            return None;
        }
        self.lines.pop()
    }

    fn rest(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(line) = self.line() {
            out.extend_from_slice(line);
        }
        out
    }

    fn part(&mut self, parent: Option<usize>) -> Parsed<()> {
        let in_digest = match parent {
            Some(p) => self.parts[p].content_type()? == "multipart/digest",
            None => false,
        };
        let me = self.parts.len();
        self.parts.push(Part {
            headers: Vec::new(),
            body: Body::Raw(Vec::new()),
            in_digest,
            content_type: OnceCell::new(),
        });
        if let Some(Body::Parts(kids)) = parent.map(|p| &mut self.parts[p].body) {
            kids.push(me);
        }
        self.last = me;
        let mut head = Vec::new();
        while let Some(line) = self.line() {
            if header_line(line) {
                head.push(line);
                continue;
            }
            if !matches!(line, b"\n" | b"\r" | b"\r\n") {
                self.lines.push(line); // no empty line before the text
            }
            break;
        }
        self.parts[me].headers = self.headers(&head);
        self.body(me)
    }

    fn inner(&mut self, parent: usize, end: End) -> Parsed<()> {
        self.ends.push(end);
        let done = self.part(Some(parent));
        self.ends.pop();
        done
    }

    fn headers(&mut self, head: &[&'a [u8]]) -> Vec<(String, String)> {
        let mut out: Vec<(String, Vec<u8>)> = Vec::new();
        let mut open = false;
        for (i, line) in head.iter().enumerate() {
            if matches!(line.first(), Some(b' ' | b'\t')) {
                if let Some((_, value)) = out.last_mut().filter(|_| open) {
                    value.extend_from_slice(line);
                }
                continue;
            }
            open = false;
            if line.starts_with(b"From ") {
                if i > 0 && i == head.len() - 1 {
                    self.lines.push(line); // rather the first line of the text
                }
                continue;
            }
            let colon = line.iter().position(|b| *b == b':').unwrap_or(0);
            if colon > 0 {
                out.push((charset::escape_all(&line[..colon]), line[colon + 1..].to_vec()));
                open = true;
            }
        }
        out.into_iter()
            .map(|(name, value)| {
                let start = value
                    .iter()
                    .position(|b| !b" \t\r\n".contains(b))
                    .unwrap_or(value.len());
                let value = value[start..]
                    .iter()
                    .copied()
                    .filter(|b| !matches!(b, b'\r' | b'\n'));
                (name, charset::escape_all(&value.collect::<Vec<_>>()))
            })
            .collect()
    }

    fn body(&mut self, me: usize) -> Parsed<()> {
        let kind = self.parts[me].content_type()?.to_owned();
        let main = kind.split('/').next().unwrap_or("");
        if !matches!(main, "message" | "multipart") {
            self.parts[me].body = Body::Raw(self.rest());
            return Ok(());
        }
        if self.ends.len() == MAX_DEPTH || self.parts.len() > MAX_DEPTH * 100 {
            return Err(Stop::Fatal("too many parts"));
        }
        if main == "message" {
            self.parts[me].body = Body::Parts(Vec::new());
            if kind != "message/delivery-status" {
                return self.inner(me, End::Never);
            }
            // blocks of headers with blank lines between them
            loop {
                self.inner(me, End::BlankLine)?;
                self.line();
                match self.line() {
                    Some(next) => self.lines.push(next),
                    None => return Ok(()),
                }
            }
        }
        let Some(boundary) = self.parts[me].boundary()? else {
            self.parts[me].body = Body::Raw(self.rest());
            return Ok(());
        };
        // Python compares characters: a boundary with other bytes than ASCII matches no line
        let boundary = if boundary.is_ascii() {
            boundary.into_bytes()
        } else {
            b"\n".to_vec()
        };
        let mut before = Vec::new();
        let first = loop {
            match self.line() {
                None => break None,
                Some(line) => match boundary_line(line, &boundary) {
                    Some(end) => break Some(end),
                    None => before.extend_from_slice(line),
                },
            }
        };
        if first != Some(false) {
            self.parts[me].body = Body::Raw(before);
            if first.is_some() {
                self.rest();
            }
            return Ok(());
        }
        self.parts[me].body = Body::Parts(Vec::new());
        loop {
            // several boundaries in a row are one, also the closing one when it follows at once
            while self
                .lines
                .last()
                .is_some_and(|l| boundary_line(l, &boundary).is_some())
                && self.line().is_some()
            {}
            self.inner(me, End::Boundary(boundary.clone()))?;
            if self.parts[self.last].main_type()? != "multipart"
                && let Body::Raw(text) = &mut self.parts[self.last].body
            {
                text.truncate(without_end(text).len()); // the last line break belongs to the boundary
            }
            self.last = me;
            // the part ended at one of our boundaries, at one further out, or at the end
            match self.line().and_then(|l| boundary_line(l, &boundary)) {
                Some(false) => {}
                Some(true) => {
                    self.rest();
                    return Ok(());
                }
                None => return Ok(()),
            }
        }
    }
}

// --- parameters, the older way ------------------------------------------------------------------------------------

/// `email.utils.unquote`
fn unquote(s: &str) -> String {
    let inside = |a: char, b: char| s.strip_prefix(a).and_then(|r| r.strip_suffix(b));
    if let Some(inner) = inside('"', '"') {
        return inner.replace("\\\\", "\\").replace("\\\"", "\"");
    }
    inside('<', '>').unwrap_or(s).to_owned()
}

fn quote(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// `text.encode('raw-unicode-escape')`
fn raw_unicode(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for c in text.chars() {
        match u32::from(c) {
            n @ 0..=0xff => out.extend(u8::try_from(n)),
            n @ 0x100..=0xffff => out.extend(format!("\\u{n:04x}").into_bytes()),
            n => out.extend(format!("\\U{n:08x}").into_bytes()),
        }
    }
    out
}

/// `email.utils.collapse_rfc2231_value`
fn collapse(p: Param) -> String {
    match p {
        Param::Plain(v) => unquote(&v),
        Param::Encoded { charset: set, text } => {
            let set = charset::lookup(set.as_deref().unwrap_or("us-ascii"));
            let decoded = set.and_then(|s: Charset| s.decode(&raw_unicode(&text), Errors::Replace));
            decoded.unwrap_or_else(|| unquote(&text))
        }
    }
}

/// `message._parseparam`: splits at the `;` outside quotes, in Python's own peculiar way (an index of -1 included).
fn split_params(value: &str) -> Vec<String> {
    let s = format!(";{value}");
    let len = s.len();
    let find = |c: char, from: usize, to: usize| s.get(from..to).and_then(|t| t.find(c)).map(|i| from + i);
    let count = |what: &str, from: Option<usize>, to: usize| {
        // a start of -1 is the last character
        let from = from.unwrap_or(len - s.chars().next_back().map_or(0, char::len_utf8));
        s.get(from..to).map_or(0, |t| t.matches(what).count())
    };
    let mut out = Vec::new();
    let mut start = 0;
    while find(';', start, len) == Some(start) {
        start += 1;
        let mut end = find(';', start, len);
        let mut ind = Some(start);
        let mut quotes = 0;
        while let Some(e) = end {
            quotes += count("\"", ind, e) - count("\\\"", ind, e).min(count("\"", ind, e));
            if quotes % 2 == 0 {
                break;
            }
            end = ind;
            ind = find(';', e + 1, len);
        }
        let end = end.unwrap_or(len);
        let part = match find('=', start, end) {
            None => s[start..end].to_owned(),
            Some(i) => format!(
                "{}={}",
                s[start..i].trim_end_matches(is_space).to_lowercase(),
                s[i + 1..end].trim_start_matches(is_space)
            ),
        };
        out.push(strip(&part).to_owned());
        start = end;
    }
    out
}

/// `name*2*` as (name, number).
fn continuation(name: &str) -> Option<(&str, Option<u64>)> {
    let (base, rest) = name.split_once('*')?;
    if base.is_empty() || !base.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    if rest.is_empty() {
        return Some((base, None));
    }
    let digits = rest.strip_suffix('*').unwrap_or(rest);
    let number = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    number.then(|| (base, Some(digits.parse().unwrap_or(u64::MAX))))
}

/// `_get_params_preserve`: the parameters of a decoded header value, still in quotes.
fn params(value: &str) -> Vec<(String, Param)> {
    let mut pairs = split_params(value).into_iter().map(|p| match p.split_once('=') {
        Some((n, v)) => (strip(n).to_owned(), strip(v).to_owned()),
        None => (strip(&p).to_owned(), String::new()),
    });
    let mut out: Vec<(String, Param)> = pairs
        .next()
        .map(|(n, v)| (n, Param::Plain(v)))
        .into_iter()
        .collect();
    // number, text, and whether it is percent-encoded
    type Piece = (Option<u64>, String, bool);
    let mut pieces: Vec<(String, Vec<Piece>)> = Vec::new();
    for (name, value) in pairs {
        let value = unquote(&value);
        let Some((base, number)) = continuation(&name) else {
            out.push((name, Param::Plain(format!("\"{}\"", quote(&value)))));
            continue;
        };
        let piece = (number, value, name.ends_with('*'));
        match pieces.iter_mut().find(|(n, _)| n == base) {
            Some((_, list)) => list.push(piece),
            None => pieces.push((base.to_owned(), vec![piece])),
        }
    }
    for (name, mut list) in pieces {
        list.sort();
        let encoded = list.iter().any(|(_, _, e)| *e);
        let joined: String = list
            .into_iter()
            .map(|(_, s, e)| if e { header::percent_decode_latin1(&s) } else { s })
            .collect();
        let value = quote(&joined);
        let mut split = value.splitn(3, '\'');
        let param = match (encoded, split.next(), split.next(), split.next()) {
            (false, ..) => Param::Plain(format!("\"{value}\"")),
            (true, Some(set), Some(_), Some(text)) => Param::Encoded {
                charset: Some(set.to_owned()),
                text: format!("\"{text}\""),
            },
            _ => Param::Encoded {
                charset: None,
                text: format!("\"{value}\""),
            },
        };
        out.push((name, param));
    }
    out
}

// --- transfer encodings -------------------------------------------------------------------------------------------

/// `binascii.a2b_qp`
fn decode_quoted_printable(raw: &[u8]) -> Vec<u8> {
    let hex = |b: Option<&u8>| char::from(*b?).to_digit(16);
    let mut out = Vec::with_capacity(raw.len());
    let mut at = 0;
    while let Some(&b) = raw.get(at) {
        at += 1;
        if b != b'=' {
            out.push(b);
            continue;
        }
        match raw.get(at) {
            None => break,
            Some(b'\r' | b'\n') => {
                let line = raw[at..].iter().position(|b| *b == b'\n');
                at = line.map_or(raw.len(), |n| at + n + 1);
            }
            Some(b'=') => {
                out.push(b'=');
                at += 1;
            }
            Some(_) => match (hex(raw.get(at)), hex(raw.get(at + 1))) {
                (Some(high), Some(low)) => {
                    out.extend(u8::try_from(high * 16 + low));
                    at += 2;
                }
                _ => out.push(b'='),
            },
        }
    }
    out
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn sextet(b: u8) -> Option<u8> {
    Some(match b {
        b'A'..=b'Z' => b - b'A',
        b'a'..=b'z' => b - b'a' + 26,
        b'0'..=b'9' => b - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    })
}

/// `binascii.a2b_base64`: skips what is not base64 and stops at the padding. None when the end is not padded, unless
/// `padded` promises that padding.
fn loose_base64(raw: &[u8], padded: bool) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len() / 4 * 3);
    let (mut have, mut held, mut pads) = (0, 0u8, 0);
    for &b in raw.iter().chain(if padded { &b"=="[..] } else { b"" }) {
        if b == b'=' {
            if have >= 2 {
                pads += 1;
                if have + pads >= 4 {
                    return Some(out);
                }
            }
            continue;
        }
        let Some(v) = sextet(b) else { continue };
        pads = 0;
        match have {
            0 => {}
            1 => out.push(held << 2 | v >> 4),
            2 => out.push(held << 4 | v >> 2),
            _ => out.push(held << 6 | v),
        }
        held = v;
        have = (have + 1) % 4;
    }
    (have == 0).then_some(out)
}

/// `email._encoded_words.decode_b`: repairs missing padding; what is no base64 at all comes back as it is.
pub(crate) fn decode_base64(raw: &[u8]) -> Vec<u8> {
    let pads = raw.iter().rev().take_while(|b| **b == b'=').count();
    let data = &raw[..raw.len() - pads];
    let clean = data.iter().all(|b| sextet(*b).is_some());
    let strict = clean && (pads + (4 - raw.len() % 4) % 4 == (4 - data.len() % 4) % 4) && data.len() % 4 != 1;
    if strict {
        return loose_base64(data, true).unwrap_or_default();
    }
    loose_base64(raw, false)
        .or_else(|| loose_base64(raw, true))
        .unwrap_or_else(|| raw.to_vec())
}

pub(crate) fn encode_base64(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len().div_ceil(3) * 4);
    for chunk in raw.chunks(3) {
        let byte = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..4 {
            let at = usize::try_from(bits >> (18 - 6 * i) & 63).unwrap_or(0);
            out.push(if i <= chunk.len() {
                char::from(ALPHABET[at])
            } else {
                '='
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_goes_both_ways() {
        for text in ["", "a", "ab", "abc", "abcd", "код"] {
            assert_eq!(
                decode_base64(encode_base64(text.as_bytes()).as_bytes()),
                text.as_bytes()
            );
        }
        assert_eq!(decode_base64(b"YWI"), b"ab"); // padding is repaired
        assert_eq!(decode_base64(b"YW-I="), b"ab"); // junk is skipped
        assert_eq!(decode_base64(b"Y"), b"Y"); // hopeless
    }

    #[test]
    fn a_long_run_of_nested_parts_is_refused_not_followed() {
        let mut raw = Vec::new();
        for i in 0..5000 {
            raw.extend(format!("Content-Type: multipart/mixed; boundary=b{i}\n\n--b{i}\n").into_bytes());
        }
        assert!(Message::parse(&raw).is_err());
        assert!(Message::parse(&b"Content-Type: message/rfc822\n\n".repeat(5000)).is_err());
    }
}
