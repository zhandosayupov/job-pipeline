//! HTML to plain text (`services/text.py: html_to_text`): a port of Python's `html.parser` (3.12.16) and
//! `html.unescape`, reduced to what the text needs. A general HTML crate would split text differently, and the stored
//! descriptions, signals and labels of the two versions would drift apart.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::OnceLock;

use jobpipe_core::pystr::{back, splitlines, squeeze, strip};

const BLOCK: [&str; 15] = [
    "p", "div", "br", "li", "ul", "ol", "h1", "h2", "h3", "h4", "h5", "h6", "tr", "section", "article",
];
const RAW_TEXT: [&str; 6] = ["script", "style", "xmp", "iframe", "noembed", "noframes"];

fn entities() -> &'static HashMap<&'static str, String> {
    static TABLE: OnceLock<HashMap<&'static str, String>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let rows = include_str!("html5_entities.txt")
            .lines()
            .filter(|l| !l.starts_with('#'));
        rows.filter_map(|l| {
            let (name, codes) = l.split_once('\t')?;
            let text = codes
                .split(' ')
                .filter_map(|c| char::from_u32(u32::from_str_radix(c, 16).ok()?));
            Some((name, text.collect()))
        })
        .collect()
    })
}

/// What a numeric reference to 0x80..=0x9f means (windows-1252, as browsers read it).
const C1: [u32; 32] = [
    0x20ac, 0x81, 0x201a, 0x192, 0x201e, 0x2026, 0x2020, 0x2021, 0x2c6, 0x2030, 0x160, 0x2039, 0x152, 0x8d,
    0x17d, 0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014, 0x2dc, 0x2122, 0x161, 0x203a,
    0x153, 0x9d, 0x17e, 0x178,
];

fn numeric(code: Option<u32>, out: &mut String) {
    let Some(code) = code else {
        return out.push('\u{fffd}');
    };
    match code {
        0 => out.push('\u{fffd}'),
        0x0d => out.push('\r'),
        0x80..=0x9f => out.extend(char::from_u32(C1[code as usize - 0x80])),
        0x1..=0x8 | 0xb | 0xe..=0x1f | 0x7f | 0xfdd0..=0xfdef => {}
        _ if code <= 0x10_ffff && code & 0xfffe == 0xfffe => {} // the last two of every plane
        _ => out.push(char::from_u32(code).unwrap_or('\u{fffd}')),
    }
}

/// `html.unescape`.
pub fn unescape(s: &str) -> Cow<'_, str> {
    if !s.contains('&') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let semicolon = |n: usize| n + usize::from(rest[n..].starts_with(';'));
        if let Some(num) = rest.strip_prefix('#') {
            let hex = num.starts_with(['x', 'X']);
            let (digits, radix) = if hex { (&num[1..], 16) } else { (num, 10) };
            let n = digits
                .bytes()
                .take_while(|b| (*b as char).is_digit(radix))
                .count();
            if n == 0 {
                out.push('&');
                continue;
            }
            numeric(u32::from_str_radix(&digits[..n], radix).ok(), &mut out);
            rest = &rest[semicolon(1 + usize::from(hex) + n)..];
            continue;
        }
        let stop = |c: char| matches!(c, '\t' | '\n' | '\x0c' | ' ' | '<' | '&' | '#' | ';');
        let n: usize = rest
            .chars()
            .take(32)
            .take_while(|c| !stop(*c))
            .map(char::len_utf8)
            .sum();
        if n == 0 {
            out.push('&');
            continue;
        }
        let n = semicolon(n);
        let name = &rest[..n];
        rest = &rest[n..];
        if let Some(text) = entities().get(name) {
            out.push_str(text);
            continue;
        }
        // the longest known beginning, at least two characters: "&ampx" is "&x"
        let cuts = name.char_indices().map(|(i, _)| i).skip(2);
        match cuts
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .find_map(|i| Some((entities().get(&name[..i])?, i)))
        {
            Some((text, i)) => {
                out.push_str(text);
                out.push_str(&name[i..]);
            }
            None => {
                out.push('&');
                out.push_str(name);
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn is_ws(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\r' | b'\x0c' | b' ')
}

/// What `html.parser.HTMLParser` calls while it reads.
pub trait Handler {
    /// Whether `start` gets the attributes.
    const ATTRS: bool = false;
    /// Whether text left open at the end of the document is still handed over (Python: whether `close()` is called).
    const CLOSE: bool = true;
    fn start(&mut self, tag: &str, attrs: &Attrs);
    fn end(&mut self, tag: &str);
    /// `raw` text; references in it are decoded when `decode` is set.
    fn data(&mut self, raw: &str, decode: bool);
}

/// Name (lower case) and value of each attribute.
#[derive(Default)]
pub struct Attrs(Vec<(String, Option<String>)>);

impl Attrs {
    /// None when it is missing or has no value.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().rev().find(|(n, _)| n == name)?.1.as_deref()
    }
}

/// Feeds a whole document to the handler.
pub fn parse(raw: &str, to: &mut impl Handler) {
    let mut parser = Parser {
        raw,
        b: raw.as_bytes(),
        to,
        text_only: None,
    };
    parser.run();
}

struct Parser<'a, H> {
    raw: &'a str,
    b: &'a [u8],
    to: &'a mut H,
    /// Inside an element whose content is text only: its name, and whether references are decoded in it.
    text_only: Option<(String, bool)>,
}

/// One attribute in the source: byte ranges, the value without its quotes.
struct Attr {
    end: usize,
    name: (usize, usize),
    value: Option<(usize, usize)>,
}

impl<H: Handler> Parser<'_, H> {
    fn run(&mut self) {
        let n = self.b.len();
        let mut i = 0;
        while i < n {
            let found = match &self.text_only {
                None => self.raw[i..].find('<').map(|p| i + p),
                Some((name, _)) => self.closing_tag(name, i),
            };
            let decode = self.text_only.as_ref().is_none_or(|(_, decode)| *decode);
            let Some(j) = found else {
                if !H::CLOSE && (self.text_only.is_some() || self.ends_in_a_reference(i)) {
                    return;
                }
                return self.to.data(&self.raw[i..], decode);
            };
            if i < j {
                self.to.data(&self.raw[i..j], decode);
            }
            // an unfinished construct at the end of the input is dropped with everything after it
            match self.markup(j) {
                Some(k) => i = k,
                None => return,
            }
        }
    }

    /// The last 34 characters hold a `&` that may still be going on.
    fn ends_in_a_reference(&self, from: usize) -> bool {
        let tail = &self.raw[from.max(back(self.raw, self.raw.len(), 34))..];
        tail.rfind('&')
            .is_some_and(|at| !tail[at..].contains(['\t', '\n', '\r', '\x0c', ' ', ';']))
    }

    /// `</name` followed by white space, `/` or `>`. Nothing closes a `plaintext`.
    fn closing_tag(&self, name: &str, from: usize) -> Option<usize> {
        if name == "plaintext" {
            return None;
        }
        let len = name.len();
        (from..self.b.len()).find(|&i| {
            self.b[i..].starts_with(b"</")
                && self
                    .b
                    .get(i + 2..i + 2 + len)
                    .is_some_and(|t| t.eq_ignore_ascii_case(name.as_bytes()))
                && self
                    .b
                    .get(i + 2 + len)
                    .is_some_and(|c| is_ws(*c) || matches!(c, b'/' | b'>'))
        })
    }

    /// Handles the markup at `i` (a `<`); returns where it ends, or None when it never does.
    fn markup(&mut self, i: usize) -> Option<usize> {
        let rest = &self.b[i..];
        let letter = |at: usize| rest.get(at).is_some_and(u8::is_ascii_alphabetic);
        let until = |mark: &str, from: usize| self.raw.get(from..)?.find(mark).map(|p| from + p + mark.len());
        if letter(1) {
            return self.start_tag(i);
        }
        if rest.starts_with(b"</") {
            if rest.len() == 2 {
                if H::CLOSE {
                    self.to.data("</", false);
                }
                return None;
            }
            let close = until(">", i + 2)?;
            if !letter(2) {
                return Some(close); // `</>` or a bogus comment
            }
            let end = self.tag_end(i + 2);
            if self.b[end - 1] != b'>' {
                return None;
            }
            let name = self.raw[i + 2..self.name_end(i + 2)].to_lowercase();
            self.to.end(&name);
            self.text_only = None;
            return Some(end);
        }
        if rest.starts_with(b"<!--") {
            let long = until("-->", i + 4);
            let bang = until("--!>", i + 4);
            let first = match (long, bang) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            return first.or_else(|| {
                let abrupt = &self.b[i + 4..];
                if abrupt.starts_with(b">") {
                    Some(i + 5)
                } else if abrupt.starts_with(b"->") {
                    Some(i + 6)
                } else {
                    None
                }
            });
        }
        if rest.starts_with(b"<![CDATA[") {
            return until("]]>", i + 9);
        }
        if rest.len() >= 9 && rest[..9].eq_ignore_ascii_case(b"<!doctype") {
            return until(">", i + 9);
        }
        if rest.starts_with(b"<![") {
            return until(">", i + 3);
        }
        if rest.starts_with(b"<!") || rest.starts_with(b"<?") {
            return until(">", i + 2);
        }
        if rest.len() > 1 || H::CLOSE {
            self.to.data("<", false);
        }
        Some(i + 1)
    }

    fn name_end(&self, mut i: usize) -> usize {
        while self
            .b
            .get(i)
            .is_some_and(|c| !is_ws(*c) && !matches!(c, b'/' | b'>'))
        {
            i += 1;
        }
        i
    }

    fn skip_ws(&self, mut i: usize) -> usize {
        while self.b.get(i).is_some_and(|c| is_ws(*c)) {
            i += 1;
        }
        i
    }

    /// The attribute starting at `i`, or None when there is no attribute there.
    fn attribute(&self, i: usize) -> Option<Attr> {
        let first = *self.b.get(i)?;
        let before = self.b[i - 1];
        if is_ws(first)
            || matches!(first, b'/' | b'>')
            || !(is_ws(before) || matches!(before, b'\'' | b'"' | b'/'))
        {
            return None;
        }
        let mut name = i + 1;
        while self
            .b
            .get(name)
            .is_some_and(|c| !is_ws(*c) && !matches!(c, b'/' | b'=' | b'>'))
        {
            name += 1;
        }
        let eq = self.skip_ws(name);
        if self.b.get(eq) != Some(&b'=') {
            return Some(Attr {
                end: name,
                name: (i, name),
                value: None,
            });
        }
        let value = self.skip_ws(eq + 1);
        let (end, value) = match self.b.get(value) {
            Some(q @ (b'\'' | b'"')) => match self.b[value + 1..].iter().position(|c| c == q) {
                Some(p) => (value + p + 2, (value + 1, value + 1 + p)),
                // an unclosed quote is not a value: the regex falls back to an empty one before the last space
                None if value > eq + 1 => (value - 1, (value, value)),
                None => (name, (value, value)),
            },
            _ => {
                let mut end = value;
                while self.b.get(end).is_some_and(|c| !is_ws(*c) && *c != b'>') {
                    end += 1;
                }
                (end, (value, end))
            }
        };
        Some(Attr {
            end,
            name: (i, name),
            value: Some(value),
        })
    }

    /// `locatetagend`: the end of the tag whose name starts at `i`; the byte before it is `>` when it is complete.
    fn tag_end(&self, i: usize) -> usize {
        let gap = |mut i: usize| {
            while self.b.get(i).is_some_and(|c| is_ws(*c) || *c == b'/') {
                i += 1;
            }
            i
        };
        let mut i = gap(self.name_end(i));
        while let Some(a) = self.attribute(i) {
            i = gap(a.end);
        }
        i + usize::from(self.b.get(i) == Some(&b'>'))
    }

    fn start_tag(&mut self, i: usize) -> Option<usize> {
        let end = self.tag_end(i + 1);
        if self.b[end - 1] != b'>' {
            return None;
        }
        let gap = |mut i: usize| {
            while self
                .b
                .get(i)
                .is_some_and(|c| is_ws(*c) || (*c == b'/' && self.b.get(i + 1) != Some(&b'>')))
            {
                i += 1;
            }
            i
        };
        let name_end = self.name_end(i + 1);
        let tag = self.raw[i + 1..name_end].to_lowercase();
        let mut k = gap(name_end);
        let mut attrs = Attrs::default();
        while k < end {
            let Some(a) = self.attribute(k) else { break };
            if H::ATTRS {
                let value = a
                    .value
                    .map(|(from, to)| unescape(&self.raw[from..to]).into_owned());
                attrs.0.push((self.raw[a.name.0..a.name.1].to_lowercase(), value));
            }
            k = gap(a.end);
        }
        match strip(self.raw.get(k..end).unwrap_or("")) {
            ">" => {
                self.to.start(&tag, &attrs);
                if RAW_TEXT.contains(&tag.as_str()) || tag == "plaintext" {
                    self.text_only = Some((tag, false));
                } else if matches!(tag.as_str(), "textarea" | "title") {
                    self.text_only = Some((tag, true));
                }
            }
            "/>" => {
                self.to.start(&tag, &attrs);
                self.to.end(&tag);
            }
            _ => self.to.data(&self.raw[i..end], false),
        }
        Some(end)
    }
}

#[derive(Default)]
struct Text {
    out: String,
    skip: usize,
}

impl Handler for Text {
    fn data(&mut self, text: &str, decode: bool) {
        if self.skip > 0 {
            return;
        }
        if decode {
            self.out.push_str(&unescape(text));
        } else {
            self.out.push_str(text);
        }
    }

    fn start(&mut self, tag: &str, _: &Attrs) {
        if matches!(tag, "script" | "style") {
            self.skip += 1;
        } else if BLOCK.contains(&tag) {
            self.out.push('\n');
        }
        if tag == "li" {
            self.out.push_str("• ");
        }
    }

    fn end(&mut self, tag: &str) {
        if matches!(tag, "script" | "style") && self.skip > 0 {
            self.skip -= 1;
        } else if BLOCK.contains(&tag) {
            self.out.push('\n');
        }
    }
}

/// Plain text from HTML. `unescape_first` is for feeds that escape their HTML (Greenhouse).
pub fn html_to_text(raw: &str, unescape_first: bool) -> String {
    let raw = if unescape_first {
        unescape(raw)
    } else {
        Cow::Borrowed(raw)
    };
    let mut x = Text {
        out: String::with_capacity(raw.len()),
        skip: 0,
    };
    parse(&raw, &mut x);
    let mut out = String::with_capacity(x.out.len());
    let mut blank = false;
    for line in splitlines(&x.out) {
        let line = squeeze(line);
        if !line.is_empty() {
            out.push_str(&line);
            out.push('\n');
            blank = false;
        } else if !blank && !out.is_empty() {
            out.push('\n');
            blank = true;
        }
    }
    out.truncate(strip(&out).len()); // no line starts with a space, so only the end is trimmed
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaped_html() {
        let raw = "&lt;p&gt;Hello&lt;/p&gt;&lt;ul&gt;&lt;li&gt;C++&lt;/li&gt;&lt;/ul&gt;";
        assert_eq!(html_to_text(raw, true), "Hello\n\n• C++");
        assert_eq!(
            html_to_text("a<script>x < 1</script>b<!-- c -->d &amp e", false),
            "abd & e"
        );
    }

    #[test]
    fn references() {
        assert_eq!(
            unescape("&notit; &#128; &#x41 &ampx &unknown; & &#; &#xD800;"),
            "¬it; € A &x &unknown; & &#; \u{fffd}"
        );
    }
}
