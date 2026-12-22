//! Greenhouse job boards (`adapters/sources/ats.py: Greenhouse`). A board lists every open job, so a job missing from a
//! later fetch has closed.
//!
//! The answer is parsed while it arrives, and the description of a job we already have is skipped instead of stored:
//! one board is 42 MB, nearly all of it descriptions, and nearly all of its jobs are known.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{BufReader, Read};

use jiff::{Timestamp, civil, tz::TimeZone};
use jobpipe_core::config::Company;
use jobpipe_core::http::{FetchError, Http};
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::geo::country_from_location;
use crate::posting::Posting;

pub const NAME: &str = "greenhouse";
pub const BASE: &str = "https://boards-api.greenhouse.io";

#[derive(Default)]
pub struct Board {
    /// Every job on the board, `greenhouse:<token>:<id>`.
    pub ids: Vec<String>,
    /// The jobs not in the database yet.
    pub new: Vec<Posting>,
    /// The board broke off at a job without an id: what came before it counts, but nothing may be closed.
    pub error: Option<String>,
}

pub fn fetch(http: &Http, base: &str, c: &Company, known: &HashSet<String>) -> Result<Board, FetchError> {
    let url = format!("{base}/v1/boards/{}/jobs?content=true", c.token);
    http.get_json(&url, |body| parse(body, c, known))
}

pub fn parse(body: &mut dyn Read, c: &Company, known: &HashSet<String>) -> serde_json::Result<Board> {
    let mut board = Board::default();
    let mut de = serde_json::Deserializer::from_reader(BufReader::with_capacity(64 * 1024, body));
    Root(Ctx {
        c,
        known,
        board: &mut board,
    })
    .deserialize(&mut de)?;
    de.end()?;
    Ok(board)
}

struct Ctx<'a> {
    c: &'a Company,
    known: &'a HashSet<String>,
    board: &'a mut Board,
}

struct Root<'a>(Ctx<'a>);
struct Jobs<'a>(Ctx<'a>);
struct Job<'a, 'b>(&'b mut Ctx<'a>);

impl<'de> DeserializeSeed<'de> for Root<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Root<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a board")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut ctx = Some(self.0);
        while let Some(key) = map.next_key::<String>()? {
            match ctx.take_if(|_| key == "jobs") {
                Some(c) => map.next_value_seed(Jobs(c))?,
                None => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for Jobs<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Jobs<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a list of jobs")
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<(), A::Error> {
        while self.0.board.error.is_none() {
            if seq.next_element_seed(Job(&mut self.0))?.is_none() {
                return Ok(());
            }
        }
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for Job<'_, '_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

/// `v or None`, as text.
fn text(v: Option<Value>) -> Option<String> {
    match v? {
        Value::Null | Value::Bool(false) => None,
        Value::String(s) => Some(s).filter(|s| !s.is_empty()),
        v => Some(v.to_string()),
    }
}

impl<'de> Visitor<'de> for Job<'_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a job")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let Ctx { c, known, board } = self.0;
        let (mut id, mut have) = (None, false);
        // any JSON is taken for any field: one odd value must not cost the whole board
        let mut j = HashMap::new();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "id" => {
                    let job = match map.next_value::<Value>()? {
                        Value::String(s) => s,
                        Value::Null => "None".into(),
                        v => v.to_string(),
                    };
                    let full = format!("{NAME}:{}:{job}", c.token);
                    have = known.contains(&full);
                    id = Some(full);
                }
                // "id" comes before "content", so a known job's description is never even stored
                "content" if have => {
                    map.next_value::<IgnoredAny>()?;
                }
                "content" | "title" | "absolute_url" | "location" | "first_published" | "updated_at" => {
                    j.insert(key, map.next_value::<Value>()?);
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        // Python reads the location first and stops at one that is not an object
        let location = match j.remove("location") {
            Some(Value::Object(mut l)) => l.remove("name").filter(|n| !n.is_null()),
            l => {
                if text(l).is_some() {
                    board.error = Some("AttributeError: a job's location is not an object".into());
                    return Ok(());
                }
                None
            }
        };
        let Some(id) = id else {
            board.error = Some("KeyError: 'id'".into());
            return Ok(());
        };
        if !have {
            let location = location.map(|n| n.as_str().map_or_else(|| n.to_string(), str::to_owned));
            board.new.push(Posting {
                source: NAME.into(),
                kind: "ats".into(),
                source_job_id: id[NAME.len() + 1..].to_owned(),
                company: c.name.clone(),
                title: text(j.remove("title")).unwrap_or_default(),
                url: text(j.remove("absolute_url")).unwrap_or_default(),
                description_html: text(j.remove("content")),
                country: country_from_location(location.as_deref()).map(str::to_owned),
                location,
                posted_at: text(j.remove("first_published"))
                    .or(text(j.remove("updated_at")))
                    .and_then(|s| iso_utc(&s)),
                ..Posting::default()
            });
        }
        board.ids.push(id);
        Ok(())
    }
}

/// ISO-8601 to `2026-11-25T15:09:55Z`; without an offset it is UTC; None when it is not a date.
pub fn iso_utc(value: &str) -> Option<String> {
    let s = value.trim();
    let utc = |d: civil::DateTime| d.to_zoned_datetime(TimeZone::UTC).ok().map(|z| z.timestamp());
    let t = s
        .parse::<Timestamp>()
        .ok()
        .or_else(|| s.parse::<civil::DateTime>().ok().and_then(utc))
        .or_else(|| s.parse::<civil::Date>().ok().and_then(|d| utc(d.at(0, 0, 0, 0))))?;
    Some(t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn company() -> Company {
        Company {
            name: "IMC".into(),
            ats: NAME.into(),
            token: "imc".into(),
            priority: None,
            enabled: true,
        }
    }

    fn run(json: &str, known: &[&str]) -> serde_json::Result<Board> {
        parse(
            &mut json.as_bytes(),
            &company(),
            &known.iter().map(|s| (*s).to_owned()).collect(),
        )
    }

    #[test]
    fn a_recorded_board() {
        let raw = include_str!("../../../../tests/fixtures/sources/greenhouse_imc.json");
        let all = run(raw, &[]).unwrap();
        assert_eq!((all.ids.len(), all.new.len()), (4, 4));
        let p = &all.new[0];
        assert_eq!(p.id(), "greenhouse:imc:5036428101");
        assert_eq!(
            (p.country.as_deref(), p.posted_at.as_deref()),
            (Some("AU"), Some("2026-11-16T03:27:27Z"))
        );
        assert!(p.description_html.as_deref().unwrap().starts_with("&lt;p&gt;"));
        let some = run(raw, &["greenhouse:imc:5036428101"]).unwrap();
        assert_eq!((some.ids.len(), some.new.len()), (4, 3));
    }

    #[test]
    fn a_job_without_an_id_ends_the_board() {
        let b = run(
            r#"{"jobs": [{"id": 1, "title": "a"}, {"title": "b"}, {"id": 3}], "meta": {}}"#,
            &[],
        )
        .unwrap();
        assert_eq!((b.ids.len(), b.error.as_deref()), (1, Some("KeyError: 'id'")));
    }

    #[test]
    fn an_odd_field_costs_at_most_its_own_job() {
        let odd = r#"{"jobs": [{"id": 1, "location": "", "title": 7, "content": 5}, {"id": 2, "location": {}},
                               {"id": 3, "location": "Berlin"}, {"id": 4}]}"#;
        let b = run(odd, &[]).unwrap();
        assert_eq!((b.new.len(), b.new[0].title.as_str()), (2, "7"));
        assert!(b.error.unwrap().starts_with("AttributeError"));
    }

    #[test]
    fn broken_json_is_an_error() {
        assert!(run(r#"{"jobs": [{"id": 1}"#, &[]).is_err());
        assert!(run("[]", &[]).is_err());
        assert!(run(r#"{"jobs": []} x"#, &[]).is_err());
    }

    #[test]
    fn dates() {
        assert_eq!(
            iso_utc("2026-11-25T10:09:55-05:00").as_deref(),
            Some("2026-11-25T15:09:55Z")
        );
        assert_eq!(
            iso_utc("2026-11-25T10:09:55.7").as_deref(),
            Some("2026-11-25T10:09:55Z")
        );
        assert_eq!(iso_utc("2026-11-25").as_deref(), Some("2026-11-25T00:00:00Z"));
        assert_eq!(iso_utc("soon"), None);
    }
}
