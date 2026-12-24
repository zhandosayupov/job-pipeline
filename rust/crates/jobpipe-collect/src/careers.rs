//! Companies' own career sites (`adapters/sources/careers.py`): a sitemap of vacancies with schema.org `JobPosting` on
//! each page, and Workday's public JSON search. A site whose robots.txt disallows its job pages cannot be added.

use std::collections::HashSet;
use std::sync::LazyLock;

use jobpipe_core::Result;
use jobpipe_core::http::Http;
use jobpipe_core::pystr::{PyRegex, squeeze, strip};
use serde_json::{Value, json};

use crate::geo::to_iso2;
use crate::html::html_to_text;
use crate::posting::Posting;
use crate::source::{
    Ctx, Unit, UnitResult, failed, integer, iso_utc, items, items_or_none, must, py_str, sha1_hex, shown,
    some, text, text_or_null, truthy,
};
use crate::xml;

const SITEMAP: Option<&str> = Some("http://www.sitemaps.org/schemas/sitemap/0.9");
const SEEN_CAP: usize = 4000;

type Pages = Vec<(String, Option<String>)>;

fn hash(url: &str) -> String {
    sha1_hex(url, 12)
}

/// Address and last change of each entry of a sitemap, or of each sitemap of an index.
fn sitemap_urls(page: &str) -> UnitResult<Pages> {
    let doc = xml::parse(page)?;
    let entries = doc.root_element().children().filter_map(|n| {
        let get = |name| xml::child_text(&n, SITEMAP, name).filter(|t| !t.is_empty());
        Some((
            strip(&get("loc")?).to_owned(),
            get("lastmod").map(|m| strip(&m).to_owned()),
        ))
    });
    Ok(entries.collect())
}

fn pattern(site: &Value, key: &str) -> UnitResult<Option<PyRegex>> {
    match text(site, key).map(|p| PyRegex::new(&p, true)) {
        Some(Err(e)) => failed(format!("{key}: {e}")),
        Some(Ok(rx)) => Ok(Some(rx)),
        None => Ok(None),
    }
}

/// The first `JobPosting` in the page's JSON-LD.
fn job_posting(page: &str) -> Option<Value> {
    static LD: LazyLock<PyRegex> = LazyLock::new(|| {
        let rx = r#"(?s)<script[^>]+type=["']application/ld\+json["'][^>]*>(.*?)</script>"#;
        PyRegex::new(rx, true).expect("a valid built-in pattern")
    });
    let blocks = LD
        .first_groups(page)
        .filter_map(|b| serde_json::from_str::<Value>(strip(b)).ok());
    blocks.into_iter().find_map(|v| find_posting(&v).cloned())
}

fn find_posting(v: &Value) -> Option<&Value> {
    match v {
        Value::Array(all) => all.iter().find_map(find_posting),
        Value::Object(o) => {
            let is_posting = match &v["@type"] {
                Value::Array(types) => types.iter().any(|t| t == "JobPosting"),
                one => one == "JobPosting",
            };
            if is_posting {
                return Some(v);
            }
            let inside = ["@graph", "itemListElement"].into_iter().filter_map(|k| o.get(k));
            inside.into_iter().find_map(find_posting)
        }
        _ => None,
    }
}

/// The name of a schema.org thing, or the text that stands for it.
fn name(v: &Value) -> String {
    match v {
        Value::Object(_) => text(v, "name").unwrap_or_default(),
        v if truthy(v) => py_str(v),
        _ => String::new(),
    }
}

/// `v[key]` as a list: one value counts as a list of one, a missing or empty one as none.
fn list<'v>(v: &'v Value, key: &str) -> &'v [Value] {
    match some(v, key) {
        Some(Value::Array(all)) => all,
        Some(one) => std::slice::from_ref(one),
        None => &[],
    }
}

fn locations(jp: &Value) -> (Option<String>, Option<&'static str>) {
    let (mut names, mut countries) = (Vec::new(), HashSet::new());
    for address in list(jp, "jobLocation").iter().map(|l| &l["address"]) {
        if let Value::String(whole) = address {
            names.push(whole.clone());
            continue;
        }
        let city = text(address, "addressLocality").unwrap_or_default();
        let country = name(&address["addressCountry"]);
        countries.extend(to_iso2(Some(&country)));
        let mut parts = vec![city, country];
        parts.dedup(); // "KZ, KZ" -> "KZ"
        parts.retain(|p| !p.is_empty());
        names.push(parts.join(", "));
    }
    names.retain(|n| !n.is_empty());
    let country = if countries.len() == 1 {
        countries.into_iter().next()
    } else {
        None
    };
    ((!names.is_empty()).then(|| names.join("; ")), country)
}

/// Only a salary the employer published in the posting itself; never an estimate.
fn salary(jp: &Value) -> Option<String> {
    let base = &jp["baseSalary"];
    let v = &base["value"];
    let [lo, hi, value] = ["minValue", "maxValue", "value"].map(|k| v.get(k).filter(|x| !x.is_null()));
    let range = match (lo, hi) {
        (Some(lo), Some(hi)) => format!("{}–{}", py_str(lo), py_str(hi)),
        _ => {
            let last = value.or(hi).or(lo)?;
            py_str(
                [lo, hi]
                    .into_iter()
                    .flatten()
                    .find(|x| truthy(x))
                    .unwrap_or(value.unwrap_or(last)),
            )
        }
    };
    let word = |v, key| text(v, key).unwrap_or_default();
    let all = format!("{range} {} {}", word(base, "currency"), word(v, "unitText"));
    Some(strip(&all).to_owned())
}

fn from_ld(jp: &Value, site: &str, url: String, company: &str) -> Posting {
    let (location, country) = locations(jp);
    let remote = shown(jp, "jobLocationType").to_uppercase() == "TELECOMMUTE";
    let remote = remote.then(|| {
        let places: Vec<_> = list(jp, "applicantLocationRequirements")
            .iter()
            .map(name)
            .collect();
        let places = places
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "remote: {}",
            if places.is_empty() {
                "location not stated"
            } else {
                &places
            }
        )
    });
    let employer = name(&jp["hiringOrganization"]);
    let extra = json!({"via": "career site", "employment": jp["employmentType"]});
    Posting {
        source: "careers".into(),
        kind: "ats".into(),
        source_job_id: format!("{site}:{}", hash(&url)),
        company: if employer.is_empty() {
            company.to_owned()
        } else {
            employer
        },
        title: squeeze(&text(jp, "title").unwrap_or_default()),
        url,
        description: html_to_text(&text(jp, "description").unwrap_or_default(), true),
        location,
        country: country.map(str::to_owned),
        remote,
        posted_at: iso_utc(&jp["datePosted"]),
        salary_text: salary(jp),
        extra: extra.as_object().cloned().unwrap_or_default(),
        ..Posting::default()
    }
}

pub fn careers(ctx: &mut Ctx) -> Result<()> {
    let http = ctx.http;
    let params = Value::Object(ctx.params.clone());
    for site in items_or_none(&params, "sites") {
        let key = shown(site, "key");
        let cursor = format!("seen:{key}");
        let seen = ctx.cursors.get(&cursor).map(String::as_str).unwrap_or_default();
        let seen: HashSet<String> = seen
            .split(',')
            .filter(|h| !h.is_empty())
            .map(str::to_owned)
            .collect();
        ctx.unit(&key, |unit| {
            let done = read_site(http, site, &key, seen, unit)?;
            unit.cursors.push((cursor, done));
            Ok(())
        })?;
    }
    Ok(())
}

/// New vacancies of one site, the last changed first. Returns the pages read so far that are still listed.
fn read_site(
    http: &Http,
    site: &Value,
    key: &str,
    mut seen: HashSet<String>,
    unit: &mut Unit,
) -> UnitResult<String> {
    let mut pages = sitemap_urls(&http.get_text(&must(site, "sitemap")?, &[])?)?;
    if let Some(child) = pattern(site, "index")? {
        let index = std::mem::take(&mut pages);
        for (sitemap, _) in index.iter().filter(|(url, _)| child.is_match(url)) {
            pages.extend(sitemap_urls(&http.get_text(sitemap, &[])?)?);
        }
    }
    if let Some(include) = pattern(site, "include")? {
        pages.retain(|(url, _)| include.is_match(url));
    }
    // every open vacancy is in the sitemap: closures without fetching each page
    let live: HashSet<String> = pages.iter().map(|(url, _)| hash(url)).collect();
    let prefix = format!("careers:{key}");
    unit.complete = Some((
        prefix.clone(),
        live.iter().map(|h| format!("{prefix}:{h}")).collect(),
    ));
    pages.retain(|(url, _)| !seen.contains(&hash(url)));
    pages.sort_by(|a, b| b.1.as_deref().unwrap_or("").cmp(a.1.as_deref().unwrap_or("")));
    pages.truncate(integer(site.get("max_new"), 40)? as usize);
    let company = site.get("company").map_or_else(|| key.to_owned(), py_str);
    for (url, _) in pages {
        seen.insert(hash(&url));
        if let Some(jp) = job_posting(&http.get_text(&url, &[])?) {
            unit.new.push(from_ld(&jp, key, url, &company)); // else not a vacancy page, or no markup
        }
    }
    let mut done: Vec<_> = seen.into_iter().filter(|h| live.contains(h)).collect();
    done.sort_unstable();
    done.truncate(SEEN_CAP);
    Ok(done.join(","))
}

pub fn workday(ctx: &mut Ctx) -> Result<()> {
    let http = ctx.http;
    let params = Value::Object(ctx.params.clone());
    let default = json!({"queries": ["c++"]});
    for t in items_or_none(&params, "tenants") {
        let with_queries = [t, &params].into_iter().find(|v| v.get("queries").is_some());
        for q in items_or_none(with_queries.unwrap_or(&default), "queries") {
            let unit_name = format!("{}:{}", shown(t, "tenant"), py_str(q));
            ctx.unit(&unit_name, |unit| read_tenant(http, t, q, unit))?;
        }
    }
    Ok(())
}

fn read_tenant(http: &Http, t: &Value, q: &Value, unit: &mut Unit) -> UnitResult {
    let (host, tenant, site) = (must(t, "host")?, must(t, "tenant")?, must(t, "site")?);
    let base = format!("https://{host}/wday/cxs/{tenant}/{site}");
    let search =
        json!({"appliedFacets": {}, "limit": integer(t.get("limit"), 20)?, "offset": 0, "searchText": q});
    let found = http.post_json(&format!("{base}/jobs"), &search)?;
    for j in items(&found, "jobPostings")? {
        let Some(path) = text(j, "externalPath") else {
            continue;
        };
        let title = text(j, "title").unwrap_or_default();
        let (mut description, mut posted_at) = (String::new(), None);
        let mut location = text_or_null(j, "locationsText");
        if t.get("details").is_none_or(truthy) {
            let page = http.get_value(&format!("{base}{path}"), &[])?;
            let info = &page["jobPostingInfo"];
            description = html_to_text(info["jobDescription"].as_str().unwrap_or(""), false);
            posted_at = iso_utc(&info["startDate"]);
            location = text(info, "location").or(location);
            if some(info, "additionalLocations").is_some() {
                let more = items(info, "additionalLocations")?.iter().map(py_str);
                let all: Vec<_> = std::iter::once(location.unwrap_or_default())
                    .chain(more)
                    .collect();
                location = Some(all.join("; ").trim_matches([';', ' ']).to_owned());
            }
        }
        unit.new.push(Posting {
            source: "workday".into(),
            kind: "ats".into(),
            source_job_id: format!("{tenant}:{}", path.rsplit('_').next().unwrap_or("")),
            company: text(t, "company").unwrap_or_else(|| tenant.clone()),
            url: format!("https://{host}/{site}{path}"),
            description: if description.is_empty() {
                title.clone()
            } else {
                description
            },
            title,
            remote: location.clone().filter(|l| l.to_lowercase().contains("remote")),
            location,
            posted_at,
            extra: json!({"via": "workday", "host": host})
                .as_object()
                .cloned()
                .unwrap_or_default(),
            ..Posting::default()
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(ld: &Value) -> String {
        format!(
            r#"<html><script type="application/ld+json">not json</script><SCRIPT type='application/ld+json'>{ld}</SCRIPT>"#
        )
    }

    #[test]
    fn a_vacancy_page() {
        let jp = json!({"@graph": [{"@type": "Organization"}, {
            "@type": ["Thing", "JobPosting"], "title": " C++  Developer ", "description": "&lt;p&gt;Low latency&lt;/p&gt;",
            "hiringOrganization": {"name": "Acme"}, "datePosted": "2026-11-20",
            "jobLocation": [{"address": {"addressLocality": "KZ", "addressCountry": "KZ"}},
                            {"address": {"addressLocality": "Almaty", "addressCountry": {"name": "Kazakhstan"}}}],
            "jobLocationType": "telecommute", "applicantLocationRequirements": {"name": "Germany"},
            "baseSalary": {"currency": "EUR", "value": {"minValue": 50000, "maxValue": 70000.5, "unitText": "YEAR"}}}]});
        let p = from_ld(
            &job_posting(&page(&jp)).unwrap(),
            "acme",
            "https://a/1".into(),
            "acme",
        );
        assert_eq!(
            (p.title.as_str(), p.description.as_str(), p.company.as_str()),
            ("C++ Developer", "Low latency", "Acme")
        );
        assert_eq!(
            (p.location.as_deref(), p.country.as_deref()),
            (Some("KZ; Almaty, Kazakhstan"), Some("KZ"))
        );
        assert_eq!(p.salary_text.as_deref(), Some("50000–70000.5 EUR YEAR"));
        assert_eq!(p.remote.as_deref(), Some("remote: Germany"));
        assert_eq!(p.posted_at.as_deref(), Some("2026-11-20T00:00:00Z"));
    }

    #[test]
    fn a_salary_is_only_what_the_page_says() {
        for (value, want) in [
            (json!({"value": 5000}), Some("5000 USD")),
            (json!({"minValue": 0, "value": 10}), Some("10 USD")),
            (json!({"maxValue": 90}), Some("90 USD")),
            (json!({"unitText": "YEAR"}), None),
            (json!(100), None),
        ] {
            let jp = json!({"baseSalary": {"currency": "USD", "value": value}});
            assert_eq!(salary(&jp).as_deref(), want, "{jp}");
        }
        assert_eq!(salary(&json!({"title": "x"})), None);
    }
}
