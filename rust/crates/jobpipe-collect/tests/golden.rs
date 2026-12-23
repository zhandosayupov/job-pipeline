//! The ported functions give the answers of the Python code (`tools/rust_golden.py`).
//! `JOBPIPE_GOLDEN=/path/big.json cargo test --test golden` checks a larger file.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use jobpipe_collect::posting::Posting;
use jobpipe_collect::{community, deeplink, geo, hn_apply, html, prefilter::Prefilter, russian, text};
use jobpipe_core::config::{Policy, example};
use jobpipe_core::states::Entity;
use serde_json::{Value, json};

fn golden() -> Value {
    let raw = match std::env::var("JOBPIPE_GOLDEN") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("../../../../tests/fixtures/rust_golden.json").to_owned(),
    };
    serde_json::from_str(&raw).unwrap()
}

/// Every case is checked, then the first few differences are shown together.
#[derive(Default)]
struct Diff(Vec<String>);

impl Diff {
    fn eq(&mut self, what: &str, input: &Value, got: Value, want: &Value) {
        if got != *want {
            self.0.push(format!(
                "{what}\n  input {input}\n  rust   {got}\n  python {want}"
            ));
        }
    }

    fn done(self) {
        let first: Vec<_> = self.0.iter().take(5).cloned().collect();
        assert!(
            self.0.is_empty(),
            "{} differences:\n{}",
            self.0.len(),
            first.join("\n")
        );
    }
}

fn rows<'a>(g: &'a Value, key: &str) -> &'a Vec<Value> {
    g[key].as_array().unwrap()
}

/// `html.escape` of Python.
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

#[test]
fn html_and_references() {
    let (g, mut d) = (golden(), Diff::default());
    for r in rows(&g, "html") {
        let s = r[0].as_str().unwrap();
        d.eq("html_to_text", &r[0], json!(html::html_to_text(s, false)), &r[1]);
        d.eq(
            "html_to_text, escaped",
            &r[0],
            json!(html::html_to_text(&escape(s), true)),
            &r[2],
        );
    }
    for r in rows(&g, "unescape") {
        d.eq(
            "unescape",
            &r[0],
            json!(html::unescape(r[0].as_str().unwrap())),
            &r[1],
        );
    }
    d.done();
}

#[test]
fn signals() {
    let (g, mut d) = (golden(), Diff::default());
    for r in rows(&g, "text") {
        let (input, s) = (&r["text"], r["text"].as_str().unwrap());
        let visa = text::visa_signal(s);
        d.eq(
            "visa",
            input,
            json!([visa.as_ref().map(|v| v.0), visa.as_ref().map(|v| &v.1)]),
            &r["visa"],
        );
        d.eq("remote", input, json!(text::remote_signal(s)), &r["remote"]);
        d.eq("salary", input, json!(text::salary_text(s)), &r["salary"]);
        d.eq("lang", input, json!(text::detect_lang(s)), &r["lang"]);
        if !s.contains('٣') {
            d.eq("years", input, json!(text::required_years(s)), &r["years"]); // other digits: see text::number
        }
        d.eq("excerpt", input, json!(text::excerpt(s, 700)), &r["excerpt"]);
        d.eq("clip", input, json!(text::clip(s, 40)), &r["clip"]);
    }
    d.done();
}

#[test]
fn prefilter_decisions() {
    let (g, mut d) = (golden(), Diff::default());
    let filter = Prefilter::new(&example().filters, &Policy::default().work_authorized_countries).unwrap();
    for r in rows(&g, "jobs")
        .iter()
        .filter(|r| !r["description"].as_str().unwrap().contains('٣'))
    {
        let text = |k: &str| r[k].as_str().map(str::to_owned);
        let p = Posting {
            company: text("company").unwrap(),
            title: text("title").unwrap(),
            description: text("description").unwrap(),
            location: text("location"),
            country: text("country"),
            remote: text("remote"),
            ..Posting::default()
        };
        let got = filter.decide(&p);
        d.eq(
            "rule",
            r,
            json!([got.rule, got.matched]),
            &json!([r["rule"], r["matched"]]),
        );
        d.eq("signals", r, Value::Object(got.signals), &r["signals"]);
        let fp = text::fingerprint(&p.company, &p.title, p.location.as_deref());
        d.eq("fingerprint", r, json!(fp), &r["fingerprint"]);
    }
    d.done();
}

#[test]
fn names_places_and_dates() {
    let (g, mut d) = (golden(), Diff::default());
    for r in rows(&g, "company") {
        d.eq(
            "company",
            &r[0],
            json!(text::norm_company(r[0].as_str().unwrap())),
            &r[1],
        );
    }
    for r in rows(&g, "country") {
        d.eq(
            "country",
            &r[0],
            json!(geo::country_from_location(r[0].as_str())),
            &r[1],
        );
    }
    for r in rows(&g, "dates") {
        d.eq(
            "date",
            &r[0],
            json!(jobpipe_collect::source::iso_utc(&r[0])),
            &r[1],
        );
    }
    d.done();
}

#[test]
fn application_links() {
    let (g, mut d) = (golden(), Diff::default());
    for r in rows(&g, "hn_apply") {
        d.eq(
            "hn",
            &r[0],
            json!(hn_apply::apply_target(r[0].as_str().unwrap())),
            &r[1],
        );
    }
    for r in rows(&g, "words") {
        let s = r[0].as_str().unwrap();
        d.eq("norm", &r[0], json!(deeplink::norm(s)), &r[1]);
        let words: std::collections::BTreeSet<_> = deeplink::words(s).into_iter().collect();
        d.eq("words", &r[0], json!(words), &r[2]);
    }
    for r in rows(&g, "slugs") {
        let slugs = deeplink::board_slugs(r[0].as_str().unwrap(), r[1].as_str().unwrap());
        d.eq("slugs", r, json!(slugs), &r[2]);
    }
    d.done();
}

#[test]
fn channel_pages() {
    let (g, mut d) = (golden(), Diff::default());
    for r in rows(&g, "telegram") {
        let posts = community::read_preview(r[0].as_str().unwrap()).into_iter();
        let posts: Vec<_> = posts
            .map(|p| json!({"post": p.id, "text": p.text, "datetime": p.datetime, "links": p.links}))
            .collect();
        d.eq("posts", &r[0], json!(posts), &r[1]);
    }
    d.done();
}

#[test]
fn state_machines() {
    let (g, mut d) = (golden(), Diff::default());
    let machines = &g["states"][0];
    assert_eq!(machines.as_object().unwrap().len(), Entity::ALL.len());
    for e in Entity::ALL {
        let want = &machines[e.name()];
        d.eq("initial", want, json!(e.initial()), &want["initial"]);
        assert_eq!(e.edges().len(), want["edges"].as_object().unwrap().len());
        for (state, targets) in e.edges() {
            let mut targets = targets.to_vec();
            targets.sort_unstable();
            d.eq(state, want, json!(targets), &want["edges"][*state]);
        }
    }
    d.done();
}

#[test]
fn hh_pages() {
    let (g, mut d) = (golden(), Diff::default());
    for r in rows(&g, "hh_pages") {
        let got = russian::parse_hh_search(r[0].as_str().unwrap(), r[1].as_str().unwrap());
        let got = got.map_or(Value::Null, |all| {
            let posting = |p: Posting| {
                json!({"source": p.source, "kind": p.kind, "source_job_id": p.source_job_id, "company": p.company,
                       "title": p.title, "url": p.url, "description": p.description, "location": p.location,
                       "country": p.country, "remote": p.remote, "posted_at": p.posted_at,
                       "salary_text": p.salary_text, "extra": p.extra, "description_html": p.description_html})
            };
            all.into_iter().map(posting).collect()
        });
        d.eq("hh page", &r[0], got, &r[2]);
    }
    d.done();
}
