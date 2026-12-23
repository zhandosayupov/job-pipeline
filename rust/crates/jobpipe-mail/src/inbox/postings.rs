//! Vacancies of job-alert e-mails. Only what the e-mail says: unknown values stay None.

use std::sync::LazyLock;

use jobpipe_collect::posting::Posting;
use jobpipe_core::pystr::{PyRegex, splitlines, strip};
use serde_json::{Map, Value};

use crate::header::percent_decode;
use crate::message::InMessage;
use crate::triage::rx;

static HH_VACANCY: LazyLock<PyRegex> =
    LazyLock::new(|| rx(r"https?://(?:[\w-]+\.)?hh\.(kz|ru)/vacancy/(\d+)"));
static LI_VIEW: LazyLock<PyRegex> =
    LazyLock::new(|| rx(r"View job:\s*https?://(?:[\w-]+\.)?linkedin\.com/(?:comm/)?jobs/view/(\d+)"));

fn posting(m: &InMessage, source: &str, id: &str, title: &str, url: String, via: &str) -> Posting {
    Posting {
        source: source.into(),
        kind: "aggregator".into(),
        source_job_id: id.into(),
        title: title.into(),
        url,
        posted_at: Some(m.ts.clone()),
        extra: Map::from_iter([("via".to_owned(), Value::from(via))]),
        ..Posting::default()
    }
}

/// The alerts LinkedIn mails to the owner (not LinkedIn pages, ADR 0011): in the plain text each job is
/// "title / company / location / View job: <url>".
fn linkedin(m: &InMessage) -> Vec<Posting> {
    let lines: Vec<&str> = splitlines(&m.text).into_iter().map(strip).collect();
    let mut out: Vec<Posting> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let id = match LI_VIEW.groups(line).as_deref() {
            Some([_, Some(id)]) if !out.iter().any(|p| p.source_job_id == *id) => *id,
            _ => continue,
        };
        let before: Vec<&str> = lines[i.saturating_sub(6)..i]
            .iter()
            .copied()
            .filter(|l| !l.is_empty() && !LI_VIEW.is_match(l))
            .collect();
        let [.., title, company, location] = before[..] else {
            continue;
        };
        let url = format!("https://www.linkedin.com/jobs/view/{id}/");
        let remote = format!("{title} {location}").to_lowercase().contains("remote");
        out.push(Posting {
            company: company.into(),
            location: Some(location.into()),
            remote: remote.then(|| location.into()),
            ..posting(m, "linkedin_email", id, title, url, "LinkedIn job alert e-mail")
        });
    }
    out
}

/// `unquote(unquote(href))`: the address inside a tracking link is escaped once more.
fn unquote_twice(href: &str) -> String {
    let once = |s: &str| String::from_utf8_lossy(&percent_decode(s.as_bytes())).into_owned();
    once(&once(href))
}

/// The vacancies of a saved search of hh.kz or hh.ru, or of a LinkedIn job alert. The company on hh is the employer link
/// that follows a vacancy link.
pub fn alert_postings(m: &InMessage) -> Vec<Posting> {
    let domain = m.domain();
    if domain == "linkedin.com" || domain.ends_with(".linkedin.com") {
        return linkedin(m); // the whole domain only, not a lookalike
    }
    let mut out: Vec<Posting> = Vec::new();
    for (href, text) in &m.links {
        let href = unquote_twice(href);
        if text.chars().count() > 2
            && let Some([_, Some(tld), Some(id)]) = HH_VACANCY.groups(&href).as_deref()
        {
            if !out.iter().any(|p| p.source_job_id == *id) {
                let url = format!("https://hh.{tld}/vacancy/{id}");
                out.push(posting(m, "hh_email", id, text, url, "hh alert e-mail"));
            }
            continue;
        }
        if let Some(last) = out.last_mut()
            && last.company.is_empty()
            && href.contains("/employer/")
        {
            last.company.clone_from(text);
        }
    }
    out
}
