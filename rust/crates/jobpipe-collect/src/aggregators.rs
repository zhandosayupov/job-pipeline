//! Remote and relocation aggregators and Amazon's search (`adapters/sources/aggregators.py`). None of them lists every
//! job, so nothing is closed from them.

use std::collections::HashSet;
use std::sync::LazyLock;

use jobpipe_core::Result;
use jobpipe_core::pystr::{PyRegex, strip};
use serde_json::{Value, json};

use crate::geo::{country_from_location, to_iso2};
use crate::html::html_to_text;
use crate::posting::Posting;
use crate::source::{
    Ctx, UnitResult, iso_utc, items, items_or_none, must, py_str, short_hash, shown, some, text, text_or_null,
};
use crate::xml;

fn html_of(j: &Value, key: &str) -> String {
    html_to_text(j[key].as_str().unwrap_or(""), false)
}

fn salary(lo: Option<&Value>, hi: Option<&Value>, currency: Option<String>) -> Option<String> {
    let (lo, hi) = lo.zip(hi)?;
    let all = format!("{}–{} {}", py_str(lo), py_str(hi), currency.unwrap_or_default());
    Some(all.trim().to_owned())
}

/// No page parameter: the site's robots.txt asks crawlers not to page through results.
pub fn himalayas(ctx: &mut Ctx) -> Result<()> {
    let (http, limit) = (ctx.http, ctx.number("limit", 50).to_string());
    for q in ctx.list("queries", &["c++"]) {
        ctx.unit(&format!("q={q}"), |unit| {
            let data = http.get_value("https://himalayas.app/jobs/api", &[("q", &q), ("limit", &limit)])?;
            for j in items(&data, "jobs")? {
                let places: Vec<String> = items_or_none(j, "locationRestrictions")
                    .iter()
                    .map(py_str)
                    .collect();
                let id = match text(j, "guid") {
                    Some(guid) => guid,
                    None => must(j, "title")?,
                };
                let all = (!places.is_empty()).then(|| places.join(", "));
                unit.new.push(Posting {
                    source: "himalayas".into(),
                    kind: "aggregator".into(),
                    source_job_id: short_hash(&id),
                    company: text(j, "companyName").unwrap_or_default(),
                    title: text(j, "title").unwrap_or_default(),
                    url: text(j, "applicationLink")
                        .or_else(|| text(j, "guid"))
                        .unwrap_or_default(),
                    description: html_of(j, "description"),
                    country: match &places[..] {
                        [one] => to_iso2(Some(one)).map(str::to_owned),
                        _ => None,
                    },
                    remote: Some(format!("remote: {}", all.as_deref().unwrap_or("worldwide"))),
                    location: Some(all.unwrap_or_else(|| "Worldwide".into())),
                    posted_at: iso_utc(&j["pubDate"]),
                    salary_text: salary(some(j, "minSalary"), some(j, "maxSalary"), text(j, "currency")),
                    extra: json!({"seniority": j["seniority"]})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    ..Posting::default()
                });
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub fn jobicy(ctx: &mut Ctx) -> Result<()> {
    let (http, count) = (ctx.http, ctx.number("count", 50).to_string());
    for tag in ctx.list("tags", &["c++"]) {
        ctx.unit(&format!("tag={tag}"), |unit| {
            let params = [("count", count.as_str()), ("tag", &tag)];
            let data = http.get_value("https://jobicy.com/api/v2/remote-jobs", &params)?;
            for j in items(&data, "jobs")? {
                let place = text(j, "jobGeo");
                unit.new.push(Posting {
                    source: "jobicy".into(),
                    kind: "aggregator".into(),
                    source_job_id: must(j, "id")?,
                    company: text(j, "companyName").unwrap_or_default(),
                    title: text(j, "jobTitle").unwrap_or_default(),
                    url: text(j, "url").unwrap_or_default(),
                    description: html_of(j, "jobDescription"),
                    remote: Some(format!("remote: {}", place.as_deref().unwrap_or("unspecified"))),
                    location: text_or_null(j, "jobGeo"),
                    posted_at: iso_utc(&j["pubDate"]),
                    salary_text: salary(
                        some(j, "salaryMin").or_else(|| some(j, "annualSalaryMin")),
                        some(j, "salaryMax").or_else(|| some(j, "annualSalaryMax")),
                        text(j, "salaryCurrency"),
                    ),
                    extra: json!({"level": j["jobLevel"]})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    ..Posting::default()
                });
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub fn wwr(ctx: &mut Ctx) -> Result<()> {
    let http = ctx.http;
    for category in ctx.list("categories", &["remote-back-end-programming-jobs"]) {
        ctx.unit(&category, |unit| {
            let page = http.get_text(
                &format!("https://weworkremotely.com/categories/{category}.rss"),
                &[],
            )?;
            let doc = xml::parse(&page)?;
            for item in doc.descendants().filter(|n| xml::is(n, None, "item")) {
                let get = |tag| xml::child_text(&item, None, tag);
                let stripped = |tag| strip(&get(tag).unwrap_or_default()).to_owned();
                let (raw, link, region) = (stripped("title"), stripped("link"), stripped("region"));
                let (company, title) = match raw.split_once(':') {
                    Some((company, title)) if !title.is_empty() => (company, title),
                    _ => ("", raw.as_str()),
                };
                let id = get("guid")
                    .filter(|g| !g.is_empty())
                    .unwrap_or_else(|| link.clone());
                unit.new.push(Posting {
                    source: "wwr".into(),
                    kind: "aggregator".into(),
                    source_job_id: short_hash(&id),
                    company: strip(company).to_owned(),
                    title: strip(title).to_owned(),
                    url: link,
                    description: html_to_text(&get("description").unwrap_or_default(), false),
                    country: to_iso2(get("country").as_deref()).map(str::to_owned),
                    remote: Some(format!(
                        "remote: {}",
                        if region.is_empty() { "unspecified" } else { &region }
                    )),
                    location: (!region.is_empty()).then_some(region),
                    posted_at: get("pubDate").and_then(|d| iso_utc(&Value::String(d))),
                    ..Posting::default()
                });
            }
            Ok(())
        })?;
    }
    Ok(())
}

const VISA_NOTE: &str = "Visa sponsorship available (arbeitnow visa sponsorship listing).\n\n";
const VISA_PAGES: usize = 20;
const API_PAGES: usize = 25;

fn arbeitnow_posting(j: &Value, visa: bool) -> Posting {
    let text_of_job = html_of(j, "description");
    let location = text_or_null(j, "location");
    let extra = json!({"tags": j["tags"], "visa_sponsorship": visa.then_some(true)});
    Posting {
        source: "arbeitnow".into(),
        kind: "aggregator".into(),
        source_job_id: text(j, "slug").unwrap_or_else(|| short_hash(&shown(j, "url"))),
        company: text(j, "company_name").unwrap_or_default(),
        title: text(j, "title").unwrap_or_default(),
        url: text(j, "url").unwrap_or_default(),
        // listed under visa sponsorship: said in the text the prefilter and the labels read
        description: if visa {
            format!("{VISA_NOTE}{text_of_job}")
        } else {
            text_of_job
        },
        // a German job board: an unstated country is DE
        country: Some(country_from_location(location.as_deref()).unwrap_or("DE").into()),
        location,
        remote: some(j, "remote").map(|_| "remote".into()),
        posted_at: iso_utc(&j["created_at"]),
        extra: extra.as_object().cloned().unwrap_or_default(),
        ..Posting::default()
    }
}

pub fn arbeitnow(ctx: &mut Ctx) -> Result<()> {
    static LISTED: LazyLock<PyRegex> = LazyLock::new(|| {
        let rx = r#"href="https://www\.arbeitnow\.com/jobs/companies/[^/"]+/([^/"?#]+)""#;
        PyRegex::new(rx, false).expect("a valid pattern")
    });
    const API: &str = "https://www.arbeitnow.com/api/job-board-api";
    let http = ctx.http;
    // Every job listed under visa sponsorship: the listing gives the slugs, the API pages give the text. The listing is
    // read first: a unit's jobs are stored as soon as it ends, so the note has to be there by then.
    let mut wanted: HashSet<String> = HashSet::new();
    ctx.unit("visa listing", |_| {
        for page in 1..=VISA_PAGES {
            let html = http.get_text(
                "https://www.arbeitnow.com/visa-sponsorship-jobs",
                &[("page", &page.to_string())],
            )?;
            let mut found = LISTED.first_groups(&html).map(str::to_owned).peekable();
            if found.peek().is_none() {
                break;
            }
            wanted.extend(found);
        }
        Ok(())
    })?;
    ctx.unit("page1", |unit| {
        let data = http.get_value(API, &[])?;
        for j in items(&data, "data")? {
            let visa = text(j, "slug").is_some_and(|slug| wanted.remove(&slug));
            unit.new.push(arbeitnow_posting(j, visa));
        }
        Ok(())
    })?;
    ctx.unit("visa", |unit| {
        for page in 2..=API_PAGES {
            if wanted.is_empty() {
                break;
            }
            let data = http.get_value(API, &[("page", &page.to_string())])?;
            let jobs = items(&data, "data")?;
            if jobs.is_empty() {
                break;
            }
            for j in jobs {
                if text(j, "slug").is_some_and(|slug| wanted.remove(&slug)) {
                    unit.new.push(arbeitnow_posting(j, true));
                }
            }
        }
        Ok(())
    })
}

/// amazon.jobs search, one unit per country (ISO3), pages of 8.
pub fn amazon(ctx: &mut Ctx) -> Result<()> {
    let http = ctx.http;
    let query = ctx.params.get("query").map_or_else(|| "c++".into(), py_str);
    let pages = ctx.number("max_pages", 3);
    for iso3 in ctx.list("countries", &["NLD"]) {
        ctx.unit(&iso3, |unit| {
            amazon_country(http, &query, pages, &iso3, &mut unit.new)
        })?;
    }
    Ok(())
}

fn amazon_country(
    http: &jobpipe_core::http::Http,
    query: &str,
    pages: u64,
    iso3: &str,
    out: &mut Vec<Posting>,
) -> UnitResult {
    for page in 0..pages {
        let params = [
            ("base_query", query),
            ("result_limit", "8"),
            ("offset", &(page * 8).to_string()),
            ("normalized_country_code[]", iso3),
        ];
        let data = http.get_value("https://www.amazon.jobs/en/search.json", &params)?;
        let jobs = items(&data, "jobs")?;
        for j in jobs {
            let parts =
                ["description", "basic_qualifications", "preferred_qualifications"].map(|k| html_of(j, k));
            let parts: Vec<_> = parts.into_iter().filter(|p| !p.is_empty()).collect();
            out.push(Posting {
                source: "amazon".into(),
                kind: "ats".into(),
                source_job_id: some(j, "id_icims").map_or_else(|| py_str(&j["id"]), py_str),
                company: "Amazon".into(),
                title: text(j, "title").unwrap_or_default(),
                url: format!(
                    "https://www.amazon.jobs{}",
                    text(j, "job_path").unwrap_or_default()
                ),
                description: parts.join("\n"),
                location: text(j, "normalized_location").or_else(|| text_or_null(j, "location")),
                country: to_iso2(j["country_code"].as_str()).map(str::to_owned),
                posted_at: iso_utc(&j["posted_date"]),
                ..Posting::default()
            });
        }
        if jobs.len() < 8 {
            break;
        }
    }
    Ok(())
}
