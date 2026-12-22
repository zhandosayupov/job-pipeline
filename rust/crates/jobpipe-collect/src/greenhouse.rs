//! Greenhouse job boards (`adapters/sources/ats.py: Greenhouse`). A board lists every open job, so a job missing from a
//! later fetch has closed.
//!
//! The answer is parsed while it arrives, and the description of a job we already have is skipped instead of stored:
//! one board is 42 MB, nearly all of it descriptions, and nearly all of its jobs are known.

use std::collections::HashSet;
use std::fmt;
use std::io::{BufReader, Read};

use jobpipe_core::config::Company;
use jobpipe_core::http::{FetchError, Http};
use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::geo::country_from_location;
use crate::posting::Posting;
use crate::source::iso_utc;

pub const NAME: &str = "greenhouse";

#[derive(Default)]
pub struct Board {
    /// The jobs in the database already, `greenhouse:<token>:<id>`.
    pub known: Vec<String>,
    /// The jobs not in the database yet.
    pub new: Vec<Posting>,
    /// The board broke off at a job without an id: what came before it counts, but nothing may be closed.
    pub error: Option<String>,
}

pub fn fetch(http: &Http, c: &Company, known: &HashSet<String>) -> Result<Board, FetchError> {
    let url = format!("https://boards-api.greenhouse.io/v1/boards/{}/jobs", c.token);
    http.get_json(&url, &[("content", "true")], |body| parse(body, c, known))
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

#[derive(Deserialize)]
struct Location {
    name: Option<String>,
}

impl<'de> Visitor<'de> for Job<'_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a job")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let Ctx { c, known, board } = self.0;
        let (mut id, mut have) = (None, false);
        let (mut title, mut url, mut content) = (None::<String>, None::<String>, None::<String>);
        let (mut location, mut published, mut updated) = (None::<Location>, None::<String>, None::<String>);
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "id" => {
                    let job = match map.next_value::<Value>()? {
                        Value::String(s) => s,
                        Value::Number(n) => n.to_string(),
                        _ => return Err(A::Error::custom("a job id is a number or a string")),
                    };
                    let full = format!("{NAME}:{}:{job}", c.token);
                    have = known.contains(&full);
                    id = Some(full);
                }
                // "id" comes before "content", so a known job's description is never even stored
                "content" if !have => content = map.next_value()?,
                "title" => title = map.next_value()?,
                "absolute_url" => url = map.next_value()?,
                "location" => location = map.next_value()?,
                "first_published" => published = map.next_value()?,
                "updated_at" => updated = map.next_value()?,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        let Some(id) = id else {
            board.error = Some("KeyError: 'id'".into());
            return Ok(());
        };
        if have {
            board.known.push(id);
        } else {
            let location = location.and_then(|l| l.name);
            board.new.push(Posting {
                source: NAME.into(),
                kind: "ats".into(),
                source_job_id: id[NAME.len() + 1..].to_owned(),
                company: c.name.clone(),
                title: title.unwrap_or_default(),
                url: url.unwrap_or_default(),
                description_html: content,
                country: country_from_location(location.as_deref()).map(str::to_owned),
                location,
                posted_at: published
                    .filter(|s| !s.is_empty())
                    .or(updated)
                    .and_then(|s| iso_utc(&Value::String(s))),
                ..Posting::default()
            });
        }
        Ok(())
    }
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
        assert_eq!((all.known.len(), all.new.len()), (0, 4));
        let p = &all.new[0];
        assert_eq!(p.id(), "greenhouse:imc:5036428101");
        assert_eq!(
            (p.country.as_deref(), p.posted_at.as_deref()),
            (Some("AU"), Some("2026-11-16T03:27:27Z"))
        );
        assert!(p.description_html.as_deref().unwrap().starts_with("&lt;p&gt;"));
        let some = run(raw, &["greenhouse:imc:5036428101"]).unwrap();
        assert_eq!((some.known.len(), some.new.len()), (1, 3));
    }

    #[test]
    fn a_job_without_an_id_ends_the_board() {
        let b = run(
            r#"{"jobs": [{"id": 1, "title": "a"}, {"title": "b"}, {"id": 3}], "meta": {}}"#,
            &[],
        )
        .unwrap();
        assert_eq!((b.new.len(), b.error.as_deref()), (1, Some("KeyError: 'id'")));
    }

    #[test]
    fn broken_json_is_an_error() {
        assert!(run(r#"{"jobs": [{"id": 1}"#, &[]).is_err());
        assert!(run("[]", &[]).is_err());
        assert!(run(r#"{"jobs": []} x"#, &[]).is_err());
    }
}
