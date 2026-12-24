//! E-mail parsing and reply drafts (`adapters/inbox/mail.py`). Pure: bytes in, [`InMessage`] or bytes out.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::LazyLock;

use jiff::Timestamp;
use jobpipe_collect::html::{self, Attrs, html_to_text};
use jobpipe_core::pystr::{self, PyRegex, is_space, squeeze, strip};
use sha1::{Digest, Sha1};

use crate::charset::{self, Charset, Errors};
use crate::header::{self, Stop};
use crate::message::InMessage;
use crate::mime::{self, Message, Param, Part};
use crate::rfc822;

/// Characters of text kept by default.
pub const BODY_CHARS: usize = 6000;
/// Characters kept of one calendar invitation.
const INVITE_CHARS: usize = 20_000;

/// Python's `email` raises on such a message (or header), and the inbox counts it as an error and goes on.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error("cannot read or write this e-mail: {0}")]
pub struct BadMail(pub &'static str);

impl From<Stop> for BadMail {
    fn from(s: Stop) -> Self {
        match s {
            Stop::Parse => Self("a broken header"),
            Stop::Fatal(why) => Self(why),
        }
    }
}

fn rx(pattern: &str, ignore_case: bool) -> PyRegex {
    PyRegex::new(pattern, ignore_case).expect("a fixed pattern")
}

/// Where the quoted history of a reply starts: "On Mon, ... wrote:", "-----Original Message-----", or a Russian
/// Gmail/Outlook header ("пн, 1 дек. 2026 г. в 10:00, Имя <a@b>:"); everything after it is dropped.
static QUOTE_START: LazyLock<PyRegex> = LazyLock::new(|| {
    let end = r"[^\S\n]*(?:\n|\z)"; // Python's `\s*$`; only the start of the match is used
    rx(
        &format!(
            r"(?m:^)\s*(?:On .{{5,200}}wrote:{end}|-{{2,}}\s*Original Message\s*-{{2,}}|-{{2,}}\s*Forwarded message\s*-{{2,}}|From: .|.{{0,80}}\d{{4}}\s*г\.\s*в\s*\d{{1,2}}:\d{{2}}.{{0,200}}:{end}|\S+,\s+\d{{1,2}}\s+\S+\s+\d{{4}}.{{0,20}}\d{{1,2}}:\d{{2}}.{{0,120}}:{end})"
        ),
        true,
    )
});
static BLANK_LINES: LazyLock<PyRegex> = LazyLock::new(|| rx(r"\n{3,}", false));
static URL_QUERY: LazyLock<PyRegex> = LazyLock::new(|| rx(r"(https?://[^\s?#]+)[?#][^\s]*", false));
static IDS: LazyLock<PyRegex> = LazyLock::new(|| rx(r"<[^<>\s]+>", false));
static CODE_WORD: LazyLock<PyRegex> = LazyLock::new(|| rx(r"\b(?:code|код)\b", true));
/// One token ("X7k29QpA"), or a code written in groups ("5652 9053", "5652-9053"): every group must hold a digit, so
/// words around the code ("is 5652 9053") are not read as one code.
static CODE_TOKEN: LazyLock<PyRegex> = LazyLock::new(|| {
    rx(
        r"\b[A-Za-z0-9]{6,10}\b|\b(?=[A-Za-z0-9]*\d)[A-Za-z0-9]{2,5}(?:[ -](?=[A-Za-z0-9]*\d)[A-Za-z0-9]{2,5}){1,2}\b",
        false,
    )
});
static REPLY_SUBJECT: LazyLock<PyRegex> = LazyLock::new(|| rx(r"\A\s*(?:re|ответ)\s*:", true));

#[derive(Default)]
struct Links {
    out: Vec<(String, String)>,
    /// The address and the text so far of the link that is open.
    open: Option<(String, String)>,
}

impl html::Handler for Links {
    const ATTRS: bool = true;

    fn start(&mut self, tag: &str, attrs: &Attrs) {
        if tag == "a" {
            self.open = attrs.get("href").map(|h| (h.to_owned(), String::new()));
        }
    }

    fn end(&mut self, tag: &str) {
        if tag == "a"
            && let Some((href, text)) = self.open.take()
        {
            self.out.push((href, squeeze(&text)));
        }
    }

    fn data(&mut self, raw: &str, decode: bool) {
        if let Some((_, text)) = &mut self.open {
            if decode {
                text.push_str(&html::unescape(raw));
            } else {
                text.push_str(raw);
            }
        }
    }
}

/// (href, text) of every link.
pub fn links_of(html: &str) -> Vec<(String, String)> {
    let mut links = Links::default();
    html::parse(html, &mut links);
    links.out
}

/// The new part of a reply: without `>` lines and without everything from the quoted-history header on.
pub fn strip_quoted(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let own = text
        .split('\n')
        .filter(|l| !l.trim_start_matches(is_space).starts_with('>'));
    let mut body = own.collect::<Vec<_>>().join("\n");
    if let Some((start @ 1.., _)) = QUOTE_START.find(&body) {
        body.truncate(start);
    }
    strip(&BLANK_LINES.replace(&body, "\n\n")).to_owned()
}

/// Drops the query of every URL: tracking parameters can be 1 KB per link, and a LinkedIn alert lost most of its jobs
/// to the stored-body limit because of them.
pub fn strip_tracking(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    for groups in URL_QUERY.captures_iter(text) {
        let (Some(Some((_, end))), Some(Some((_, kept)))) = (groups.first(), groups.get(1)) else {
            continue;
        };
        out.push_str(&text[from..*kept]);
        from = *end;
    }
    out + &text[from..]
}

fn ids(value: Option<String>) -> Vec<String> {
    let value = value.unwrap_or_default();
    IDS.find_iter(&value)
        .map(|(a, b)| value[a..b].to_owned())
        .collect()
}

/// The set of this name, or an error for a name Python refuses to look at.
fn find_charset(name: &str) -> Result<Option<Charset>, BadMail> {
    if name.contains('\0') {
        return Err(BadMail("a zero byte in a charset name"));
    }
    Ok(charset::lookup(name))
}

/// `part.get_content()` of a text part. An unknown charset is read as UTF-8.
fn content(part: &Part) -> Result<String, BadMail> {
    let raw = part.payload()?.ok_or(BadMail("a text part made of parts"))?;
    let set = match part.param("charset", "content-type")? {
        None => Some(Charset::Ascii),
        Some(Param::Plain(name)) => find_charset(&name)?,
        Some(Param::Encoded { .. }) => return Err(BadMail("a charset written the RFC 2231 way")),
    };
    let set = set.unwrap_or(Charset::Utf8(false));
    Ok(set.decode(&raw, Errors::Replace).unwrap_or_default())
}

fn invite(part: &Part) -> Result<Option<String>, BadMail> {
    let raw = part.payload()?.unwrap_or_default();
    let name = part
        .charset()?
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "utf-8".into());
    let set = find_charset(&name)?;
    if raw.is_empty() {
        return Ok(Some(String::new()));
    }
    let text = set.and_then(|s| s.decode(&raw, Errors::Replace));
    Ok(text.map(|t| pystr::head(&t, INVITE_CHARS).to_owned()))
}

/// `now` stands in for a date that is missing or wrong.
pub fn parse_email(
    raw: &[u8],
    thread_key: Option<&str>,
    body_chars: usize,
    now: Timestamp,
) -> Result<InMessage, BadMail> {
    let msg = Message::parse(raw)?;
    let root = msg.root();
    let (from_name, from_addr) = rfc822::parse_address(&root.header("from")?.unwrap_or_default());
    let part_text = |kind| msg.text_body(kind)?.map_or(Ok(String::new()), content);
    let html = part_text("html")?;
    let mut text = part_text("plain")?;
    if strip(&text).is_empty() && !html.is_empty() {
        text = html_to_text(&html, false);
    }
    let lower = |name| Ok::<_, Stop>(root.header(name)?.map(|v| v.to_lowercase()));
    let auto = lower("auto-submitted")?.is_some_and(|v| v != "no")
        || matches!(lower("precedence")?.as_deref(), Some("bulk" | "list" | "junk"))
        || root.header("list-id")?.is_some_and(|v| !v.is_empty());
    let mut invites = Vec::new();
    for part in msg.walk() {
        let named = || {
            Ok::<_, Stop>(
                part.filename()?
                    .is_some_and(|f| f.to_lowercase().ends_with(".ics")),
            )
        };
        if part.content_type()? == "text/calendar" || named()? {
            invites.extend(invite(part)?);
        }
    }
    let ext_id = ids(root.header("message-id")?).into_iter().next();
    let sent = match root.header("date")? {
        Some(d) => rfc822::date(&d).map_err(|_| BadMail("a date out of range"))?,
        None => None,
    };
    let mut receivers = root.all_headers("to")?;
    receivers.extend(root.all_headers("cc")?);
    let receivers = rfc822::addresses(&receivers)
        .into_iter()
        .map(|(_, a)| a.to_lowercase());
    Ok(InMessage {
        channel: "gmail".into(),
        ext_id: ext_id.unwrap_or_else(|| no_id(raw)),
        ts: rfc822::iso(sent.unwrap_or_else(|| rfc822::utc(now))),
        from_addr: from_addr.to_lowercase(),
        from_name,
        to: receivers.filter(|a| !a.is_empty()).collect(),
        subject: squeeze(&root.header("subject")?.unwrap_or_default()),
        text: pystr::head(&strip_tracking(&strip_quoted(&text)), body_chars).to_owned(),
        links: links_of(&html),
        in_reply_to: ids(root.header("in-reply-to")?).into_iter().next(),
        references: ids(root.header("references")?),
        thread_key: thread_key.map(str::to_owned),
        outgoing: false,
        invites,
        auto,
    })
}

/// A stand-in for a missing Message-ID. Python takes `hash(raw)`, which differs from process to process; this one
/// stays the same, so the message is not stored twice.
fn no_id(raw: &[u8]) -> String {
    let digest: String = Sha1::digest(raw)
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("<no-id-{digest}@jobpipe>")
}

/// (code, subject, ISO date) of an e-mailed application security code, or None: the first code within 300 characters
/// after the word "code" in the text. A code is 6-10 letters and digits, written as one token or in groups of 2-5
/// characters; every group holds a digit ("valid for 24 hours" is not a code). Separators are dropped:
/// "5652 9053" -> "56529053".
pub fn security_code(raw: &[u8], now: Timestamp) -> Result<Option<(String, String, String)>, BadMail> {
    let m = parse_email(raw, None, 4000, now)?;
    for (_, end) in CODE_WORD.find_iter(&m.text) {
        let near = &m.text[end..pystr::forward(&m.text, end, 300)];
        for (a, b) in CODE_TOKEN.find_iter(near) {
            let groups = || near[a..b].split([' ', '-']);
            if groups().all(|g| g.bytes().any(|c| c.is_ascii_digit())) {
                return Ok(Some((groups().collect(), m.subject, m.ts)));
            }
        }
    }
    Ok(None)
}

// --- writing ------------------------------------------------------------------------------------------------------

/// What makes a new message unique.
#[derive(Debug, Clone)]
pub struct Stamp {
    pub now: Timestamp,
    /// The part of the Message-ID before the `@`.
    pub id: String,
    /// Separates the parts of a message with an attachment.
    pub boundary: String,
}

impl Stamp {
    pub fn new(now: Timestamp) -> Self {
        // std seeds every RandomState from the system's random source
        let random = || RandomState::new().build_hasher().finish();
        Self {
            now,
            id: format!(
                "{}.{}.{}",
                now.as_millisecond() / 10,
                std::process::id(),
                random()
            ),
            boundary: format!("==============={:019}==", random() >> 1),
        }
    }
}

/// `Name: value` as it goes on the wire, with the line folded.
pub(crate) fn header_line(name: &str, value: &str) -> Result<String, BadMail> {
    if pystr::splitlines(value).len() > 1 {
        return Err(BadMail("a line break in a header"));
    }
    let tree = match name {
        "From" | "To" => {
            let tree = header::address_list(value)?;
            header::address_text(&tree)?; // Python builds the addresses at once and may refuse them
            tree
        }
        "Message-ID" => header::message_id(value)?,
        "Content-Type" => header::parameterized(value, true)?.0,
        "Content-Disposition" => header::parameterized(value, false)?.0,
        _ => header::unstructured(value),
    };
    Ok(header::fold(name, tree)?)
}

/// `Name <address>` as Python puts it together, without quoting.
pub(crate) fn sender(name: &str, addr: &str) -> String {
    if name.is_empty() {
        addr.to_owned()
    } else {
        format!("{name} <{addr}>")
    }
}

pub(crate) fn message_id(stamp: &Stamp, from_addr: &str) -> String {
    let domain = from_addr
        .rsplit('@')
        .next()
        .filter(|d| !d.is_empty())
        .unwrap_or("jobpipe.local");
    format!("<{}@{domain}>", stamp.id)
}

/// The transfer encoding and the encoded text (`contentmanager._encode_text`), lines ending with `\n`.
pub(crate) fn encode_text(text: &str) -> (&'static str, String) {
    const WIDTH: usize = 78;
    let normal = text.replace("\r\n", "\n").replace('\r', "\n");
    let normal = normal.strip_suffix('\n').unwrap_or(&normal);
    let lines: Vec<&str> = normal.split('\n').collect();
    let whole = format!("{normal}\n");
    if lines.iter().all(|l| l.len() <= WIDTH) {
        return (if whole.is_ascii() { "7bit" } else { "8bit" }, whole);
    }
    // whichever is shorter for the first ten lines
    let start = lines[..lines.len().min(10)].join("\n") + "\n";
    if quoted_printable(&start, WIDTH).len() > start.len().div_ceil(3) * 4 + 1 {
        return ("base64", base64_lines(whole.as_bytes()));
    }
    ("quoted-printable", quoted_printable(&whole, WIDTH))
}

/// 57 bytes a line.
pub(crate) fn base64_lines(raw: &[u8]) -> String {
    raw.chunks(57).map(|c| mime::encode_base64(c) + "\n").collect()
}

/// `quoprimime.body_encode`
fn quoted_printable(text: &str, width: usize) -> String {
    let mut out = Vec::new();
    for line in text.strip_suffix('\n').unwrap_or(text).split('\n') {
        let mut coded = String::with_capacity(line.len());
        for b in line.bytes() {
            match b {
                b'\t' | b' '..=b'<' | b'>'..=b'~' => coded.push(char::from(b)),
                _ => coded.push_str(&format!("={b:02X}")),
            }
        }
        let mut rest = coded.as_str();
        while rest.len() > width {
            let b = rest.as_bytes();
            // never inside an escape
            let cut = match (b[width - 3], b[width - 2]) {
                (b'=', _) => width - 3,
                (_, b'=') => width - 2,
                _ => width - 1,
            };
            out.push(format!("{}=", &rest[..cut]));
            rest = &rest[cut..];
        }
        match rest.strip_suffix([' ', '\t']) {
            // white space at the end of a line gets lost on the way
            Some(head) => {
                let last = &rest[head.len()..];
                let code = if last == " " { "=20" } else { "=09" };
                match (width + 1).saturating_sub(rest.len()) {
                    3.. => out.push(format!("{head}{code}")),
                    2 => out.extend([format!("{head}{last}="), String::new()]),
                    _ => out.extend([format!("{head}="), code.to_owned()]),
                }
            }
            None => out.push(rest.to_owned()),
        }
    }
    out.join("\n") + "\n"
}

/// A reply as a draft (RFC 5322 bytes for IMAP APPEND). Threaded with In-Reply-To and References, so Gmail files it in
/// the same conversation.
pub struct Reply<'a> {
    pub from_name: &'a str,
    pub from_addr: &'a str,
    pub to_addr: &'a str,
    pub subject: &'a str,
    pub body: &'a str,
    pub in_reply_to: Option<&'a str>,
    pub references: &'a [String],
}

pub fn build_reply(r: &Reply, stamp: &Stamp) -> Result<Vec<u8>, BadMail> {
    let subject = if REPLY_SUBJECT.is_match(r.subject) {
        r.subject.to_owned()
    } else {
        format!("Re: {}", r.subject)
    };
    let mut out = header_line("From", &sender(r.from_name, r.from_addr))?;
    out += &header_line("To", r.to_addr)?;
    out += &header_line("Subject", &subject)?;
    out += &header_line("Date", &rfc822::format_date(rfc822::utc(stamp.now), "+0000"))?;
    out += &header_line("Message-ID", &message_id(stamp, r.from_addr))?;
    if let Some(parent) = r.in_reply_to.filter(|p| !p.is_empty()) {
        out += &header_line("In-Reply-To", parent)?;
        let before = r.references.iter().map(String::as_str).filter(|id| *id != parent);
        out += &header_line(
            "References",
            &before.chain([parent]).collect::<Vec<_>>().join(" "),
        )?;
    }
    let (encoding, body) = encode_text(r.body);
    out += &header_line("Content-Type", "text/plain; charset=\"utf-8\"")?;
    out += &header_line("Content-Transfer-Encoding", encoding)?;
    out += "MIME-Version: 1.0\r\n\r\n";
    out += &body.replace('\n', "\r\n");
    Ok(out.into_bytes())
}
