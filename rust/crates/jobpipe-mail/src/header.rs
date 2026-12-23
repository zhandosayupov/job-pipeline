//! Header values as Python's `email` reads them (`email/_header_value_parser.py` of 3.12.16, `policy.default`). The
//! grammar is followed function by function, mistakes included: which address a broken `From` gives decides whether a
//! message is linked to an application, and both versions must link the same ones.
//! Defects are not kept: nothing here depends on them.

use std::rc::Rc;

use jobpipe_core::pystr::{is_space, split, squeeze};

use crate::charset::{self, Charset, Errors};

/// Comments and groups inside each other; Python gives up on its recursion limit.
const MAX_DEPTH: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Stop {
    /// `HeaderParseError`: another reading is tried.
    Parse,
    /// Any other Python exception: the whole message counts as unreadable.
    Fatal(&'static str),
}

pub(crate) type Parsed<T> = Result<T, Stop>;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    // terminals: `text` is set, `kids` is empty
    Space,
    /// White space between two encoded words: it does not exist.
    NoSpace,
    CommentText,
    /// `ptext`: the unquoted content of a quoted string or a domain literal.
    Quotable,
    /// `vtext`: text of an encoded word in an address.
    EncodedText,
    AttrText,
    Dot,
    Separator,
    Text,
    // lists
    List,
    Cfws,
    Comment,
    EncodedWord,
    Quoted,
    BareQuoted,
    DisplayName,
    LocalPart,
    ObsLocalPart,
    DotAtom,
    Domain,
    DomainLiteral,
    AddrSpec,
    AngleAddr,
    NameAddr,
    Mailbox,
    InvalidMailbox,
    MailboxList,
    GroupList,
    Group,
    /// A group with something after it. Python raises when it is asked for addresses.
    BrokenGroup,
    Address,
    MsgId,
    Attribute,
    Value,
    Param,
    MimeParams,
    Parameterized,
    Label,
}

use Kind::*;

#[derive(Debug, Clone)]
pub(crate) struct Node {
    pub kind: Kind,
    pub text: String,
    pub kids: Vec<Node>,
    param: Option<Rfc2231>,
}

/// RFC 2231: `name*number*=charset'lang'value`.
#[derive(Debug, Clone, Default)]
struct Rfc2231 {
    section: Option<u64>,
    extended: bool,
    charset: Option<String>,
}

impl Rfc2231 {
    fn number(&self) -> u64 {
        self.section.unwrap_or(0)
    }
}

pub(crate) fn quote_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl Node {
    fn list(kind: Kind) -> Self {
        Self {
            kind,
            text: String::new(),
            kids: Vec::new(),
            param: None,
        }
    }

    pub fn leaf(kind: Kind, text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::list(kind)
        }
    }

    pub fn with(kind: Kind, kids: Vec<Node>) -> Self {
        Self {
            kids,
            ..Self::list(kind)
        }
    }

    pub fn is_leaf(&self) -> bool {
        matches!(
            self.kind,
            Space | NoSpace | CommentText | Quotable | EncodedText | AttrText | Dot | Separator | Text
        )
    }

    fn is(&self, kind: Kind) -> bool {
        self.kind == kind
    }

    fn put_first(&mut self, leader: Option<Node>) {
        if let Some(l) = leader {
            self.kids.insert(0, l);
        }
    }

    /// `str(token)`.
    pub fn text(&self) -> Parsed<String> {
        Ok(match self.kind {
            NoSpace => String::new(),
            _ if self.is_leaf() => self.text.clone(),
            BareQuoted => quote_string(&self.join()?),
            Comment => {
                let mut out = String::from("(");
                for k in &self.kids {
                    let text = k.text()?;
                    out.push_str(&if k.is(Comment) { text } else { escape_parens(&text) });
                }
                out + ")"
            }
            MimeParams => {
                let shown = self
                    .params()?
                    .into_iter()
                    .map(|(name, value)| match value.as_str() {
                        "" => name,
                        v => format!("{name}={}", quote_string(v)),
                    });
                let shown = shown.collect::<Vec<_>>().join("; ");
                if shown.is_empty() {
                    shown
                } else {
                    format!(" {shown}")
                }
            }
            _ => self.join()?,
        })
    }

    fn join(&self) -> Parsed<String> {
        self.kids.iter().map(Self::text).collect()
    }

    /// `token.value`: comments and runs of white space are one space, quotes are gone.
    fn value(&self) -> Parsed<String> {
        match self.kind {
            Space | CommentText | Cfws | Comment => Ok(" ".into()),
            NoSpace => Ok(String::new()),
            _ if self.is_leaf() => Ok(self.text.clone()),
            BareQuoted => self.join(),
            _ => self.kids.iter().map(Self::value).collect(),
        }
    }

    /// Whether the token is a list that begins (or ends) with white space or a comment.
    fn edge_is_cfws(&self, edge: Option<&Node>) -> Parsed<bool> {
        if self.is_leaf() {
            return Ok(false);
        }
        Ok(edge.ok_or(Stop::Fatal("an empty token"))?.is(Cfws))
    }

    /// `DisplayName.display_name`: without the white space around it.
    fn display_name(&self) -> Parsed<String> {
        let mut kids = self.kids.clone();
        let Some(first) = kids.first_mut() else {
            return Ok(String::new());
        };
        if first.is(Cfws) {
            kids.remove(0);
        } else if first.edge_is_cfws(first.kids.first())? {
            *first = Self::with(List, first.kids[1..].to_vec());
        }
        let last = kids.last_mut().ok_or(Stop::Fatal("an empty display name"))?;
        if last.is(Cfws) {
            kids.pop();
        } else if last.edge_is_cfws(last.kids.last())? {
            last.kids.pop();
            *last = Self::with(List, std::mem::take(&mut last.kids));
        }
        Self::with(List, kids).value()
    }

    /// `LocalPart.local_part`: without white space at the ends and around the dots.
    fn local_part(&self) -> Parsed<String> {
        let empty = Stop::Fatal("an empty token");
        let dot = || Self::leaf(Dot, ".");
        let mut out = vec![dot()];
        let tokens = self.kids.first().map_or(&[][..], |k| &k.kids);
        for tok in tokens.iter().cloned().chain([dot()]) {
            if tok.is(Cfws) {
                continue;
            }
            let last = out.last_mut().expect("starts with a dot");
            if !last.is_leaf() && tok.is(Dot) && last.kids.last().ok_or(empty)?.is(Cfws) {
                last.kids.pop();
                *last = Self::with(List, std::mem::take(&mut last.kids));
            }
            if !tok.is_leaf() && last.is(Dot) && tok.kids.first().ok_or(empty)?.is(Cfws) {
                out.push(Self::with(List, tok.kids[1..].to_vec()));
            } else {
                out.push(tok);
            }
        }
        out.pop();
        out.remove(0);
        Self::with(List, out).value()
    }

    /// The local part and the domain of an `addr-spec`.
    fn addr_spec(&self) -> Parsed<(String, String)> {
        let local = self.kids.first().map_or(Ok(String::new()), Self::local_part)?;
        let domain = match self.kids.get(2) {
            Some(d) => split(&d.value()?).collect(),
            None => String::new(),
        };
        Ok((local, domain))
    }

    /// Name, local part and domain of a mailbox.
    fn mailbox(&self) -> Parsed<(String, String, String)> {
        if self.is(BrokenGroup) {
            return Err(Stop::Fatal("text after a group"));
        }
        let Some(first) = self.kids.first().filter(|_| self.is(Mailbox)) else {
            return Ok(Default::default());
        };
        if first.is(AddrSpec) {
            let (local, domain) = first.addr_spec()?;
            return Ok((String::new(), local, domain));
        }
        let name = match &first.kids[..] {
            [name, _] => name.display_name()?,
            _ => String::new(),
        };
        let angle = first.kids.last().map_or(&[][..], |a| &a.kids);
        let (local, domain) = angle
            .iter()
            .find(|k| k.is(AddrSpec))
            .map_or(Ok(Default::default()), Self::addr_spec)?;
        Ok((name, local, domain))
    }

    /// (name, value) of every parameter, with the pieces of RFC 2231 put together.
    fn params(&self) -> Parsed<Vec<(String, String)>> {
        let mut found: Vec<(String, Vec<(&Node, &Rfc2231)>)> = Vec::new();
        for token in &self.kids {
            let Some(p) = token.param.as_ref().filter(|_| token.is(Param)) else {
                continue;
            };
            let Some(attribute) = token.kids.first().filter(|k| k.is(Attribute)) else {
                continue;
            };
            let name = attribute.value()?;
            let name = jobpipe_core::pystr::strip(&name);
            match found.iter_mut().find(|(n, _)| n == name) {
                Some((_, parts)) => parts.push((token, p)),
                None => found.push((name.to_owned(), vec![(token, p)])),
            }
        }
        let mut out = Vec::new();
        for (name, mut parts) in found {
            parts.sort_by_key(|(_, p)| p.number());
            let first = parts[0].1;
            if !first.extended && parts.get(1).is_some_and(|(_, p)| p.number() == 0) {
                parts.truncate(1);
            }
            let set = first.charset.as_deref().unwrap_or("us-ascii");
            let mut value = String::new();
            let mut at = 0;
            for (token, p) in parts {
                if p.number() != at && !p.extended {
                    continue;
                }
                at += 1;
                let piece = token.param_value()?;
                value.push_str(&if p.extended {
                    unquote_param(&piece, set)?
                } else {
                    piece
                });
            }
            out.push((name, value));
        }
        Ok(out)
    }

    fn param_value(&self) -> Parsed<String> {
        for k in &self.kids {
            if k.is(Value) {
                return k.stripped_value();
            }
            let bare = k.kids.iter().filter(|b| k.is(Quoted) && b.is(BareQuoted));
            if let Some(v) = bare.flat_map(|b| &b.kids).find(|v| v.is(Value)) {
                return v.stripped_value();
            }
        }
        Ok(String::new())
    }

    fn stripped_value(&self) -> Parsed<String> {
        let empty = Stop::Fatal("an empty parameter value");
        let mut token = self.kids.first().ok_or(empty)?;
        if token.is(Cfws) {
            token = self.kids.get(1).ok_or(empty)?;
        }
        let inside = match token.kind {
            Quoted => token.kids.iter().find(|k| k.is(BareQuoted)),
            Attribute => token.kids.iter().find(|k| k.is(AttrText)),
            _ => return self.value(),
        };
        inside.ok_or(empty)?.value()
    }

    /// `as_ew_allowed`: may be written as encoded words.
    fn may_encode(&self) -> bool {
        match self.kind {
            Domain | AddrSpec | ObsLocalPart | LocalPart | DomainLiteral | Parameterized | Label | MsgId => {
                false
            }
            Separator => false,
            _ => self.kids.iter().all(Self::may_encode),
        }
    }

    fn has(&self, kind: Kind) -> bool {
        self.is(kind) || self.kids.iter().any(|k| k.has(kind))
    }

    fn starts_with_space(&self) -> Parsed<bool> {
        match self.kind {
            Space | NoSpace | CommentText => Ok(self.text.starts_with([' ', '\t'])),
            _ if self.is_leaf() => Ok(false),
            _ => self
                .kids
                .first()
                .ok_or(Stop::Fatal("an empty token"))?
                .starts_with_space(),
        }
    }
}

fn escape_parens(s: &str) -> String {
    s.replace('\\', "\\\\").replace('(', "\\(").replace(')', "\\)")
}

/// `urllib.parse.unquote_to_bytes`.
pub(crate) fn percent_decode(raw: &[u8]) -> Vec<u8> {
    let hex = |b: Option<&u8>| char::from(*b?).to_digit(16);
    let mut out = Vec::with_capacity(raw.len());
    let mut at = 0;
    while let Some(&b) = raw.get(at) {
        match (b, hex(raw.get(at + 1)), hex(raw.get(at + 2))) {
            (b'%', Some(high), Some(low)) => {
                out.extend(u8::try_from(high * 16 + low));
                at += 3;
            }
            _ => {
                out.push(b);
                at += 1;
            }
        }
    }
    out
}

/// `urllib.parse.unquote(s, encoding="latin-1")`.
pub(crate) fn percent_decode_latin1(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let code = rest
            .get(1..3)
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
        match code.and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(b) => {
                out.push(char::from(b));
                rest = &rest[3..];
            }
            None => {
                out.push('%');
                rest = &rest[1..];
            }
        }
    }
    out + rest
}

fn unquote_param(value: &str, set: &str) -> Parsed<String> {
    if charset::has_escapes(value) {
        return Ok(percent_decode_latin1(value));
    }
    let raw = percent_decode(value.as_bytes());
    if set.contains('\0') {
        return Err(Stop::Fatal("a zero byte in a charset name"));
    }
    charset::lookup(set)
        .unwrap_or(Charset::Ascii)
        .decode(&raw, Errors::Escape)
        .ok_or(Stop::Fatal("bytes that do not fit the charset"))
}

// --- the grammar --------------------------------------------------------------------------------------------------

/// The part of a value that is not read yet. Cheap to copy, for the places that try one reading and then another.
#[derive(Clone)]
struct Input {
    text: Rc<str>,
    at: usize,
    depth: usize,
}

const EARLY_END: Stop = Stop::Fatal("the header ends inside a domain literal");

const WSP: &str = " \t";
const CFWS_START: &str = " \t(";
const SPECIALS: &str = "()<>@,:;.\\\"[]";
const ATOM_ENDS: &str = "()<>@,:;.\\\"[] \t";
const PHRASE_ENDS: &str = ")<>@,:;\\[]";
const TOKEN_ENDS: &str = "()<>@,:;\\\"[]/?= \t";
const ATTRIBUTE_ENDS: &str = "()<>@,:;\\\"[]/?=*'% \t";
const EXTENDED_ATTRIBUTE_ENDS: &str = "()<>@,:;\\\"[]/?=*' \t";

impl Input {
    fn new(text: &str) -> Self {
        Self {
            text: text.into(),
            at: 0,
            depth: 0,
        }
    }

    fn rest(&self) -> &str {
        &self.text[self.at..]
    }

    fn done(&self) -> bool {
        self.at == self.text.len()
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn on(&self, c: char) -> bool {
        self.peek() == Some(c)
    }

    fn on_any(&self, set: &str) -> bool {
        self.peek().is_some_and(|c| set.contains(c))
    }

    fn take(&mut self, bytes: usize) -> String {
        let out = self.rest()[..bytes].to_owned();
        self.at += bytes;
        out
    }

    fn eat(&mut self, c: char) -> bool {
        let there = self.on(c);
        if there {
            self.at += c.len_utf8();
        }
        there
    }

    /// The next character as a token of its own.
    fn special(&mut self) -> Node {
        let n = self.peek().map_or(0, char::len_utf8);
        Node::leaf(Text, self.take(n))
    }

    /// One reading; the input stays where it was when it fails.
    fn attempt<T>(&mut self, read: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<Option<T>> {
        let before = self.clone();
        match read(self) {
            Ok(v) => Ok(Some(v)),
            Err(Stop::Parse) => {
                *self = before;
                Ok(None)
            }
            Err(fatal) => Err(fatal),
        }
    }

    fn deeper<T>(&mut self, read: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<T> {
        if self.depth == MAX_DEPTH {
            return Err(Stop::Fatal("nested too deep"));
        }
        self.depth += 1;
        let out = read(self);
        self.depth -= 1;
        out
    }

    fn space(&mut self) -> Node {
        let n = self.rest().len() - self.rest().trim_start_matches(is_space).len();
        Node::leaf(Space, self.take(n))
    }

    /// Everything up to one of `ends`; at least one character.
    fn until(&mut self, ends: &str, kind: Kind) -> Parsed<Node> {
        let n = self
            .rest()
            .find(|c| ends.contains(c))
            .unwrap_or(self.rest().len());
        if n == 0 {
            return Err(Stop::Parse);
        }
        Ok(Node::leaf(kind, self.take(n)))
    }

    /// `_get_ptext_to_endchars`: a run without white space, with `\x` meaning `x`.
    fn unquoted(&mut self, ends: &str, kind: Kind) -> Parsed<Node> {
        let run = self.rest().split([' ', '\t']).next().unwrap_or("");
        if run.is_empty() {
            return Err(Stop::Fatal("nothing where text was expected"));
        }
        let mut out = String::new();
        let mut escape = false;
        let mut n = run.len();
        for (i, c) in run.char_indices() {
            if c == '\\' && !escape {
                escape = true;
                continue;
            }
            if !escape && ends.contains(c) {
                n = i;
                break;
            }
            escape = false;
            out.push(c);
        }
        self.at += n;
        Ok(Node::leaf(kind, out))
    }

    fn encoded_word(&mut self, kind: Kind) -> Parsed<Node> {
        let body = self.rest().strip_prefix("=?").ok_or(Stop::Parse)?;
        let (mut word, mut after) = body.split_once("?=").ok_or(Stop::Parse)?;
        let hex = after
            .as_bytes()
            .get(..2)
            .is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit));
        if hex && word.matches('?').count() < 2 {
            // the `?=` was the end of the header and the first `=XX` of the text
            let end = after.find("?=").unwrap_or(after.len());
            word = &body[..word.len() + 2 + end];
            after = after.get(end + 2..).unwrap_or("");
        }
        let mut out = Node::list(EncodedWord);
        let decoded = decode_word(word).ok_or(Stop::Parse)?;
        let n = self.rest().len() - after.len();
        self.at += n;
        let mut text = Self::new(&decoded);
        while !text.done() {
            let token = if text.on_any(WSP) {
                text.space()
            } else {
                text.until(WSP, kind)?
            };
            out.kids.push(token);
        }
        Ok(out)
    }

    fn comment(&mut self) -> Parsed<Node> {
        let mut out = Node::list(Comment);
        self.at += 1;
        while !self.done() && !self.on(')') {
            out.kids.push(if self.on_any(WSP) {
                self.space()
            } else if self.on('(') {
                self.deeper(Self::comment)?
            } else {
                self.unquoted("()", CommentText)?
            });
        }
        self.eat(')');
        Ok(out)
    }

    fn cfws(&mut self) -> Parsed<Node> {
        let mut out = Node::list(Cfws);
        while self.on_any(CFWS_START) {
            out.kids.push(if self.on('(') {
                self.comment()?
            } else {
                self.space()
            });
        }
        Ok(out)
    }

    fn maybe_cfws(&mut self) -> Parsed<Option<Node>> {
        if self.on_any(CFWS_START) {
            self.cfws().map(Some)
        } else {
            Ok(None)
        }
    }

    /// `[CFWS] inner [CFWS]`
    fn padded(&mut self, kind: Kind, inner: impl FnOnce(&mut Self) -> Parsed<Node>) -> Parsed<Node> {
        let mut out = Node::list(kind);
        out.kids.extend(self.maybe_cfws()?);
        out.kids.push(inner(self)?);
        out.kids.extend(self.maybe_cfws()?);
        Ok(out)
    }

    fn bare_quoted(&mut self) -> Parsed<Node> {
        if !self.eat('"') {
            return Err(Stop::Parse);
        }
        let mut out = Node::list(BareQuoted);
        if self.on('"') {
            out.kids.push(self.unquoted("\"", Quotable)?);
        }
        while !self.done() && !self.on('"') {
            let token = if self.on_any(WSP) {
                self.space()
            } else if self.rest().starts_with("=?") {
                match self.attempt(|s| s.encoded_word(EncodedText))? {
                    Some(word) => {
                        if let [.., before, gap] = &mut out.kids[..]
                            && gap.is(Space)
                            && before.is(EncodedWord)
                        {
                            gap.kind = NoSpace;
                        }
                        word
                    }
                    None => self.unquoted("\"", Quotable)?,
                }
            } else {
                self.unquoted("\"", Quotable)?
            };
            out.kids.push(token);
        }
        self.eat('"');
        Ok(out)
    }

    fn quoted(&mut self) -> Parsed<Node> {
        self.padded(Quoted, Self::bare_quoted)
    }

    fn atom(&mut self) -> Parsed<Node> {
        self.padded(List, |s| {
            if s.on_any(ATOM_ENDS) {
                return Err(Stop::Parse);
            }
            s.word_or(|s| s.until(ATOM_ENDS, Text))
        })
    }

    /// An encoded word when there is one, else what `other` reads.
    fn word_or(&mut self, other: impl FnOnce(&mut Self) -> Parsed<Node>) -> Parsed<Node> {
        if self.rest().starts_with("=?")
            && let Some(word) = self.attempt(|s| s.encoded_word(EncodedText))?
        {
            return Ok(word);
        }
        other(self)
    }

    fn dot_atom_text(&mut self) -> Parsed<Node> {
        if self.done() || self.on_any(ATOM_ENDS) {
            return Err(Stop::Parse);
        }
        let mut out = Node::list(List);
        while !self.done() && !self.on_any(ATOM_ENDS) {
            out.kids.push(self.until(ATOM_ENDS, Text)?);
            if self.eat('.') {
                out.kids.push(Node::leaf(Dot, "."));
            }
        }
        if out.kids.last().is_some_and(|k| k.is(Dot)) {
            Err(Stop::Parse)
        } else {
            Ok(out)
        }
    }

    fn dot_atom(&mut self) -> Parsed<Node> {
        self.padded(DotAtom, |s| s.word_or(Self::dot_atom_text))
    }

    /// `get_word`: an atom or a quoted string.
    fn word(&mut self) -> Parsed<Node> {
        let leader = self.maybe_cfws()?;
        let mut out = match self.peek() {
            None => return Err(Stop::Parse),
            Some('"') => self.quoted()?,
            Some(c) if SPECIALS.contains(c) => return Err(Stop::Parse),
            Some(_) => self.atom()?,
        };
        out.put_first(leader);
        Ok(out)
    }

    /// The words, dots and comments of a phrase.
    fn phrase(&mut self) -> Parsed<Vec<Node>> {
        let mut out = Vec::new();
        out.extend(self.attempt(Self::word)?);
        while !self.done() && !self.on_any(PHRASE_ENDS) {
            if self.eat('.') {
                out.push(Node::leaf(Dot, "."));
                continue;
            }
            out.push(match self.attempt(Self::word)? {
                Some(w) => w,
                None if self.on_any(CFWS_START) => self.cfws()?,
                None => return Err(Stop::Parse),
            });
        }
        Ok(out)
    }

    fn local_part(&mut self) -> Parsed<Node> {
        let leader = self.maybe_cfws()?;
        if self.done() {
            return Err(Stop::Parse);
        }
        let mut token = match self.attempt(Self::dot_atom)? {
            Some(t) => t,
            None => match self.attempt(Self::word)? {
                Some(t) => t,
                None if !self.on('\\') && self.on_any(PHRASE_ENDS) => return Err(Stop::Parse),
                None => Node::list(List),
            },
        };
        token.put_first(leader);
        let mut out = Node::with(LocalPart, vec![token]);
        if self.on('\\') || !(self.done() || self.on_any(PHRASE_ENDS)) {
            let again = out.text()? + self.rest();
            *self = Self {
                depth: self.depth,
                ..Self::new(&again)
            };
            out.kids[0] = self.obs_local_part()?;
        }
        Ok(out)
    }

    fn obs_local_part(&mut self) -> Parsed<Node> {
        let mut out = Node::list(ObsLocalPart);
        while self.on('\\') || !(self.done() || self.on_any(PHRASE_ENDS)) {
            out.kids.push(if self.eat('.') {
                Node::leaf(Dot, ".")
            } else if self.eat('\\') {
                Node::leaf(Text, "\\")
            } else {
                match self.attempt(Self::word)? {
                    Some(w) => w,
                    None if self.on_any(CFWS_START) => self.cfws()?,
                    None => return Err(Stop::Parse),
                }
            });
        }
        if out.kids.is_empty() {
            Err(Stop::Parse)
        } else {
            Ok(out)
        }
    }

    fn domain_literal(&mut self) -> Parsed<Node> {
        // Python puts an exception object among the tokens here and trips over it later
        let mut out = Node::list(DomainLiteral);
        out.kids.extend(self.maybe_cfws()?);
        if !self.on('[') {
            return Err(Stop::Parse);
        }
        out.kids.push(self.special());
        if self.done() {
            return Err(EARLY_END);
        }
        if self.on_any(WSP) {
            out.kids.push(self.space());
        }
        out.kids.push(self.unquoted("[]", Quotable)?);
        if self.on_any(WSP) {
            out.kids.push(self.space());
        }
        if self.done() {
            return Err(EARLY_END);
        }
        if !self.on(']') {
            return Err(Stop::Parse);
        }
        out.kids.push(self.special());
        out.kids.extend(self.maybe_cfws()?);
        Ok(out)
    }

    fn domain(&mut self) -> Parsed<Node> {
        let leader = self.maybe_cfws()?;
        if self.done() {
            return Err(Stop::Parse);
        }
        if self.on('[') {
            let mut token = self.domain_literal()?;
            token.put_first(leader);
            return Ok(Node::with(Domain, vec![token]));
        }
        let mut token = match self.attempt(Self::dot_atom)? {
            Some(t) => t,
            None => self.atom()?,
        };
        if self.on('@') {
            return Err(Stop::Parse);
        }
        token.put_first(leader);
        let mut kids = vec![token];
        if self.on('.') {
            if kids[0].is(DotAtom) {
                kids = std::mem::take(&mut kids[0].kids);
            }
            while self.eat('.') {
                kids.push(Node::leaf(Dot, "."));
                kids.push(self.atom()?);
            }
        }
        Ok(Node::with(Domain, kids))
    }

    fn addr_spec(&mut self) -> Parsed<Node> {
        let mut out = Node::with(AddrSpec, vec![self.local_part()?]);
        if !self.on('@') {
            return Ok(out);
        }
        out.kids.push(self.special());
        out.kids.push(self.domain()?);
        Ok(out)
    }

    /// A domain of a route. Nothing after it means no route, however the domain ended.
    fn route_domain(&mut self) -> Parsed<Node> {
        self.domain()
            .map_err(|e| if e == EARLY_END { Stop::Parse } else { e })
    }

    fn obs_route(&mut self) -> Parsed<Node> {
        let mut out = Node::list(List);
        while self.on(',') || self.on_any(CFWS_START) {
            out.kids
                .push(if self.eat(',') { separator() } else { self.cfws()? });
        }
        if !self.on('@') {
            return Err(Stop::Parse);
        }
        out.kids.push(self.special());
        out.kids.push(self.route_domain()?);
        while self.eat(',') {
            out.kids.push(separator());
            out.kids.extend(self.maybe_cfws()?);
            if self.on('@') {
                out.kids.push(self.special());
                out.kids.push(self.route_domain()?);
            }
        }
        if !self.on(':') {
            return Err(Stop::Parse);
        }
        out.kids.push(self.special());
        Ok(out)
    }

    fn angle_addr(&mut self) -> Parsed<Node> {
        let mut out = Node::list(AngleAddr);
        out.kids.extend(self.maybe_cfws()?);
        if !self.on('<') {
            return Err(Stop::Parse);
        }
        out.kids.push(self.special());
        if self.on('>') {
            out.kids.push(self.special());
            return Ok(out);
        }
        let spec = match self.attempt(Self::addr_spec)? {
            Some(s) => s,
            None => {
                out.kids.push(self.obs_route()?);
                self.addr_spec()?
            }
        };
        out.kids.push(spec);
        self.eat('>');
        out.kids.push(Node::leaf(Text, ">"));
        out.kids.extend(self.maybe_cfws()?);
        Ok(out)
    }

    fn display_name(&mut self) -> Parsed<Node> {
        Ok(Node::with(DisplayName, self.phrase()?))
    }

    fn name_addr(&mut self) -> Parsed<Node> {
        let mut out = Node::list(NameAddr);
        let mut leader = self.maybe_cfws()?;
        if self.done() {
            return Err(Stop::Parse);
        }
        if !self.on('<') {
            if self.on_any(PHRASE_ENDS) {
                return Err(Stop::Parse);
            }
            let mut name = self.display_name()?;
            if self.done() {
                return Err(Stop::Parse);
            }
            match name.kids.first_mut() {
                Some(first) if !first.is_leaf() => first.put_first(leader.take()),
                _ => name.put_first(leader.take()),
            }
            out.kids.push(name);
        }
        let mut angle = self.angle_addr()?;
        angle.put_first(leader);
        out.kids.push(angle);
        Ok(out)
    }

    fn mailbox(&mut self) -> Parsed<Node> {
        let token = match self.attempt(Self::name_addr)? {
            Some(t) => t,
            None => self.addr_spec()?,
        };
        Ok(Node::with(Mailbox, vec![token]))
    }

    fn invalid_mailbox(&mut self, ends: &str) -> Parsed<Node> {
        let mut out = Node::list(InvalidMailbox);
        while !self.done() && !self.on_any(ends) {
            if self.on_any(PHRASE_ENDS) {
                out.kids.push(self.special());
            } else {
                out.kids.push(Node::with(List, self.phrase()?));
            }
        }
        Ok(out)
    }

    /// The elements of an address list or a mailbox list. What cannot be read is kept as an invalid mailbox, and the
    /// list goes on after the next comma.
    fn addresses(
        &mut self,
        ends: &str,
        element: impl Fn(&mut Self) -> Parsed<Node>,
        wrap: impl Fn(Node) -> Node,
        spoil: impl Fn(&mut Node, Vec<Node>),
    ) -> Parsed<Vec<Node>> {
        let mut out: Vec<Node> = Vec::new();
        while !self.done() && !self.on(';') || ends == "," && !self.done() {
            if let Some(token) = self.attempt(&element)? {
                out.push(token);
            } else {
                let leader = self.maybe_cfws()?;
                match leader {
                    Some(l) if self.done() || self.on_any(ends) => out.push(l),
                    None if self.on(',') => {}
                    leader => {
                        let mut token = self.invalid_mailbox(ends)?;
                        token.put_first(leader);
                        out.push(wrap(token));
                    }
                }
            }
            if !self.done() && !self.on_any(ends) {
                let junk = self.invalid_mailbox(ends)?;
                let last = out
                    .last_mut()
                    .ok_or(Stop::Fatal("text before the first address"))?;
                spoil(last, junk.kids);
            }
            if self.eat(',') {
                out.push(separator());
            }
        }
        Ok(out)
    }

    fn mailbox_list(&mut self) -> Parsed<Node> {
        let kids = self.addresses(",;", Self::mailbox, |n| n, |last, junk| last.kids.extend(junk))?;
        Ok(Node::with(MailboxList, kids))
    }

    fn group_list(&mut self) -> Parsed<Node> {
        let mut out = Node::list(GroupList);
        let leader = self.maybe_cfws()?;
        if self.done() || leader.is_some() && self.on(';') {
            out.kids.extend(leader);
            return Ok(out);
        }
        let mut token = self.mailbox_list()?;
        if token
            .kids
            .iter()
            .any(|k| matches!(k.kind, Mailbox | InvalidMailbox))
        {
            token.put_first(leader);
            out.kids.push(token);
        } else {
            out.kids.extend(leader);
            out.kids.append(&mut token.kids);
        }
        Ok(out)
    }

    fn group(&mut self) -> Parsed<Node> {
        let mut out = Node::with(Group, vec![self.display_name()?]);
        if !self.on(':') {
            return Err(Stop::Parse);
        }
        out.kids.push(self.special());
        if !self.on(';') {
            out.kids.push(self.group_list()?);
            if !self.done() && !self.on(';') {
                return Err(Stop::Parse);
            }
            self.eat(';');
            out.kids.push(Node::leaf(Text, ";"));
            out.kids.extend(self.maybe_cfws()?);
        } else {
            out.kids.push(self.special());
        }
        Ok(out)
    }

    fn address(&mut self) -> Parsed<Node> {
        let token = match self.attempt(Self::group)? {
            Some(g) => g,
            None => self.mailbox()?,
        };
        Ok(Node::with(Address, vec![token]))
    }

    fn msg_id(&mut self) -> Parsed<Node> {
        let mut out = Node::list(MsgId);
        out.kids.extend(self.maybe_cfws()?);
        if !self.on('<') {
            return Err(Stop::Parse);
        }
        out.kids.push(self.special());
        out.kids.push(match self.attempt(Self::dot_atom_text)? {
            Some(t) => t,
            None => self.obs_local_part()?,
        });
        if !self.on('@') {
            if self.on('>') {
                out.kids.push(self.special());
            }
            return Ok(out);
        }
        out.kids.push(self.special());
        out.kids.push(match self.attempt(Self::dot_atom_text)? {
            Some(t) => t,
            None => match self.attempt(Self::no_fold_literal)? {
                Some(t) => t,
                None => self.domain()?,
            },
        });
        self.eat('>');
        out.kids.push(Node::leaf(Text, ">"));
        out.kids.extend(self.maybe_cfws()?);
        Ok(out)
    }

    fn no_fold_literal(&mut self) -> Parsed<Node> {
        if !self.on('[') {
            return Err(Stop::Parse);
        }
        let mut out = Node::with(List, vec![self.special()]);
        out.kids.push(self.unquoted("[]", Quotable)?);
        if !self.on(']') {
            return Err(Stop::Parse);
        }
        out.kids.push(self.special());
        Ok(out)
    }

    fn token(&mut self) -> Parsed<Node> {
        self.padded(List, |s| s.until(TOKEN_ENDS, Text))
    }

    fn attribute(&mut self, ends: &str) -> Parsed<Node> {
        self.padded(Attribute, |s| s.until(ends, AttrText))
    }

    /// `*2` of `name*2*=`.
    fn section(&mut self) -> Parsed<(Node, u64)> {
        let mut out = Node::with(List, vec![self.special()]);
        let n = self.rest().bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 {
            return Err(Stop::Parse);
        }
        let digits = self.take(n);
        let number = digits.parse().unwrap_or(u64::MAX);
        out.kids.push(Node::leaf(Text, digits));
        Ok((out, number))
    }

    fn value(&mut self) -> Parsed<Node> {
        let leader = self.maybe_cfws()?;
        let mut token = match self.peek() {
            None => return Err(Stop::Parse),
            Some('"') => self.quoted()?,
            Some(_) => self.attribute(EXTENDED_ATTRIBUTE_ENDS)?,
        };
        token.put_first(leader);
        Ok(Node::with(Value, vec![token]))
    }

    fn parameter(&mut self) -> Parsed<Node> {
        let mut out = Node::with(Param, vec![self.attribute(ATTRIBUTE_ENDS)?]);
        let mut p = Rfc2231::default();
        if self.done() || self.on(';') {
            out.param = Some(p);
            return Ok(out);
        }
        if self.on('*') {
            if let Some((section, number)) = self.attempt(Self::section)? {
                p.section = Some(number);
                out.kids.push(section);
            }
            if self.done() {
                return Err(Stop::Parse);
            }
            if self.on('*') {
                out.kids.push(self.special());
                p.extended = true;
                if self.done() {
                    return Err(Stop::Fatal("the header ends inside a parameter name"));
                }
            }
        }
        if !self.on('=') {
            return Err(Stop::Parse);
        }
        out.kids.push(self.special());
        out.kids.extend(self.maybe_cfws()?);
        // double quotes around an extended value are wrong and common: read what is inside them
        let mut after_quotes = None;
        if p.extended && self.on('"') {
            let mut ahead = self.clone();
            let mut quoted = ahead.quoted()?;
            let bare = quoted
                .kids
                .iter_mut()
                .find(|k| k.is(BareQuoted))
                .expect("a quoted string has one");
            let mut inner = Self::new(&bare.value()?);
            let looks_encoded = {
                let mut look = inner.clone();
                if p.number() == 0 {
                    look.on('\'') || {
                        look.until(ATTRIBUTE_ENDS, AttrText)?;
                        look.on('\'')
                    }
                } else {
                    look.until(EXTENDED_ATTRIBUTE_ENDS, Text).is_ok() && look.done()
                }
            };
            if looks_encoded {
                bare.kids.clear();
                out.kids.push(quoted);
                std::mem::swap(self, &mut inner);
                after_quotes = Some(ahead);
            }
        }
        let mut found = Vec::new();
        self.parameter_value(&mut p, after_quotes.is_some(), &mut found)?;
        if let Some(rest) = after_quotes {
            let quoted = out.kids.last_mut().map_or(&mut [][..], |q| &mut q.kids);
            if let Some(bare) = quoted.iter_mut().find(|k| k.is(BareQuoted)) {
                bare.kids = found;
            }
            if !self.done() {
                return Err(Stop::Fatal("text after a quoted parameter"));
            }
            *self = rest;
        } else {
            out.kids.extend(found);
        }
        out.param = Some(p);
        Ok(out)
    }

    /// The part of `get_parameter` after `=`: `charset'lang'text`, or just the text.
    fn parameter_value(&mut self, p: &mut Rfc2231, in_quotes: bool, out: &mut Vec<Node>) -> Parsed<()> {
        let token = if self.on('\'') { None } else { Some(self.value()?) };
        if (!p.extended || p.number() > 0) && !self.on('\'') {
            out.extend(token);
            return Ok(());
        }
        if self.done() {
            out.extend(token);
            if !in_quotes {
                return Ok(());
            }
        } else {
            if let Some(token) = token {
                // Python looks for the text among the token's parts and settles for the last one
                let name = token
                    .kids
                    .into_iter()
                    .last()
                    .ok_or(Stop::Fatal("an empty value"))?;
                p.charset = Some(name.value()?);
                out.push(name);
            }
            if !self.on('\'') {
                return Err(Stop::Parse);
            }
            out.push(self.special());
            if !self.done() && !self.on('\'') {
                out.push(self.until(ATTRIBUTE_ENDS, AttrText)?);
                if !self.on('\'') {
                    return Err(Stop::Parse);
                }
            }
            self.eat('\'');
            out.push(Node::leaf(Text, "'"));
        }
        if !in_quotes {
            out.push(self.value()?);
            return Ok(());
        }
        let mut v = Node::list(Value);
        while !self.done() {
            v.kids.push(if self.on_any(WSP) {
                self.space()
            } else if self.on('"') {
                self.special()
            } else {
                self.unquoted("\"", Quotable)?
            });
        }
        out.push(v);
        Ok(())
    }

    fn mime_parameters(&mut self) -> Parsed<Node> {
        let mut out = Node::list(MimeParams);
        while !self.done() {
            if let Some(p) = self.attempt(Self::parameter)? {
                out.kids.push(p);
            } else {
                let leader = self.maybe_cfws()?;
                if self.done() || self.on(';') {
                    out.kids.extend(leader);
                    if self.done() {
                        return Ok(out);
                    }
                } else {
                    let mut junk = self.invalid_mailbox(";")?;
                    junk.put_first(leader);
                    out.kids.push(junk);
                }
            }
            if !self.done() && !self.on(';') {
                let junk = self.invalid_mailbox(";")?;
                let last = out
                    .kids
                    .last_mut()
                    .ok_or(Stop::Fatal("text before a parameter"))?;
                last.kids.extend(junk.kids);
            }
            if self.eat(';') {
                out.kids.push(Node::leaf(Text, ";"));
            }
        }
        Ok(out)
    }

    /// `_find_mime_parameters`: everything up to the first `;`, then the parameters.
    fn junk_then_parameters(&mut self, out: &mut Node) -> Parsed<()> {
        out.kids.append(&mut self.invalid_mailbox(";")?.kids);
        if self.on(';') {
            out.kids.push(self.special());
            out.kids.push(self.mime_parameters()?);
        }
        Ok(())
    }
}

fn separator() -> Node {
    Node::leaf(Separator, ",")
}

/// `email._encoded_words.decode` of `charset?encoding?text`. None when it is no encoded word at all.
fn decode_word(word: &str) -> Option<String> {
    let mut parts = word.split('?');
    let (set, how, text) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let set = set.split('*').next()?;
    let raw = charset::to_bytes(text)?;
    let raw = match how {
        "q" | "Q" => decode_q(&raw),
        "b" | "B" => crate::mime::decode_base64(&raw),
        _ => return None,
    };
    if set.contains('\0') {
        return None;
    }
    charset::lookup(set)
        .unwrap_or(Charset::Ascii)
        .decode(&raw, Errors::Escape)
}

fn decode_q(raw: &[u8]) -> Vec<u8> {
    let hex = |b: Option<&u8>| char::from(*b?).to_digit(16);
    let mut out = Vec::with_capacity(raw.len());
    let mut at = 0;
    while let Some(&b) = raw.get(at) {
        match (b, hex(raw.get(at + 1)), hex(raw.get(at + 2))) {
            (b'=', Some(high), Some(low)) => {
                out.extend(u8::try_from(high * 16 + low));
                at += 3;
                continue;
            }
            (b'_', ..) => out.push(b' '),
            _ => out.push(b),
        }
        at += 1;
    }
    out
}

/// `=?charset?q?text?=` anywhere in a word.
fn holds_encoded_word(s: &str) -> bool {
    s.match_indices("=?").any(|(i, _)| {
        let Some((_, rest)) = s[i + 2..].split_once('?') else {
            return false;
        };
        let mut c = rest.chars();
        matches!(c.next(), Some('q' | 'Q' | 'b' | 'B')) && c.next() == Some('?') && c.as_str().contains("?=")
    })
}

/// `get_unstructured`: the reading of `Subject` and of every header without a grammar of its own.
pub(crate) fn unstructured(value: &str) -> Node {
    let mut v = Input::new(value);
    let mut out = Node::list(List);
    while !v.done() {
        if v.on_any(WSP) {
            out.kids.push(v.space());
            continue;
        }
        let mut valid = true;
        if v.rest().starts_with("=?") {
            // no `?=` at all is not a broken word, just text
            let closed = v.rest()[2..].contains("?=");
            if let Ok(Some(word)) = v.attempt(|s| s.encoded_word(Text)) {
                if let [.., before, gap] = &mut out.kids[..]
                    && gap.is(Space)
                    && before.is(EncodedWord)
                {
                    gap.kind = NoSpace;
                }
                out.kids.push(word);
                continue;
            }
            valid = !closed;
        }
        let rest = v.rest();
        let mut n = rest.find([' ', '\t']).unwrap_or(rest.len());
        if valid && holds_encoded_word(&rest[..n]) {
            n = rest.find("=?").unwrap_or(n);
        }
        let text = v.take(n);
        out.kids.push(Node::leaf(Text, text));
    }
    out
}

/// `get_address_list`.
pub(crate) fn address_list(value: &str) -> Parsed<Node> {
    let kids = Input::new(value).addresses(
        ",",
        Input::address,
        |n| Node::with(Address, vec![n]),
        |last, junk| {
            if let Some(first) = last.kids.first_mut() {
                if first.is(Group) {
                    first.kind = BrokenGroup;
                }
                first.kids.extend(junk);
            }
        },
    )?;
    Ok(Node::with(List, kids))
}

/// `str(AddressHeader)`: each address as `name <user@host>`, each group as `name: ...;`.
pub(crate) fn address_text(list: &Node) -> Parsed<String> {
    let mut out = Vec::new();
    for item in list.kids.iter().filter(|k| k.is(Address)) {
        let Some(first) = item.kids.first() else { continue };
        if !first.is(Group) {
            out.push(mailbox_text(first)?);
            continue;
        }
        let name = first.kids[0].display_name()?;
        let inside = first
            .kids
            .get(2)
            .filter(|k| k.is(GroupList))
            .and_then(|g| g.kids.first());
        let boxes = inside.filter(|k| k.is(MailboxList)).map_or(&[][..], |l| &l.kids);
        let boxes = boxes
            .iter()
            .filter(|k| matches!(k.kind, Mailbox | InvalidMailbox))
            .map(mailbox_text);
        let boxes = boxes.collect::<Parsed<Vec<_>>>()?.join(", ");
        let name = if name.contains(|c| SPECIALS.contains(c)) {
            quote_string(&name)
        } else {
            name
        };
        let gap = if boxes.is_empty() { "" } else { " " };
        out.push(format!("{name}:{gap}{boxes};"));
    }
    Ok(out.join(", "))
}

fn mailbox_text(m: &Node) -> Parsed<String> {
    let (name, mut local, domain) = m.mailbox()?;
    if [&name, &local, &domain].iter().any(|s| s.contains(['\r', '\n'])) {
        return Err(Stop::Fatal("a line break inside an address"));
    }
    if local.contains(|c| c != '.' && ATOM_ENDS.contains(c)) {
        local = quote_string(&local);
    }
    let spec = match (local.as_str(), domain.as_str()) {
        ("", "") => String::new(),
        (_, "") => local,
        _ => format!("{local}@{domain}"),
    };
    let name = if name.contains(|c| SPECIALS.contains(c)) {
        quote_string(&name)
    } else {
        name
    };
    Ok(match (name.as_str(), spec.as_str()) {
        ("", "") => "<>".into(),
        ("", _) => spec,
        _ => format!("{name} <{spec}>"),
    })
}

/// `parse_message_id`.
pub(crate) fn message_id(value: &str) -> Parsed<Node> {
    Ok(match Input::new(value).attempt(Input::msg_id)? {
        Some(id) => Node::with(MsgId, vec![id]),
        None => Node {
            kind: MsgId,
            ..unstructured(value)
        },
    })
}

/// `parse_content_type_header`, or the disposition header when `slash` is false. Also the first word, which is the
/// disposition.
pub(crate) fn parameterized(value: &str, slash: bool) -> Parsed<(Node, Option<String>)> {
    let mut v = Input::new(value);
    let mut out = Node::list(Parameterized);
    if v.done() {
        return Ok((out, None));
    }
    let Some(first) = v.attempt(Input::token)? else {
        v.junk_then_parameters(&mut out)?;
        return Ok((out, None));
    };
    let word = jobpipe_core::pystr::strip(&first.value()?).to_lowercase();
    out.kids.push(first);
    if slash {
        if !v.on('/') {
            v.junk_then_parameters(&mut out)?;
            return Ok((out, None));
        }
        out.kids.push(v.special());
        match v.attempt(Input::token)? {
            Some(t) => out.kids.push(t),
            None => {
                v.junk_then_parameters(&mut out)?;
                return Ok((out, None));
            }
        }
    }
    v.junk_then_parameters(&mut out)?;
    Ok((out, Some(charset::sanitize(word))))
}

/// The `cte` of `Content-Transfer-Encoding`.
pub(crate) fn transfer_encoding(value: &str) -> Parsed<String> {
    let Some(token) = Input::new(value).attempt(Input::token)? else {
        return Ok("7bit".into());
    };
    Ok(charset::sanitize(squeeze(&token.value()?).to_lowercase()))
}

// --- writing ------------------------------------------------------------------------------------------------------

/// `policy.max_line_length`
const WIDTH: usize = 78;
const CRLF: &str = "\r\n";

enum Piece {
    Token(Node),
    /// The end of a token whose parts must not become encoded words.
    Unblock,
}

fn steal_space(lines: &mut [String]) -> &'static str {
    let Some(last) = lines.last_mut() else { return "" };
    match last.pop() {
        Some(' ') => " ",
        Some('\t') => "\t",
        Some(c) => {
            last.push(c);
            ""
        }
        None => "",
    }
}

/// `Name: value` in lines of at most 78 characters, ASCII only, as `_refold_parse_tree` folds it.
pub(crate) fn fold(name: &str, value: Node) -> Parsed<String> {
    let mut kids = vec![Node::with(
        Label,
        vec![Node::leaf(Text, name), Node::leaf(Text, ":")],
    )];
    if !value.kids.is_empty() {
        kids.push(Node::with(Cfws, vec![Node::leaf(Space, " ")]));
    }
    kids.push(value);
    let lines = refold(kids)?;
    let continued = lines.iter().skip(1).all(|l| l.starts_with([' ', '\t']));
    if !continued || lines.iter().any(|l| !l.is_ascii() || l.contains(['\r', '\n'])) {
        return Err(Stop::Fatal("a header that cannot be written"));
    }
    Ok(lines.join(CRLF) + CRLF)
}

fn refold(tokens: Vec<Node>) -> Parsed<Vec<String>> {
    let mut lines = vec![String::new()];
    let mut leading = String::new(); // white space that the next encoded word has to carry
    let mut last_word: Option<usize> = None; // where the encoded word on the last line starts
    let mut blocked = 0;
    let mut encode = false;
    let mut todo: Vec<Piece> = tokens.into_iter().rev().map(Piece::Token).collect();
    while let Some(piece) = todo.pop() {
        let Piece::Token(part) = piece else {
            blocked -= 1;
            continue;
        };
        let text = part.text()?;
        let len = text.chars().count();
        if !encode {
            let quotable = matches!(part.kind, Quotable | CommentText) || part.has(EncodedText);
            encode = text.contains(['\r', '\n']) || quotable && text.contains(|c| SPECIALS.contains(c));
        }
        encode |= !text.is_ascii();
        if part.is(MimeParams) {
            fold_params(&part.params()?, &mut lines);
            continue;
        }
        let breaks = !matches!(part.kind, Separator | MimeParams | Parameterized);
        let room = WIDTH.saturating_sub(lines.last().map_or(0, |l| l.chars().count()));
        if encode && blocked == 0 {
            let allowed = part.may_encode();
            if !allowed {
                encode = false;
                last_word = None;
                if breaks && !part.is_leaf() {
                    let folded = if part.is(MsgId) {
                        vec![text.clone()]
                    } else {
                        refold(part.kids.clone())?
                    };
                    if let [one] = &folded[..]
                        && !one.contains(CRLF)
                    {
                        if one.chars().count() > room {
                            let space = steal_space(&mut lines).to_owned();
                            lines.push(space);
                        }
                        push(&mut lines, one);
                        continue;
                    }
                }
            }
            if !part.is_leaf() {
                todo.extend(part.kids.into_iter().rev().map(Piece::Token));
                encode = false;
                continue;
            }
            if allowed {
                last_word = Some(fold_word(
                    &text,
                    &mut lines,
                    last_word,
                    std::mem::take(&mut leading),
                )?);
                encode = false;
                continue;
            }
            last_word = None;
        }
        if len <= room {
            push(&mut lines, &text);
            continue;
        }
        leading.clear();
        if breaks && len < WIDTH {
            let space = steal_space(&mut lines);
            if !space.is_empty() || part.starts_with_space()? {
                let line = format!("{space}{text}");
                leading = line.chars().take_while(|c| WSP.contains(*c)).collect();
                lines.push(line);
                last_word = None;
                continue;
            }
        }
        if !part.is_leaf() {
            let block = !part.may_encode();
            let mut kids = part.kids;
            if part.kind == BareQuoted {
                let quote = |s: String| Node::leaf(Quotable, s);
                let mut quoted = vec![quote("\"".into())];
                for k in &kids {
                    quoted.push(quote(k.text()?.replace('\\', "\\\\").replace('"', "\\\"")));
                }
                quoted.push(quote("\"".into()));
                kids = quoted;
            } else if part.kind == Comment {
                for k in kids
                    .iter_mut()
                    .filter(|k| matches!(k.kind, Quotable | CommentText))
                {
                    *k = Node::leaf(Quotable, escape_parens(&k.text));
                }
                kids.insert(0, Node::leaf(Quotable, "("));
                kids.push(Node::leaf(Quotable, ")"));
            }
            if block {
                blocked += 1;
                todo.push(Piece::Unblock);
            }
            todo.extend(kids.into_iter().rev().map(Piece::Token));
            continue;
        }
        if part.may_encode() && blocked == 0 {
            todo.push(Piece::Token(part)); // no need to encode it, but an encoded word can be split
            encode = true;
            continue;
        }
        let space = steal_space(&mut lines);
        if !space.is_empty() || part.starts_with_space()? {
            lines.push(format!("{space}{text}"));
        } else {
            push(&mut lines, &text);
        }
    }
    Ok(lines)
}

fn push(lines: &mut [String], text: &str) {
    if let Some(last) = lines.last_mut() {
        last.push_str(text);
    }
}

/// `_fold_as_ew`: adds `text` as encoded words, joined with the one before it. Returns where the last one starts.
fn fold_word(
    text: &str,
    lines: &mut Vec<String>,
    before: Option<usize>,
    mut leading: String,
) -> Parsed<usize> {
    let mut text = text.to_owned();
    let width = |lines: &[String]| lines.last().map_or(0, String::len);
    if let Some(at) = before {
        let line = lines.last_mut().expect("there is always a line");
        text = unstructured(&(line.get(at..).unwrap_or("").to_owned() + &text)).text()?;
        line.truncate(at);
    } else if text.starts_with([' ', '\t']) {
        let space = text.remove(0);
        if width(lines) == WIDTH {
            let space = steal_space(lines).to_owned();
            lines.push(space);
        }
        push(lines, space.encode_utf8(&mut [0; 4]));
    }
    let trailing = match text.pop() {
        Some(c @ (' ' | '\t')) => Some(c),
        Some(c) => {
            text.push(c);
            None
        }
        None => return Err(Stop::Fatal("nothing to encode")),
    };
    let mut start = before.unwrap_or(width(lines));
    let chrome = "utf-8".len() + 7;
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let room = WIDTH.saturating_sub(width(lines));
        let Some(space) = room.checked_sub(chrome + leading.len()).filter(|n| *n > 0) else {
            lines.push(" ".into());
            continue;
        };
        if lines.len() > 1 && width(lines) == 1 && !leading.is_empty() {
            push(lines, &encode_word(&leading));
            leading.clear();
        }
        let mut head = jobpipe_core::pystr::head(rest, space);
        let mut word = encode_word(head);
        while word.len() > room {
            head = &head[..head.char_indices().next_back().map_or(0, |(i, _)| i)];
            word = encode_word(head);
        }
        push(lines, &word);
        rest = &rest[head.len()..];
        leading.clear();
        if !rest.is_empty() {
            lines.push(" ".into());
            start = 1;
        }
    }
    if let Some(c) = trailing {
        push(lines, c.encode_utf8(&mut [0; 4]));
    }
    Ok(start)
}

/// `email._encoded_words.encode`: the shorter of the two encodings, `q` when they are close.
fn encode_word(text: &str) -> String {
    let safe = |b: u8| b.is_ascii_alphanumeric() || b"-!*+/ ".contains(&b);
    let q: usize = text.bytes().map(|b| if safe(b) { 1 } else { 3 }).sum();
    let b = text.len().div_ceil(3) * 4;
    if q >= b + 5 {
        return format!("=?utf-8?b?{}?=", crate::mime::encode_base64(text.as_bytes()));
    }
    let mut out = String::from("=?utf-8?q?");
    for b in text.bytes() {
        match b {
            b' ' => out.push('_'),
            b if safe(b) => out.push(char::from(b)),
            b => out.push_str(&format!("={b:02X}")),
        }
    }
    out + "?="
}

pub(crate) fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn fold_params(params: &[(String, String)], lines: &mut Vec<String>) {
    for (name, value) in params {
        if !lines
            .last()
            .is_some_and(|l| l.trim_end_matches(is_space).ends_with(';'))
        {
            push(lines, ";");
        }
        let set = if value.is_ascii() { "us-ascii" } else { "utf-8" };
        let text = if value.is_ascii() {
            format!("{name}={}", quote_string(value))
        } else {
            format!("{name}*={set}''{}", percent_encode(value))
        };
        if lines.last().map_or(0, String::len) + text.len() + 1 < WIDTH {
            push(lines, &format!(" {text}"));
            continue;
        }
        if text.len() + 2 <= WIDTH {
            lines.push(format!(" {text}"));
            continue;
        }
        let mut extra = format!("{set}''");
        let mut rest = value.as_str();
        let mut section = 0;
        while !rest.is_empty() {
            let chrome = name.len() + section.to_string().len() + 3 + extra.len();
            let most = WIDTH.saturating_sub(chrome + 2).max(12); // room for one character of four bytes
            let mut head = jobpipe_core::pystr::head(rest, most);
            while percent_encode(head).len() > most {
                head = &head[..head.char_indices().next_back().map_or(0, |(i, _)| i)];
            }
            lines.push(format!(" {name}*{section}*={extra}{}", percent_encode(head)));
            extra.clear();
            section += 1;
            rest = &rest[head.len()..];
            if !rest.is_empty() {
                push(lines, ";");
            }
        }
    }
}
