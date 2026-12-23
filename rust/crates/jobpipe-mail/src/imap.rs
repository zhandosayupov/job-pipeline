//! Gmail over IMAP with an app password (`adapters/inbox/gmail_imap.py`, ADR 0010). Reads with UID cursors, writes
//! drafts with APPEND.
//!
//! Never sends mail and never changes flags: messages are fetched with BODY.PEEK (they stay unread) and mailboxes are
//! opened with EXAMINE (read-only). Folder names come from the special-use flags (`\Sent`, `\Drafts`), because Gmail
//! translates the names ("[Gmail]/Отправленные").

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufReader, Read, Write};
use std::sync::LazyLock;

use jiff::civil::Date;
use jiff::{Timestamp, tz::Offset};
use jobpipe_core::pystr::{self, PyRegex, strip};
use serde::{Deserialize, Serialize};

use crate::net::{self, TlsStream, without_secrets};

pub const GMAIL_HOST: &str = "imap.gmail.com";
const PORT: u16 = 993;
/// Messages asked for in one command.
const CHUNK: usize = 25;
/// Gmail takes messages of up to 50 MB; the machine has 1 GB.
const MAX_MESSAGE: u64 = 100_000_000;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct ImapError(pub String);

type Result<T> = std::result::Result<T, ImapError>;

fn fail<T>(why: impl Into<String>) -> Result<T> {
    Err(ImapError(why.into()))
}

/// How far a folder has been read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cursor {
    /// Changes when the server numbers the folder anew.
    pub uidvalidity: u64,
    pub last_uid: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fetched {
    pub raw: Vec<u8>,
    /// Gmail's thread id
    pub thread: Option<String>,
}

pub trait Mailbox {
    /// Messages after the cursor (or since `since` on the first run and after UIDVALIDITY changed), oldest first, at
    /// most `limit`, and the new cursor. The cursor comes back as it was for a folder that does not exist.
    fn fetch_new(
        &mut self,
        folder: &str,
        cursor: Option<Cursor>,
        since: Date,
        limit: usize,
    ) -> Result<(Vec<Fetched>, Option<Cursor>)>;

    /// The newest INBOX messages since `since` whose subject contains any of the phrases.
    fn recent_by_subject(&mut self, phrases: &[&str], since: Date, limit: usize) -> Result<Vec<Vec<u8>>>;

    fn append_draft(&mut self, raw: &[u8]) -> Result<()>;
}

/// The names of "inbox", "sent", "drafts" and "all" from the lines of a LIST answer, as the server wrote them.
pub fn parse_list<L: AsRef<[u8]>>(lines: &[L]) -> BTreeMap<&'static str, String> {
    static LINE: LazyLock<PyRegex> = LazyLock::new(|| {
        PyRegex::new(r#"\A\(([^)]*)\)\s+(?:"[^"]*"|NIL)\s+(.+)\n?\z"#, false).expect("a fixed pattern")
    });
    let mut out = BTreeMap::from([("inbox", "INBOX".to_owned())]);
    for raw in lines {
        let ascii = raw
            .as_ref()
            .iter()
            .map(|b| if b.is_ascii() { char::from(*b) } else { '\u{fffd}' });
        let line: String = ascii.collect();
        let Some(groups) = LINE.captures_iter(&line).next() else {
            continue;
        };
        let group = |i: usize| groups.get(i).copied().flatten().map_or("", |(a, b)| &line[a..b]);
        let flags = group(1).to_lowercase();
        for (flag, key) in [("\\sent", "sent"), ("\\drafts", "drafts"), ("\\all", "all")] {
            if pystr::split(&flags).any(|f| f == flag) {
                out.insert(key, strip(group(2)).to_owned());
            }
        }
    }
    out
}

fn quote(name: &str) -> String {
    if name.starts_with('"') {
        name.to_owned()
    } else {
        format!("\"{name}\"")
    }
}

/// `repr(bytes)` of Python, which is what its errors show.
fn shown(text: &[u8]) -> String {
    let quote = if text.contains(&b'\'') && !text.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut out = format!("b{quote}");
    for &b in text {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'\'' if quote == '\'' => out.push_str("\\'"),
            b'\t' => out.push_str("\\t"),
            b' '..=b'~' => out.push(char::from(b)),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push(quote);
    out
}

/// An untagged answer: `* 1 FETCH (UID 5 BODY[] {3}` + literal, ..., and what follows the last literal.
struct Item {
    kind: String,
    /// The text before a literal, and the literal.
    literals: Vec<(Vec<u8>, Vec<u8>)>,
    /// The rest of the line.
    rest: Vec<u8>,
}

enum Line {
    /// The server waits for the literal.
    GoOn,
    Item(Item),
    Done(String, Vec<u8>),
}

/// A signed-in connection. Signs out when it is dropped.
pub struct GmailImap<S: Read + Write> {
    stream: BufReader<S>,
    tag: u32,
    broken: bool,
    folders: Option<BTreeMap<&'static str, String>>,
}

pub fn gmail_imap(user: &str, password: &str, host: &str) -> Result<GmailImap<TlsStream>> {
    let stream = net::connect(host, PORT).map_err(|e| ImapError(e.to_string()))?;
    GmailImap::login(stream, user, password)
}

/// The first word, and what follows the space after it.
fn word(line: &[u8]) -> (String, &[u8]) {
    let end = line.iter().position(|b| *b == b' ').unwrap_or(line.len());
    (
        String::from_utf8_lossy(&line[..end]).to_uppercase(),
        line.get(end + 1..).unwrap_or(&[]),
    )
}

/// The length of the literal announced at the end of a line: `{123}`.
fn literal_size(line: &[u8]) -> Option<u64> {
    let digits = line.strip_suffix(b"}")?;
    let open = digits.iter().rposition(|b| *b == b'{')?;
    std::str::from_utf8(&digits[open + 1..]).ok()?.parse().ok()
}

/// The digits after `name` in a line.
fn number_after<'a>(line: &'a [u8], name: &[u8]) -> Option<&'a str> {
    (0..line.len()).find_map(|at| {
        let rest = line[at..].strip_prefix(name)?;
        let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        std::str::from_utf8(&rest[..digits])
            .ok()
            .filter(|d| !d.is_empty())
    })
}

fn imap_date(d: Date) -> String {
    d.strftime("%d-%b-%Y").to_string()
}

impl<S: Read + Write> GmailImap<S> {
    /// Signs in on a fresh connection.
    pub fn login(stream: S, user: &str, password: &str) -> Result<Self> {
        let mut imap = Self {
            stream: BufReader::new(stream),
            tag: 0,
            broken: false,
            folders: None,
        };
        let greeting = net::read_line(&mut imap.stream).map_err(|e| imap.broke(e))?;
        if !greeting.starts_with(b"* OK") {
            imap.broken = true;
            return fail("the server does not greet");
        }
        let plain = |s: &str| s.bytes().all(|b| (b' '..=b'~').contains(&b));
        if !plain(password) || !plain(user) || user.contains([' ', '"', '\\', '(', ')', '{']) {
            return fail("login failed: the address or the password has characters IMAP does not take");
        }
        let quoted = password.replace('\\', "\\\\").replace('"', "\\\"");
        let line = format!("LOGIN {user} \"{quoted}\"");
        let hide = |text: &str| without_secrets(text, &[&quoted, password]);
        match imap.talk(line.as_bytes(), None) {
            Ok((status, text, _)) if status != "OK" => {
                fail(format!("login failed: {}", hide(pystr::head(&shown(&text), 120))))
            }
            Err(e) => fail(format!("login failed: {}", hide(pystr::head(&e.0, 120)))),
            Ok(_) => Ok(imap),
        }
    }

    fn broke(&mut self, e: std::io::Error) -> ImapError {
        self.broken = true;
        ImapError(e.to_string())
    }

    fn line(&mut self, tag: &str) -> Result<Line> {
        let mut line = net::read_line(&mut self.stream).map_err(|e| self.broke(e))?;
        if line.starts_with(b"+") {
            return Ok(Line::GoOn);
        }
        let (first, rest) = word(&line);
        if first == tag {
            let (status, text) = word(rest);
            return Ok(Line::Done(status, text.to_vec()));
        }
        if first != "*" {
            self.broken = true;
            return fail("the server does not speak IMAP");
        }
        let (mut kind, after) = word(rest);
        if kind.bytes().all(|b| b.is_ascii_digit()) {
            kind = word(after).0; // `* 12 FETCH (...)`
        }
        let mut literals = Vec::new();
        while let Some(size) = literal_size(&line) {
            if size > MAX_MESSAGE {
                self.broken = true;
                return fail(format!("a message of {size} bytes"));
            }
            let mut data = Vec::new();
            let read = self
                .stream
                .by_ref()
                .take(size)
                .read_to_end(&mut data)
                .map_err(|e| self.broke(e))?;
            if u64::try_from(read) != Ok(size) {
                self.broken = true;
                return fail("the connection broke inside a message");
            }
            literals.push((std::mem::take(&mut line), data));
            line = net::read_line(&mut self.stream).map_err(|e| self.broke(e))?;
        }
        if literals.is_empty() {
            line = word(word(&line).1).1.to_vec(); // without `* SEARCH`
        }
        Ok(Line::Item(Item {
            kind,
            literals,
            rest: line,
        }))
    }

    /// Sends a command, and a literal at its end. The status, its text, and the untagged answers.
    fn talk(&mut self, command: &[u8], literal: Option<&[u8]>) -> Result<(String, Vec<u8>, Vec<Item>)> {
        if self.broken {
            return fail("the connection is closed");
        }
        if command.iter().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
            return fail("a line break inside a command");
        }
        self.tag += 1;
        let tag = format!("J{}", self.tag);
        let size = literal.map(|l| format!(" {{{}}}", l.len())).unwrap_or_default();
        let line = [tag.as_bytes(), b" ", command, size.as_bytes(), b"\r\n"];
        net::send(&mut self.stream, &line).map_err(|e| self.broke(e))?;
        let mut waiting = literal;
        let mut items = Vec::new();
        loop {
            match self.line(&tag)? {
                Line::GoOn => {
                    if let Some(l) = waiting.take() {
                        net::send(&mut self.stream, &[l, b"\r\n"]).map_err(|e| self.broke(e))?;
                    }
                }
                Line::Item(i) if i.kind == "BYE" => {
                    self.broken = true;
                    return fail(String::from_utf8_lossy(&i.rest));
                }
                Line::Item(i) => items.push(i),
                Line::Done(status, text) => return Ok((status, text, items)),
            }
        }
    }

    fn ok(&mut self, what: &str, command: &str, literal: Option<&[u8]>) -> Result<Vec<Item>> {
        let (status, text, items) = self.talk(command.as_bytes(), literal)?;
        if status != "OK" {
            let text = format!("[{}]", shown(&text));
            return fail(format!("{what}: {status} {}", pystr::head(&text, 120)));
        }
        Ok(items)
    }

    pub fn folders(&mut self) -> Result<&BTreeMap<&'static str, String>> {
        if self.folders.is_none() {
            let items = self.ok("LIST", "LIST \"\" *", None)?;
            let lines = items
                .into_iter()
                .filter(|i| i.kind == "LIST" && i.literals.is_empty());
            self.folders = Some(parse_list(&lines.map(|i| i.rest).collect::<Vec<_>>()));
        }
        Ok(self.folders.get_or_insert_default())
    }

    fn folder(&mut self, key: &str) -> Result<Option<String>> {
        Ok(self.folders()?.get(key).map(|name| quote(name)))
    }

    /// Opens a folder for reading only. Its UIDVALIDITY.
    fn examine(&mut self, key: &str, name: &str) -> Result<u64> {
        let items = self.ok(&format!("SELECT {key}"), &format!("EXAMINE {name}"), None)?;
        let validity = items.iter().find_map(|i| number_after(&i.rest, b"[UIDVALIDITY "));
        validity.map_or(Ok(0), |v| {
            v.parse().or_else(|_| fail("SELECT: a wrong UIDVALIDITY"))
        })
    }

    fn search(&mut self, criteria: &str, literal: Option<&[u8]>) -> Result<Vec<u64>> {
        let items = self.ok("SEARCH", &format!("UID SEARCH {criteria}"), literal)?;
        let found = items
            .iter()
            .find(|i| i.kind == "SEARCH")
            .map_or(&[][..], |i| &i.rest);
        let uids = String::from_utf8_lossy(found);
        let uids = pystr::split(&uids).map(|u| u.parse().or_else(|_| fail(format!("SEARCH: {u:?}"))));
        uids.collect()
    }

    /// (the text before it, message) for every message in the answer.
    fn fetch(&mut self, uids: &str, what: &str) -> Result<impl Iterator<Item = (Vec<u8>, Vec<u8>)> + use<S>> {
        let items = self.ok("FETCH", &format!("UID FETCH {uids} {what}"), None)?;
        Ok(items
            .into_iter()
            .filter(|i| i.kind == "FETCH")
            .flat_map(|i| i.literals))
    }
}

impl<S: Read + Write> Mailbox for GmailImap<S> {
    fn fetch_new(
        &mut self,
        folder: &str,
        cursor: Option<Cursor>,
        since: Date,
        limit: usize,
    ) -> Result<(Vec<Fetched>, Option<Cursor>)> {
        let Some(name) = self.folder(folder)? else {
            return Ok((Vec::new(), cursor));
        };
        let uidvalidity = self.examine(folder, &name)?;
        let last = cursor
            .filter(|c| c.uidvalidity == uidvalidity)
            .map(|c| c.last_uid);
        let criteria = match last {
            Some(last) => format!("UID {}:*", last + 1),
            None => format!("SINCE {}", imap_date(since)),
        };
        let last = last.unwrap_or(0);
        let mut uids = self.search(&criteria, None)?;
        uids.retain(|u| *u > last); // `n:*` always gives the newest message, also an old one
        uids.sort_unstable();
        uids.truncate(limit);
        let mut out = Vec::new();
        let mut last_uid = last;
        for chunk in uids.chunks(CHUNK) {
            let list: Vec<String> = chunk.iter().map(u64::to_string).collect();
            for (head, raw) in self.fetch(&list.join(","), "(UID X-GM-THRID BODY.PEEK[])")? {
                let Some(uid) = number_after(&head, b"UID ").and_then(|u| u.parse().ok()) else {
                    continue;
                };
                let thread = number_after(&head, b"X-GM-THRID ").map(str::to_owned);
                out.push(Fetched { raw, thread });
                last_uid = last_uid.max(uid);
            }
        }
        if uids.is_empty() && last == 0 {
            // the first run with nothing in the window: start from the newest message so far
            last_uid = self.search("ALL", None)?.into_iter().max().unwrap_or(0);
        }
        Ok((
            out,
            Some(Cursor {
                uidvalidity,
                last_uid,
            }),
        ))
    }

    fn recent_by_subject(&mut self, phrases: &[&str], since: Date, limit: usize) -> Result<Vec<Vec<u8>>> {
        let name = self.folder("inbox")?.unwrap_or_else(|| "\"INBOX\"".into());
        self.examine("inbox", &name)?;
        let since = imap_date(since);
        let mut uids = BTreeSet::new();
        for (i, phrase) in phrases.iter().enumerate() {
            if phrases[..i].contains(phrase) {
                continue;
            }
            uids.extend(if phrase.is_ascii() {
                self.search(&format!("SINCE {since} SUBJECT \"{phrase}\""), None)?
            } else {
                let criteria = format!("CHARSET UTF-8 SINCE {since} SUBJECT");
                self.search(&criteria, Some(phrase.as_bytes()))?
            });
        }
        let mut out = Vec::new();
        for uid in uids.iter().rev().take(limit) {
            out.extend(self.fetch(&uid.to_string(), "(BODY.PEEK[])")?.map(|(_, raw)| raw));
        }
        Ok(out)
    }

    fn append_draft(&mut self, raw: &[u8]) -> Result<()> {
        let Some(name) = self.folder("drafts")? else {
            return fail("no \\Drafts folder (is IMAP enabled for this Gmail account?)");
        };
        let mut lines = Vec::with_capacity(raw.len());
        for (i, &b) in raw.iter().enumerate() {
            match b {
                b'\n' if i > 0 && raw[i - 1] == b'\r' => {}
                b'\r' | b'\n' => lines.extend_from_slice(b"\r\n"),
                b => lines.push(b),
            }
        }
        let now = Offset::UTC
            .to_datetime(Timestamp::now())
            .strftime("%d-%b-%Y %H:%M:%S");
        self.ok(
            "APPEND",
            &format!("APPEND {name} (\\Draft) \"{now} +0000\""),
            Some(&lines),
        )?;
        Ok(())
    }
}

impl<S: Read + Write> Drop for GmailImap<S> {
    fn drop(&mut self) {
        if !self.broken {
            let _ = self.talk(b"LOGOUT", None);
        }
    }
}
