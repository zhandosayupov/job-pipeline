//! The answers of the Python code (`tools/rust_golden_mail.py`). `JOBPIPE_GOLDEN=/path cargo test` checks another file.

#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::path::PathBuf;

use jiff::{SignedDuration, Timestamp};
use jobpipe_mail::calendar::{self, Event, SlotRules};
use jobpipe_mail::imap::parse_list;
use jobpipe_mail::mail::{
    Reply, Stamp, build_reply, links_of, parse_email, security_code, strip_quoted, strip_tracking,
};
use jobpipe_mail::message::InMessage;
use jobpipe_mail::smtp::{Application, build_application};
use jobpipe_mail::triage::{self, Triage, TriageOut};
use jobpipe_services::llm::parse;
use serde_json::{Map, Value, json};

const NOW: &str = "2026-12-07T05:30:00Z";

fn golden(key: &str) -> Vec<Value> {
    let path = std::env::var_os("JOBPIPE_GOLDEN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../tests/fixtures/rust_golden_mail.json")
        });
    let text = std::fs::read_to_string(path).unwrap();
    let mut all: Value = serde_json::from_str(&text).unwrap();
    serde_json::from_value(all[key].take()).unwrap()
}

fn now() -> Timestamp {
    at(NOW)
}

fn at(t: &str) -> Timestamp {
    t.parse().unwrap()
}

/// One character per byte.
fn raw(v: &Value) -> Vec<u8> {
    v.as_str()
        .unwrap()
        .chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap())
        .collect()
}

/// Prints where the first few answers begin to differ and fails at the end, so one run shows more than one of them.
struct Diff(usize, usize);

impl Diff {
    fn check(&mut self, case: &Value, got: Value, want: Value) {
        self.1 += 1;
        if got == want {
            return;
        }
        self.0 += 1;
        if self.0 <= 8 {
            let text = |v: &Value| v.to_string().chars().collect::<Vec<_>>();
            let (got, want, case) = (text(&got), text(&want), text(case));
            let at = got
                .iter()
                .zip(&want)
                .take_while(|(a, b)| a == b)
                .count()
                .saturating_sub(60);
            let part = |v: &[char], from: usize| v.iter().skip(from).take(300).collect::<String>();
            println!(
                "--- {}\n got {}\nwant {}",
                part(&case, 0),
                part(&got, at),
                part(&want, at)
            );
        }
    }

    fn done(self) {
        println!("{} cases", self.1);
        assert!(self.1 > 0 && self.0 == 0, "{} of {} differ", self.0, self.1);
    }
}

/// Without what is empty, as the tool writes it.
fn compact(v: Value) -> Value {
    let empty = |v: &Value| match v {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    };
    match v {
        Value::Object(m) => Value::Object(m.into_iter().filter(|(_, v)| !empty(v)).collect::<Map<_, _>>()),
        v => v,
    }
}

#[test]
fn mail() {
    let mut d = Diff(0, 0);
    for case in golden("mail") {
        let got = parse_email(&raw(&case["raw"]), None, 400, now()).map_or(Value::Null, |m| {
            compact(json!({
                "ext_id": m.ext_id, "ts": m.ts, "from_addr": m.from_addr, "from_name": m.from_name, "to": m.to,
                "subject": m.subject, "text": m.text, "links": m.links, "in_reply_to": m.in_reply_to,
                "references": m.references, "invites": m.invites, "auto": m.auto,
            }))
        });
        d.check(&case["raw"], got, case["want"].clone());
    }
    d.done();
}

fn stamp() -> Stamp {
    Stamp {
        now: now(),
        id: "176500000000.77.1234567890".into(),
        boundary: "===============0123456789012345678==".into(),
    }
}

fn s<'a>(case: &'a Value, key: &str) -> &'a str {
    case[key].as_str().unwrap()
}

fn latin(raw: &[u8]) -> Value {
    raw.iter().map(|b| char::from(*b)).collect::<String>().into()
}

fn of<T: serde::de::DeserializeOwned>(v: &Value) -> T {
    serde_json::from_value(v.clone()).unwrap()
}

#[test]
fn replies() {
    let mut d = Diff(0, 0);
    for case in golden("replies") {
        let references: Vec<String> = of(&case["references"]);
        let reply = Reply {
            from_name: s(&case, "from_name"),
            from_addr: s(&case, "from_addr"),
            to_addr: s(&case, "to_addr"),
            subject: s(&case, "subject"),
            body: s(&case, "body"),
            in_reply_to: case["in_reply_to"].as_str(),
            references: &references,
        };
        let got = build_reply(&reply, &stamp()).map_or(Value::Null, |raw| latin(&raw));
        d.check(&case, got, case["want"].clone());
    }
    d.done();
}

#[test]
fn applications() {
    let mut d = Diff(0, 0);
    for case in golden("applications") {
        let application = Application {
            from_name: s(&case, "from_name"),
            from_addr: s(&case, "from_addr"),
            to_addr: s(&case, "to_addr"),
            subject: s(&case, "subject"),
            body: s(&case, "body"),
            pdf: &raw(&case["pdf"]),
            pdf_name: s(&case, "pdf_name"),
        };
        // Python refuses an address in other letters when it sends, this version too
        let got = build_application(&application, &stamp()).ok();
        let got = got.filter(|o| o.from.is_ascii() && o.to.iter().all(|t| t.is_ascii()));
        let got = got.map_or(
            Value::Null,
            |o| json!({"from": o.from, "to": o.to, "raw": latin(&o.raw)}),
        );
        d.check(&case, got, case["want"].clone());
    }
    d.done();
}

#[test]
fn security_codes() {
    let mut d = Diff(0, 0);
    for case in golden("codes") {
        d.check(
            &case,
            json!(security_code(&raw(&case["raw"]), now()).unwrap()),
            case["want"].clone(),
        );
    }
    d.done();
}

#[test]
fn quotes_tracking_and_links() {
    let mut d = Diff(0, 0);
    for case in golden("texts") {
        let got = json!([
            strip_quoted(s(&case, "text")),
            strip_tracking(s(&case, "text")),
            links_of(s(&case, "html"))
        ]);
        d.check(
            &case,
            got,
            json!([case["quoted"], case["tracked"], case["links"]]),
        );
    }
    d.done();
}

#[test]
fn folders() {
    let mut d = Diff(0, 0);
    for case in golden("folders") {
        let lines: Vec<String> = of(&case["lines"]);
        d.check(&case, json!(parse_list(&lines)), case["want"].clone());
    }
    d.done();
}

fn seconds(t: Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[test]
fn invitations() {
    let mut d = Diff(0, 0);
    for case in golden("ics") {
        let got = calendar::parse_ics(s(&case, "ics"), s(&case, "tz")).map_or(Value::Null, |events| {
            let event = |e: &Event| {
                json!([
                    seconds(e.start),
                    seconds(e.end),
                    e.summary,
                    e.location,
                    e.url,
                    e.uid
                ])
            };
            events.iter().map(event).collect()
        });
        let since = at(s(&case, "since"));
        let until = since + SignedDuration::from_hours(24 * 40);
        let busy = calendar::busy_times(s(&case, "ics"), s(&case, "tz"), since, until);
        let busy = busy.map_or(Value::Null, |events| {
            let event = |e: &Event| json!([seconds(e.start), seconds(e.end), e.uid]);
            events.iter().map(event).collect()
        });
        d.check(&case, json!([got, busy]), json!([case["want"], case["busy"]]));
    }
    d.done();
}

#[test]
fn slots() {
    let mut d = Diff(0, 0);
    for case in golden("slots") {
        let busy: Vec<(String, String)> = of(&case["busy"]);
        let busy: Vec<Event> = busy
            .into_iter()
            .map(|(start, end)| Event {
                start: at(&start),
                end: at(&end),
                summary: String::new(),
                location: String::new(),
                url: String::new(),
                uid: String::new(),
            })
            .collect();
        let (tz, country) = (s(&case, "tz"), case["country"].as_str());
        let rules = SlotRules::default();
        let free = calendar::free_slots(
            &busy,
            at(s(&case, "now")),
            tz,
            calendar::country_tz(country),
            &rules,
        )
        .unwrap();
        let lines = calendar::format_slots(&free, tz, country, s(&case, "lang"), rules.length_min).unwrap();
        let free: Vec<String> = free.into_iter().map(seconds).collect();
        d.check(&case, json!([free, lines]), json!([case["want"], case["lines"]]));
    }
    d.done();
}

#[test]
fn booking_pages() {
    let mut d = Diff(0, 0);
    for case in golden("booking") {
        let links: Vec<(String, String)> = of(&case["links"]);
        d.check(
            &case,
            json!(calendar::booking_links(s(&case, "text"), &links)),
            case["want"].clone(),
        );
    }
    d.done();
}

#[test]
fn triage_of_messages() {
    let shown = |t: Triage| json!([t.category, t.by, t.questions, t.topics, t.summary]);
    let list = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
    let (alerts, ats) = (list(&["hh.kz", "HH.ru"]), list(&["greenhouse-mail.io"]));
    let ignore = list(&["news.example", "friend@example.com"]);
    let senders = triage::Senders {
        ats_domains: &ats,
        alert_senders: &alerts,
        ignore: &ignore,
    };
    let mut d = Diff(0, 0);
    for case in golden("triage") {
        let m = &case["m"];
        let m = InMessage {
            from_addr: s(m, "from_addr").into(),
            subject: s(m, "subject").into(),
            text: s(m, "text").into(),
            links: of(&m["links"]),
            auto: of(&m["auto"]),
            ..InMessage::default()
        };
        let llm = match parse::<TriageOut>(&case["answer"].to_string()) {
            Ok(out) => shown(triage::check_llm(out, &m)),
            Err(e) => json!(e),
        };
        let rules = triage::by_rules(&m, &alerts).map(shown);
        let got = json!([
            triage::is_job_related(&m, &senders, false),
            rules,
            shown(triage::fallback(&m)),
            llm
        ]);
        d.check(
            &case,
            got,
            json!([case["related"], case["rules"], case["fallback"], case["llm"]]),
        );
    }
    d.done();
}
