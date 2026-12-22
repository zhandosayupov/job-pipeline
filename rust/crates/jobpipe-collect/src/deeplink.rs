//! The employer's own application page for an aggregator's job (`services/deeplink.py`, ADR 0042 and 0046). Himalayas
//! and jobicy put a human check before the employer's link, which is not worked around: many of those companies keep
//! the same job on a public Greenhouse, Lever or Ashby board.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use jobpipe_core::http::{FetchError, Http, split_url, urlencode};
use jobpipe_core::log;
use jobpipe_core::pystr::{PyRegex, head, is_word, squeeze};
use serde_json::{Value, json};

use crate::html::unescape;
use crate::source::{each_item, items_or_none, shown, text};

/// Of the listing's words (4+ letters), at least this share must be in the board's posting. Seen on 45 real jobs
/// (2026-12-14): the same job scored 0.78-1.0, a namesake company's job 0.3.
const SAME_JOB: f64 = 0.5;
const MIN_WORDS: usize = 30; // a shorter listing cannot be compared: no guess

/// Where arbeitnow's «Apply» may send us: hosts whose application form the worker knows.
const ATS_HOSTS: [&str; 4] = ["greenhouse.io", "lever.co", "ashbyhq.com", "recruitee.com"];

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Kind {
    Greenhouse,
    Lever,
    Ashby,
    Arbeitnow,
}

struct BoardJob {
    title: String,
    url: String,
    text: String,
}

/// Each board's answer, and the hosts that refused us, for one run: a company with ten listings is asked once.
#[derive(Default)]
pub struct Links {
    boards: HashMap<(Kind, String), Vec<BoardJob>>,
    refused: HashSet<Kind>,
}

fn casefold(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let fold = |c: char| {
        let same = [c];
        let changed = c
            .to_lowercase()
            .flat_map(char::to_uppercase)
            .flat_map(char::to_lowercase);
        // the dotless i has no folding of its own
        same.into_iter()
            .filter(|c| *c == 'ı')
            .chain(changed.filter(move |_| c != 'ı'))
            .collect::<Vec<_>>()
    };
    s.chars().flat_map(fold).collect()
}

pub fn norm(text: &str) -> String {
    let folded = casefold(&unescape(text));
    squeeze(&folded.replace(|c: char| !is_word(c) && c != '+' && c != '#', " "))
}

pub fn words(text: &str) -> HashSet<String> {
    static TAG: LazyLock<PyRegex> =
        LazyLock::new(|| PyRegex::new("<[^>]+>", false).expect("a valid pattern"));
    static WORD: LazyLock<PyRegex> =
        LazyLock::new(|| PyRegex::new(r"[^\W\d_]{4,}", false).expect("a valid pattern"));
    let text = casefold(&TAG.replace(&unescape(&unescape(text)), " "));
    WORD.find_iter(&text)
        .map(|(a, b)| text[a..b].to_owned())
        .collect()
}

/// The board names a company is likely to use: the aggregator's own slug, then the company's name.
pub fn board_slugs(company: &str, listing_url: &str) -> Vec<String> {
    static COMPANY: LazyLock<PyRegex> =
        LazyLock::new(|| PyRegex::new(r"/companies/([\w-]+)/", false).expect("a valid pattern"));
    let listed = COMPANY.first_groups(listing_url).next().unwrap_or("");
    let name = norm(company);
    let mut slugs: Vec<String> = Vec::new();
    for s in [
        listed.to_owned(),
        listed.replace('-', ""),
        name.replace(' ', ""),
        name.replace(' ', "-"),
    ] {
        let letter = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let mut bytes = s.bytes();
        let valid =
            s.len() > 1 && bytes.next().is_some_and(letter) && bytes.all(|b| letter(b) || b"_-".contains(&b));
        if valid && !slugs.contains(&s) {
            slugs.push(s);
        }
    }
    slugs
}

fn board_job(kind: Kind, slug: &str, j: &Value) -> Option<BoardJob> {
    let get = |key| text(j, key).unwrap_or_default();
    let first = |a, b| text(j, a).or_else(|| text(j, b)).unwrap_or_default();
    match kind {
        Kind::Greenhouse => {
            let id = shown(j, "id");
            let number = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
            number.then(|| BoardJob {
                title: get("title"),
                // the embed form: boards with their own careers site redirect /<board>/jobs/<id> away from the form
                url: format!("https://job-boards.greenhouse.io/embed/job_app?for={slug}&token={id}"),
                text: get("content"),
            })
        }
        Kind::Lever => {
            let lists = items_or_none(j, "lists").iter();
            let lists: Vec<_> = lists
                .map(|x| format!("{} {}", shown(x, "text"), shown(x, "content")))
                .collect();
            Some(BoardJob {
                title: get("text"),
                url: first("applyUrl", "hostedUrl"),
                text: [get("descriptionPlain"), lists.join(" "), get("additionalPlain")].join(" "),
            })
        }
        Kind::Ashby | Kind::Arbeitnow => (j["isListed"] != false).then(|| BoardJob {
            title: get("title"),
            url: first("applyUrl", "jobUrl"),
            text: first("descriptionPlain", "descriptionHtml"),
        }),
    }
}

fn read_board(http: &Http, kind: Kind, slug: &str) -> Result<Vec<BoardJob>, FetchError> {
    let (url, params, list): (_, &[_], _) = match kind {
        Kind::Greenhouse => (
            format!("https://boards-api.greenhouse.io/v1/boards/{slug}/jobs"),
            &[("content", "true")],
            Some("jobs"),
        ),
        Kind::Lever => (
            format!("https://api.lever.co/v0/postings/{slug}"),
            &[("mode", "json")],
            None,
        ),
        _ => (
            format!("https://api.ashbyhq.com/posting-api/job-board/{slug}"),
            &[],
            Some("jobs"),
        ),
    };
    http.get_json(&url, params, |body| {
        let mut jobs = Vec::new();
        let read = each_item(body, list, &mut |j| {
            jobs.extend(board_job(kind, slug, &j));
            Ok(())
        });
        read.map(|_| jobs)
    })
}

/// The application page of the board's job that is the listing: the same title and mostly the same words.
fn pick<'j>(title: &str, mine: &HashSet<String>, jobs: &'j [BoardJob]) -> Option<&'j str> {
    let title = norm(title);
    let (mut best, mut url) = (0.0, None);
    for job in jobs
        .iter()
        .filter(|j| j.url.starts_with("https://") && norm(&j.title) == title)
    {
        let theirs = words(&job.text);
        let share = mine.intersection(&theirs).count() as f64 / mine.len() as f64;
        if share > best {
            (best, url) = (share, Some(job.url.as_str()));
        }
    }
    url.filter(|_| best >= SAME_JOB)
}

impl Links {
    fn refuse(&mut self, kind: Kind, error: &str) {
        let data = json!({"host": format!("{kind:?}").to_lowercase(), "error": head(error, 120)});
        log::warning("deeplink", "deeplink: refused", data);
        self.refused.insert(kind);
    }

    /// The employer's application page for a listing on an aggregator.
    pub fn find(
        &mut self,
        http: &Http,
        company: &str,
        title: &str,
        description: &str,
        listing_url: &str,
    ) -> Option<String> {
        let mine = words(description);
        if mine.len() < MIN_WORDS {
            return None;
        }
        for slug in board_slugs(company, listing_url) {
            for kind in [Kind::Greenhouse, Kind::Lever, Kind::Ashby] {
                if self.refused.contains(&kind) {
                    continue;
                }
                let key = (kind, slug.clone());
                if !self.boards.contains_key(&key) {
                    let jobs = match read_board(http, kind, &slug) {
                        Ok(jobs) => jobs,
                        Err(FetchError::Failed(_)) => Vec::new(), // no such board, or not the answer we know
                        Err(FetchError::Blocked(e)) => {
                            self.refuse(kind, &e); // that board host is left alone this run
                            Vec::new()
                        }
                    };
                    self.boards.insert(key.clone(), jobs);
                }
                if let Some(url) = pick(title, &mine, &self.boards[&key]) {
                    return Some(url.to_owned());
                }
            }
        }
        None
    }

    /// arbeitnow's own «Apply» link redirects to the employer's form for most jobs; the rest are filled on arbeitnow.
    pub fn employer_link(&mut self, http: &Http, listing_url: &str) -> Option<String> {
        static LISTING: LazyLock<PyRegex> = LazyLock::new(|| {
            PyRegex::new(r"\Ahttps://www\.arbeitnow\.[a-z.]+/jobs/companies/", false)
                .expect("a valid pattern")
        });
        if !LISTING.is_match(listing_url) || self.refused.contains(&Kind::Arbeitnow) {
            return None;
        }
        let listing = listing_url.split('?').next().unwrap_or("").trim_end_matches('/');
        match http.redirect_target(&format!("{listing}/apply")) {
            Ok(target) => employer_form(&target?),
            Err(FetchError::Failed(_)) => None,
            Err(FetchError::Blocked(e)) => {
                self.refuse(Kind::Arbeitnow, &e);
                None
            }
        }
    }
}

/// The address without tracking parameters, when it is a form the worker knows.
fn employer_form(target: &str) -> Option<String> {
    let (scheme, netloc, rest) = split_url(target);
    let host = netloc
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_lowercase();
    let known = |h: &&str| host == **h || host.strip_suffix(*h).is_some_and(|sub| sub.ends_with('.'));
    if scheme != "https" || !ATS_HOSTS.iter().any(known) {
        return None;
    }
    let rest = rest.split('#').next().unwrap_or("");
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let tracking = |k: &str| {
        matches!(k, "source" | "ref")
            || k.strip_prefix("utm_")
                .is_some_and(|w| !w.is_empty() && w.chars().all(is_word))
    };
    let pairs = query.split('&').filter_map(|pair| pair.split_once('='));
    let pairs = pairs
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (unquote(k), unquote(v)));
    let kept: Vec<_> = pairs.filter(|(k, _)| !tracking(k)).collect();
    let query = if kept.is_empty() {
        String::new()
    } else {
        format!("?{}", urlencode(&kept))
    };
    Some(format!("{scheme}://{netloc}{path}{query}"))
}

/// `urllib.parse.unquote_plus`.
fn unquote(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = s
            .get(i + 1..i + 3)
            .filter(|h| b[i] == b'%' && h.bytes().all(|c| c.is_ascii_hexdigit()));
        match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(if b[i] == b'+' { b' ' } else { b[i] });
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        let url = "https://himalayas.app/companies/open-cx/jobs/x";
        assert_eq!(board_slugs("Open CX", url), ["open-cx", "opencx"]);
        assert_eq!(
            board_slugs("EnCharge AI", "https://jobicy.com/jobs/1-x"),
            ["enchargeai", "encharge-ai"]
        );
        assert!(board_slugs("Аrctic7", "https://jobicy.com/jobs/2-y").is_empty()); // a Cyrillic letter
    }

    #[test]
    fn folding() {
        assert_eq!(casefold("Straße ΣΑΣ ẞ ﬁ I ı"), "strasse σασ ss fi i ı");
        assert_eq!(
            norm("Senior C++&nbsp;Engineer (m/w/d)"),
            "senior c++ engineer m w d"
        );
    }

    #[test]
    fn the_same_title_and_mostly_the_same_words() {
        let text: String = (0..40)
            .map(|i| format!("word{} ", "abcdefghij".repeat(1 + i)))
            .collect();
        let mine = words(&text);
        let job = |title: &str, url: &str, text: &str| BoardJob {
            title: title.into(),
            url: url.into(),
            text: text.into(),
        };
        let jobs = [
            job(
                "Senior C++ Engineer",
                "https://a/namesake",
                "other words entirely",
            ),
            job("Senior C++ Engineer", "https://a/ours", &text),
            job("Staff Engineer", "https://a/staff", &text),
        ];
        assert_eq!(pick("senior c++ engineer", &mine, &jobs), Some("https://a/ours"));
        assert_eq!(pick("Senior C++ Engineer", &mine, &jobs[..1]), None);
        assert_eq!(pick("Principal Engineer", &mine, &jobs), None);
    }

    #[test]
    fn forms_the_worker_knows() {
        for (target, want) in [
            (
                "https://jobs.lever.co/acme/1/apply?utm_source=a&lever-source=x&ref=b",
                Some("https://jobs.lever.co/acme/1/apply?lever-source=x"),
            ),
            (
                "https://boards.greenhouse.io/a/jobs/1?utm_medium=c#app",
                Some("https://boards.greenhouse.io/a/jobs/1"),
            ),
            ("https://notlever.co/a", None),
            ("http://jobs.lever.co/a", None),
            ("https://acme.example/careers", None),
        ] {
            assert_eq!(employer_form(target).as_deref(), want, "{target}");
        }
        assert_eq!(unquote("a%20b+c%zz%C3%A9%"), "a b c%zzé%");
    }
}
