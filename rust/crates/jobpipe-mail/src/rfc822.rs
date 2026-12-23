//! Addresses and dates as `email.utils` and `email/_parseaddr.py` of Python 3.12.16 read them.

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::Offset;
use jiff::{SignedDuration, Timestamp};
use jobpipe_core::pystr::{is_space, split};

/// Groups and comments inside each other; Python gives up on its recursion limit.
const MAX_DEPTH: usize = 200;

/// (name, address)
type Pair = (String, String);

const SPACE: &str = " \t\r\n";
const PHRASE_ENDS: &str = "()<>@,:;\"[] \t\r\n";
const ATOM_ENDS: &str = "()<>@,:;.\"[] \t\r\n";
const SPECIALS: &str = "()<>@,:;.\"[]";

struct AddrList<'a> {
    text: &'a str,
    at: usize,
    comments: Vec<String>,
    depth: usize,
}

impl AddrList<'_> {
    fn peek(&self) -> Option<char> {
        self.text[self.at..].chars().next()
    }

    fn on(&self, c: char) -> bool {
        self.peek() == Some(c)
    }

    /// The rest is not read when it is nested too deep.
    fn deeper(&mut self) -> bool {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.at = self.text.len();
        }
        self.depth <= MAX_DEPTH
    }

    fn all(mut self) -> Vec<Pair> {
        let mut out = Vec::new();
        while self.at < self.text.len() {
            let found = self.address();
            if found.is_empty() {
                out.push(Pair::default());
            }
            out.extend(found);
        }
        out
    }

    fn skip_space(&mut self) -> String {
        let mut out = String::new();
        while let Some(c) = self.peek() {
            if c == '(' {
                let comment = self.comment();
                self.comments.push(comment);
            } else if SPACE.contains(c) {
                if !matches!(c, '\r' | '\n') {
                    out.push(c);
                }
                self.at += 1;
            } else {
                break;
            }
        }
        out
    }

    fn address(&mut self) -> Vec<Pair> {
        self.comments.clear();
        self.skip_space();
        let start = self.at;
        let phrase = self.phrase();
        self.skip_space();
        let mut out = Vec::new();
        let bare = |s: &Self| phrase.first().map(|p| (s.comments.join(" "), p.clone()));
        match self.peek() {
            None => out.extend(bare(self)),
            Some('.' | '@') => {
                // read again as an address; the comments are collected twice, as in Python
                self.at = start;
                let spec = self.spec();
                out.push((self.comments.join(" "), spec));
            }
            Some(':') => {
                self.at += 1;
                while self.at < self.text.len() {
                    self.skip_space();
                    if self.on(';') {
                        self.at += 1;
                        break;
                    }
                    if self.deeper() {
                        out.extend(self.address());
                    }
                    self.depth -= 1;
                }
            }
            Some('<') => {
                let route = self.route();
                let mut name = phrase.join(" ");
                if !self.comments.is_empty() {
                    name = format!("{name} ({})", self.comments.join(" "));
                }
                out.push((name, route));
            }
            Some(c) => match bare(self) {
                Some(pair) => out.push(pair),
                None if SPECIALS.contains(c) => self.at += 1,
                None => {}
            },
        }
        self.skip_space();
        if self.on(',') {
            self.at += 1;
        }
        out
    }

    fn route(&mut self) -> String {
        self.at += 1;
        self.skip_space();
        let mut domain_next = false;
        while let Some(c) = self.peek() {
            if domain_next {
                self.domain();
                domain_next = false;
            } else {
                match c {
                    '>' => {
                        self.at += 1;
                        break;
                    }
                    '@' => {
                        self.at += 1;
                        domain_next = true;
                    }
                    ':' => self.at += 1,
                    _ => {
                        let spec = self.spec();
                        self.at += self.peek().map_or(0, char::len_utf8);
                        return spec;
                    }
                }
            }
            self.skip_space();
        }
        String::new()
    }

    fn spec(&mut self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let drop_space = |parts: &mut Vec<String>| {
            if parts.last().is_some_and(|p| p.chars().all(is_space)) {
                parts.pop();
            }
        };
        self.skip_space();
        while let Some(c) = self.peek() {
            let mut keep_space = true;
            if c == '.' {
                drop_space(&mut parts);
                parts.push(".".into());
                self.at += 1;
                keep_space = false;
            } else if c == '"' {
                let quoted = self.quoted();
                parts.push(crate::header::quote_string(&quoted));
            } else if ATOM_ENDS.contains(c) {
                drop_space(&mut parts);
                break;
            } else {
                parts.push(self.atom(ATOM_ENDS));
            }
            let space = self.skip_space();
            if keep_space && !space.is_empty() {
                parts.push(space);
            }
        }
        let local = parts.concat();
        if !self.on('@') {
            return local;
        }
        self.at += 1;
        self.skip_space();
        match self.domain() {
            d if d.is_empty() => d,
            d => format!("{local}@{d}"),
        }
    }

    fn domain(&mut self) -> String {
        let mut out = String::new();
        while let Some(c) = self.peek() {
            match c {
                ' ' | '\t' => self.at += 1,
                '(' => {
                    let comment = self.comment();
                    self.comments.push(comment);
                }
                '[' => {
                    let literal = self.delimited("]\r", false);
                    out.push_str(&format!("[{literal}]"));
                }
                '.' => {
                    self.at += 1;
                    out.push('.');
                }
                '@' => return String::new(), // `a@one.example@two.example` is no address
                c if ATOM_ENDS.contains(c) => break,
                _ => out.push_str(&self.atom(ATOM_ENDS)),
            }
        }
        out
    }

    /// From the opening character here to one of `ends`.
    fn delimited(&mut self, ends: &str, comments: bool) -> String {
        let mut out = String::new();
        let mut escaped = false;
        self.at += 1;
        while let Some(c) = self.peek() {
            if escaped {
                out.push(c);
                escaped = false;
            } else if ends.contains(c) {
                self.at += c.len_utf8();
                break;
            } else if comments && c == '(' {
                if self.deeper() {
                    out.push_str(&self.comment());
                }
                self.depth -= 1;
                continue;
            } else if c == '\\' {
                escaped = true;
            } else {
                out.push(c);
            }
            self.at += c.len_utf8();
        }
        out
    }

    fn quoted(&mut self) -> String {
        self.delimited("\"\r", false)
    }

    fn comment(&mut self) -> String {
        self.delimited(")\r", true)
    }

    fn atom(&mut self, ends: &str) -> String {
        let rest = &self.text[self.at..];
        let out = &rest[..rest.find(|c| ends.contains(c)).unwrap_or(rest.len())];
        self.at += out.len();
        out.to_owned()
    }

    fn phrase(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(c) = self.peek() {
            match c {
                c if SPACE.contains(c) => self.at += 1,
                '"' => out.push(self.quoted()),
                '(' => {
                    let comment = self.comment();
                    self.comments.push(comment);
                }
                c if PHRASE_ENDS.contains(c) => break,
                _ => out.push(self.atom(PHRASE_ENDS)),
            }
        }
        out
    }
}

/// `_iter_escaped_chars`: byte position and character, None for an escaped one.
fn unescaped(s: &str) -> impl Iterator<Item = (usize, Option<char>)> {
    let mut escape = false;
    s.char_indices().filter_map(move |(i, c)| {
        if escape {
            escape = false;
            return Some((i, None));
        }
        escape = c == '\\';
        (!escape).then_some((i, Some(c)))
    })
}

fn without_quoted_names(s: &str) -> String {
    let mut out = String::new();
    let mut start = 0;
    let mut open = None;
    for (at, c) in unescaped(s) {
        if c == Some('"') {
            match open.take() {
                None => open = Some(at),
                Some(from) => {
                    out.push_str(&s[start..from]);
                    start = at + 1;
                }
            }
        }
    }
    out + &s[start..]
}

fn parentheses_match(s: &str) -> bool {
    let mut open = 0;
    for (_, c) in unescaped(&without_quoted_names(s)) {
        match c {
            Some('(') => open += 1,
            Some(')') if open == 0 => return false,
            Some(')') => open -= 1,
            _ => {}
        }
    }
    open == 0
}

fn read(field: &str) -> Vec<Pair> {
    let list = AddrList {
        text: field,
        at: 0,
        comments: Vec::new(),
        depth: 0,
    };
    // a `[` that is still there means the address was not understood
    list.all()
        .into_iter()
        .map(|p| if p.1.contains('[') { Pair::default() } else { p })
        .collect()
}

fn checked(field: &str) -> &str {
    if parentheses_match(field) {
        field
    } else {
        "('', '')"
    }
}

/// `email.utils.parseaddr`: two empty strings when it is not exactly one address.
pub(crate) fn parse_address(field: &str) -> Pair {
    let mut found = read(checked(field));
    if found.len() == 1 {
        found.remove(0)
    } else {
        Pair::default()
    }
}

/// `email.utils.getaddresses`: one pair of empty strings when the number of addresses is not the expected one.
pub(crate) fn addresses(fields: &[String]) -> Vec<Pair> {
    let fields: Vec<&str> = fields.iter().map(|f| checked(f)).collect();
    let found = read(&fields.join(", "));
    let expected: usize = fields
        .iter()
        .map(|f| 1 + without_quoted_names(f).matches(',').count())
        .sum();
    if found.len() == expected {
        found
    } else {
        vec![Pair::default()]
    }
}

// --- dates --------------------------------------------------------------------------------------------------------

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];
const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// Python raises an `OverflowError` for the date, which nobody catches.
#[derive(Debug, PartialEq)]
pub(crate) struct Overflow;

fn month(name: &str) -> Option<i8> {
    let at = MONTHS.iter().position(|m| *m == name || m[..3] == *name)?;
    i8::try_from(at + 1).ok()
}

/// `int(s)` for ASCII text. Numbers beyond any use end up very large.
fn int(s: &str) -> Option<i128> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    let fine = digits
        .split('_')
        .all(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
    let digits = digits.replace('_', "");
    if !fine || digits.len() > 4300 {
        return None;
    }
    let n = digits.parse::<i128>().unwrap_or(i128::MAX / 1_000_000);
    Some(if s.starts_with('-') { -n } else { n })
}

/// (year, month, day, hour, minute, second) and the offset in seconds.
type Fields = ([i128; 6], Option<i128>);

fn date_fields(text: &str) -> Option<Fields> {
    let mut data: Vec<&str> = split(text).collect();
    let first = *data.first()?;
    if first.ends_with(',') || DAYS.contains(&first.to_lowercase().as_str()) {
        data.remove(0);
    } else if let Some((_, day)) = first.rsplit_once(',') {
        data[0] = day;
    }
    if data.len() == 3 {
        let stuff: Vec<&str> = data[0].split('-').collect();
        if stuff.len() == 3 {
            data.splice(0..1, stuff);
        }
    }
    if data.len() == 4 {
        let s = data[3];
        match s.find('+').or_else(|| s.find('-')).filter(|i| *i > 0) {
            Some(i) => {
                data[3] = &s[..i];
                data.push(&s[i..]);
            }
            None => data.push(""),
        }
    }
    let [mut day, mon, mut year, mut time, mut zone] = *data.get(..5)?.first_chunk()?;
    if day.is_empty() || mon.is_empty() || year.is_empty() {
        return None;
    }
    let number = match month(&mon.to_lowercase()) {
        Some(m) => m,
        None => {
            let m = month(&day.to_lowercase())?;
            day = mon;
            m
        }
    };
    day = day.strip_suffix(',').unwrap_or(day);
    if year.find(':').is_some_and(|i| i > 0) {
        (year, time) = (time, year);
    }
    year = year.strip_suffix(',').unwrap_or(year);
    if !year.chars().next()?.is_ascii_digit() {
        (year, zone) = (zone, year);
    }
    time = time.strip_suffix(',').unwrap_or(time);
    let mut parts: Vec<&str> = time.split(':').collect();
    if parts.len() == 1 && time.contains('.') {
        parts = time.split('.').collect();
    }
    let (hour, minute, second) = match parts[..] {
        [h, m] => (h, m, "0"),
        [h, m, s] => (h, m, s),
        _ => return None,
    };
    let mut year = int(year)?;
    let rest = [int(day)?, int(hour)?, int(minute)?, int(second)?];
    if year < 100 {
        year += if year > 68 { 1900 } else { 2000 };
    }
    let zone = zone.to_uppercase();
    let offset = match zone.as_str() {
        "UT" | "UTC" | "GMT" | "Z" => Some(0),
        "AST" | "EDT" => Some(-400),
        "ADT" => Some(-300),
        "EST" | "CDT" => Some(-500),
        "CST" | "MDT" => Some(-600),
        "MST" | "PDT" => Some(-700),
        "PST" => Some(-800),
        z => int(z).filter(|n| *n != 0 || !z.starts_with('-')),
    };
    let offset = offset.map(|n| n.signum() * (n.abs() / 100 * 3600 + n.abs() % 100 * 60));
    Some(([year, number.into(), rest[0], rest[1], rest[2], rest[3]], offset))
}

/// `parsedate_to_datetime` of a `Date` header, in UTC. A date without a zone is UTC. None when it is no date.
pub(crate) fn date(text: &str) -> Result<Option<DateTime>, Overflow> {
    let Some((fields, offset)) = date_fields(text) else {
        return Ok(None);
    };
    let offset = offset.unwrap_or(0);
    if offset.div_euclid(86400).abs() > 999_999_999 {
        return Err(Overflow);
    }
    if offset.abs() >= 86400 {
        return Ok(None);
    }
    if fields.iter().any(|f| i32::try_from(*f).is_err()) {
        return Err(Overflow);
    }
    let small = |i: usize| i8::try_from(fields[i]).ok();
    let civil = || {
        let year = i16::try_from(fields[0]).ok().filter(|y| (1..=9999).contains(y))?;
        let day = Date::new(year, small(1)?, small(2)?).ok()?;
        Some(DateTime::from_parts(
            day,
            Time::new(small(3)?, small(4)?, small(5)?, 0).ok()?,
        ))
    };
    let Some(civil) = civil() else { return Ok(None) };
    // jiff's timestamps end a day before Python's do, its civil dates do not
    let utc = i64::try_from(offset)
        .ok()
        .and_then(|o| civil.checked_sub(SignedDuration::from_secs(o)).ok());
    utc.filter(|t| (1..=9999).contains(&t.year()))
        .map(Some)
        .ok_or(Overflow)
}

pub(crate) fn utc(t: Timestamp) -> DateTime {
    Offset::UTC.to_datetime(t)
}

/// `2026-12-01T10:00:00Z`: without a fraction, unlike the other timestamps of the database.
pub(crate) fn iso(utc: DateTime) -> String {
    utc.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// `Tue, 01 Dec 2026 10:00:00 +0000`
pub(crate) fn format_date(utc: DateTime, zone: &str) -> String {
    format!("{} {zone}", utc.strftime("%a, %d %b %Y %H:%M:%S"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_come_in_many_shapes() {
        let read = |s: &str| date(s).map(|d| d.map(iso));
        let ok = |s: &str| Ok(Some(s.to_owned()));
        assert_eq!(read("Tue, 1 Dec 2026 10:00:00 +0500"), ok("2026-12-01T05:00:00Z"));
        assert_eq!(read("01-Dec-26 10:00 EST"), ok("2026-12-01T15:00:00Z"));
        assert_eq!(read("Dec 1, 2026 10.30 MSK"), ok("2026-12-01T10:30:00Z"));
        assert_eq!(read("yesterday"), Ok(None));
        assert_eq!(read("31 Feb 2026 10:00:00 +0000"), Ok(None));
        assert_eq!(read("1 Dec 99999999999 10:00:00 +0000"), Err(Overflow));
    }
}
