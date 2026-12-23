//! What a source is (`adapters/sources/base.py`): units (one board per company, one channel, ...), each of which may
//! fail alone. The postings of a unit go to the collector as soon as the unit is done.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::Read;

use jiff::{Timestamp, civil, tz::TimeZone};
use jobpipe_core::Result;
use jobpipe_core::config::Company;
use jobpipe_core::http::{FetchError, Http};
use jobpipe_core::pyjson::dumps;
use jobpipe_core::pystr::{forward, head, strip};
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};

use crate::posting::Posting;

/// Why a unit stopped. What it had read before that is still used.
#[derive(Debug)]
pub enum UnitError {
    Blocked(String),
    Failed(String),
}

impl UnitError {
    pub fn into_text(self) -> String {
        match self {
            Self::Blocked(e) | Self::Failed(e) => e,
        }
    }
}

impl From<FetchError> for UnitError {
    fn from(e: FetchError) -> Self {
        match e {
            FetchError::Blocked(e) => Self::Blocked(e),
            FetchError::Failed(e) => Self::Failed(e),
        }
    }
}

pub type UnitResult<T = ()> = std::result::Result<T, UnitError>;

pub fn failed<T>(text: impl Into<String>) -> UnitResult<T> {
    Err(UnitError::Failed(text.into()))
}

/// What one unit found.
#[derive(Default)]
pub struct Unit {
    /// Jobs we already have: they only get `last_seen`.
    pub known: Vec<String>,
    pub new: Vec<Posting>,
    /// Every job id currently on a board that lists all of them: the others have closed.
    pub complete: Option<(String, HashSet<String>)>,
    pub cursors: Vec<(String, String)>,
}

#[derive(Default)]
pub struct Outcome {
    pub fetched: usize,
    pub units_ok: usize,
    pub blocked: Vec<String>,
    pub errors: Vec<String>,
    pub complete: Vec<(String, HashSet<String>)>,
}

impl Outcome {
    pub fn status(&self) -> &'static str {
        match (self.blocked.is_empty(), self.errors.is_empty()) {
            (true, true) => "ok",
            _ if self.units_ok > 0 => "partial",
            (false, true) => "blocked",
            _ => "error",
        }
    }
}

type KnownIds<'a> = dyn Fn(&str) -> Result<HashSet<String>> + 'a;
type Sink<'a> = dyn FnMut(Vec<String>, Vec<Posting>) -> Result<()> + 'a;

pub struct Ctx<'a> {
    pub http: &'a Http<'a>,
    pub params: &'a Map<String, Value>,
    /// The companies of this job-board host.
    pub companies: Vec<&'a Company>,
    /// Read and updated by the source.
    pub cursors: BTreeMap<String, String>,
    /// The ids in the database that start with `<unit>:`.
    pub known: &'a KnownIds<'a>,
    pub sink: &'a mut Sink<'a>,
    pub out: Outcome,
}

impl Ctx<'_> {
    pub fn unit(&mut self, name: &str, read: impl FnOnce(&mut Unit) -> UnitResult) -> Result<()> {
        let mut unit = Unit::default();
        match read(&mut unit) {
            Ok(()) => self.out.units_ok += 1,
            Err(UnitError::Blocked(e)) => self.out.blocked.push(format!("{name}: {e}")),
            Err(UnitError::Failed(e)) => self.out.errors.push(format!("{name}: {e}")),
        }
        self.out.complete.extend(unit.complete);
        self.cursors.extend(unit.cursors);
        for p in &mut unit.new {
            trim_description(&mut p.description);
        }
        self.out.fetched += unit.known.len() + unit.new.len();
        (self.sink)(unit.known, unit.new)
    }

    /// A text list from sources.yaml.
    pub fn list(&self, key: &str, default: &[&str]) -> Vec<String> {
        match self.params.get(key) {
            Some(Value::Array(v)) => v.iter().map(py_str).collect(),
            _ => default.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    pub fn number(&self, key: &str, default: u64) -> u64 {
        self.params.get(key).and_then(Value::as_u64).unwrap_or(default)
    }
}

const HEAD_CHARS: usize = 8000;
const TAIL_CHARS: usize = 4000;

/// The start and the end of a long description: visa and remote statements often sit in the closing section.
fn trim_description(text: &mut String) {
    if text.len() <= HEAD_CHARS + TAIL_CHARS {
        return;
    }
    let n = text.chars().count();
    if n > HEAD_CHARS + TAIL_CHARS {
        let tail = forward(text, 0, n - TAIL_CHARS);
        *text = format!("{}\n…\n{}", head(text, HEAD_CHARS), &text[tail..]);
    }
}

// --- JSON as Python reads it ---------------------------------------------------------------------------------

/// `str(v)` for what the answers hold.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => dumps(other),
    }
}

/// `int(v)`, or the default when it is not there.
pub fn integer(v: Option<&Value>, default: u64) -> UnitResult<u64> {
    let number = match v {
        None => return Ok(default),
        Some(Value::String(s)) => strip(s).parse().ok(),
        Some(v) => v.as_u64(),
    };
    number.map_or_else(
        || {
            failed(format!(
                "ValueError: not a number: {}",
                v.map(py_str).unwrap_or_default()
            ))
        },
        Ok,
    )
}

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `v.get(key) or None`.
pub fn some<'v>(v: &'v Value, key: &str) -> Option<&'v Value> {
    v.get(key).filter(|x| truthy(x))
}

/// `v.get(key) or None`, as text.
pub fn text(v: &Value, key: &str) -> Option<String> {
    some(v, key).map(py_str)
}

/// `v.get(key)`, as text: an empty string stays one.
pub fn text_or_null(v: &Value, key: &str) -> Option<String> {
    v.get(key).filter(|x| !x.is_null()).map(py_str)
}

/// `v.get(key, "")` inside an f-string.
pub fn shown(v: &Value, key: &str) -> String {
    v.get(key).map(py_str).unwrap_or_default()
}

/// `v[key]`, as text.
pub fn must(v: &Value, key: &str) -> UnitResult<String> {
    v.get(key)
        .map(py_str)
        .map_or_else(|| failed(format!("KeyError: '{key}'")), Ok)
}

/// `for x in v.get(key, [])`.
pub fn items<'v>(v: &'v Value, key: &str) -> UnitResult<&'v [Value]> {
    match v.get(key) {
        None if v.is_object() => Ok(&[]),
        Some(Value::Array(a)) => Ok(a),
        _ => failed(format!("TypeError: {key:?} is not a list")),
    }
}

/// `v.get(key) or []`.
pub fn items_or_none<'v>(v: &'v Value, key: &str) -> &'v [Value] {
    v.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// The first `n` hexadecimal digits of the SHA-1: names, not security.
pub fn sha1_hex(s: &str, n: usize) -> String {
    let mut out: String = Sha1::digest(s).iter().map(|b| format!("{b:02x}")).collect();
    out.truncate(n);
    out
}

pub fn short_hash(s: &str) -> String {
    sha1_hex(s, 16)
}

/// The jobs of a board one by one, so that only one is in memory: the list under `key`, or the answer itself. The
/// first error ends it, and the rest of the answer is only checked to be JSON.
pub fn each_item(
    body: &mut dyn Read,
    key: Option<&str>,
    each: &mut dyn FnMut(Value) -> UnitResult,
) -> serde_json::Result<UnitResult> {
    let mut de = serde_json::Deserializer::from_reader(std::io::BufReader::with_capacity(64 * 1024, body));
    let mut result = Ok(());
    Items {
        key,
        each,
        result: &mut result,
    }
    .deserialize(&mut de)?;
    de.end()?;
    Ok(result)
}

struct Items<'a> {
    key: Option<&'a str>,
    each: &'a mut dyn FnMut(Value) -> UnitResult,
    result: &'a mut UnitResult,
}

impl<'de> DeserializeSeed<'de> for Items<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<(), D::Error> {
        if self.key.is_some() {
            d.deserialize_map(self)
        } else {
            d.deserialize_seq(self)
        }
    }
}

impl<'de> Visitor<'de> for Items<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a list of jobs")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        while let Some(key) = map.next_key::<String>()? {
            if Some(key.as_str()) == self.key {
                map.next_value_seed(Items {
                    key: None,
                    each: &mut *self.each,
                    result: &mut *self.result,
                })?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
        while self.result.is_ok() {
            match seq.next_element()? {
                Some(v) => *self.result = (self.each)(v),
                None => return Ok(()),
            }
        }
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

// --- dates ---------------------------------------------------------------------------------------------------

/// ISO-8601, RFC 822, `November 25, 2026`, unix seconds or milliseconds to `2026-11-25T15:09:55Z`. Without an offset
/// it is UTC. None when it is not a date.
pub fn iso_utc(value: &Value) -> Option<String> {
    let t = match value {
        Value::String(s) => parse_date(strip(s))?,
        Value::Number(n) => {
            let n = n.as_f64()?;
            let secs = if n > 1e11 { n / 1000.0 } else { n };
            Timestamp::from_second(secs.floor() as i64).ok()?
        }
        _ => return None,
    };
    Some(t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
}

fn parse_date(s: &str) -> Option<Timestamp> {
    let utc = |d: civil::DateTime| d.to_zoned_datetime(TimeZone::UTC).ok().map(|z| z.timestamp());
    let midnight = |d: civil::Date| utc(d.at(0, 0, 0, 0));
    let rfc822 = |s: &str| {
        let parser = jiff::fmt::rfc2822::DateTimeParser::new().relaxed_weekday(true);
        parser.parse_timestamp(s).ok()
    };
    if !s.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return None;
    }
    s.parse::<Timestamp>()
        .ok()
        .or_else(|| s.parse::<civil::DateTime>().ok().and_then(utc))
        .or_else(|| s.parse::<civil::Date>().ok().and_then(midnight))
        .or_else(|| rfc822(s))
        .or_else(|| rfc822(&format!("{s} +0000")))
        .or_else(|| civil::Date::strptime("%B %d, %Y", s).ok().and_then(midnight))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_list_is_read_item_by_item() {
        let read = |body: &str, key| {
            let mut got = Vec::new();
            let r = each_item(&mut body.as_bytes(), key, &mut |v| {
                got.push(v["id"].as_i64());
                must(&v, "id").map(|_| ())
            });
            (r.map(|r| r.is_ok()).map_err(|_| ()), got)
        };
        assert_eq!(
            read(r#"{"a": [1], "jobs": [{"id": 1}, {"id": 2}]}"#, Some("jobs")),
            (Ok(true), vec![Some(1), Some(2)])
        );
        assert_eq!(
            read(r#"[{"id": 1}, {}, {"id": 3}]"#, None),
            (Ok(false), vec![Some(1), None])
        );
        assert_eq!(read(r#"{"jobs": [{"id": 1}"#, Some("jobs")).0, Err(()));
        assert_eq!(read("{}", Some("jobs")), (Ok(true), vec![]));
        assert_eq!(read("[]", Some("jobs")).0, Err(()));
    }

    #[test]
    fn a_long_text_keeps_both_ends() {
        let mut s = "я".repeat(12_000);
        trim_description(&mut s);
        assert_eq!(s.chars().count(), 12_000);
        s.push('.');
        trim_description(&mut s);
        assert_eq!(s.chars().count(), 12_003);
        assert!(s.ends_with("я.") && s.contains("\n…\n"));
    }

    #[test]
    fn dates() {
        for (value, want) in [
            (json!("2026-11-25T10:09:55-05:00"), Some("2026-11-25T15:09:55Z")),
            (json!("2026-11-25T10:09:55.7"), Some("2026-11-25T10:09:55Z")),
            (json!("2026-11-25"), Some("2026-11-25T00:00:00Z")),
            (
                json!("Wed, 25 Nov 2026 10:09:55 GMT"),
                Some("2026-11-25T10:09:55Z"),
            ),
            (json!("November 5, 2026"), Some("2026-11-05T00:00:00Z")),
            (json!(1_795_600_000), Some("2026-11-25T09:46:40Z")),
            (json!(1_795_600_000_999_i64), Some("2026-11-25T09:46:40Z")),
            (json!("soon"), None),
            (json!(""), None),
            (json!(null), None),
        ] {
            assert_eq!(iso_utc(&value).as_deref(), want, "{value}");
        }
    }
}
