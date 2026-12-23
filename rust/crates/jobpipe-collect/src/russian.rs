//! Russian-language job boards (`adapters/sources/russian.py`): Habr Career through the JSON state of its search page,
//! hh.kz and hh.ru through hh's public API or, with `via: worker`, through the laptop worker. Habr's «predicted salary» is
//! an estimate and is ignored.

use std::sync::LazyLock;

use jobpipe_core::http::{Http, urlencode};
use jobpipe_core::pystr::PyRegex;
use jobpipe_core::{Error, Result};
use serde_json::{Map, Value, json};

use crate::html::{html_to_text, unescape};
use crate::posting::Posting;
use crate::source::{
    Ctx, UnitResult, failed, integer, iso_utc, items, items_or_none, must, py_str, some, text, text_or_null,
    truthy,
};

/// Only a published amount: `100–200 RUR`, `от 100 RUR`, `до 200 RUR`.
fn salary(s: &Value) -> Option<String> {
    let [from, to] = ["from", "to"].map(|k| s.get(k).filter(|v| !v.is_null()));
    if from.is_none() && to.is_none() {
        return None;
    }
    let range = match (from.filter(|v| truthy(v)), to.filter(|v| truthy(v))) {
        (Some(lo), Some(hi)) => format!("{}–{}", py_str(lo), py_str(hi)),
        (Some(lo), None) => format!("от {}", py_str(lo)),
        (None, _) => format!("до {}", py_str(to.unwrap_or(&Value::Null))),
    };
    let all = format!("{range} {}", text(s, "currency").unwrap_or_default());
    Some(all.trim().to_owned())
}

fn titles(j: &Value, key: &str) -> Vec<String> {
    items_or_none(j, key)
        .iter()
        .filter_map(|x| text(x, "title"))
        .collect()
}

pub fn habr(ctx: &mut Ctx) -> Result<()> {
    let (http, max_pages) = (ctx.http, ctx.params.get("max_pages").cloned());
    for q in ctx.list("queries", &["c++"]) {
        ctx.unit(&format!("q={q}"), |unit| {
            for page in 1..=integer(max_pages.as_ref(), 2)? {
                let params = [("q", q.as_str()), ("type", "all"), ("page", &page.to_string())];
                let html = http.get_text("https://career.habr.com/vacancies", &params)?;
                let state = page_state(&html)?;
                let vacancies = &state["vacancies"];
                if vacancies.is_object() {
                    for j in items(vacancies, "list")? {
                        unit.new.push(habr_posting(j)?);
                    }
                }
                if page >= integer(some(&vacancies["meta"], "totalPages"), 1)? {
                    break;
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn page_state(html: &str) -> UnitResult<Value> {
    static STATE: LazyLock<PyRegex> = LazyLock::new(|| {
        let rx = concat!(
            r#"(?s)<script[^>]*type="application/json"[^>]*data-ssr-state[^>]*>(.*?)</script>|"#,
            r#"<script[^>]*data-ssr-state[^>]*type="application/json"[^>]*>(.*?)</script>"#
        );
        PyRegex::new(rx, false).expect("a valid built-in pattern")
    });
    let Some(groups) = STATE.captures_iter(html).next() else {
        return failed("habr: no JSON state in the page (layout changed?)");
    };
    let (from, to) = groups[1].filter(|(a, b)| a < b).or(groups[2]).unwrap_or_default();
    serde_json::from_str(&html[from..to]).or_else(|e| failed(format!("JSONDecodeError: {e}")))
}

fn habr_posting(j: &Value) -> UnitResult<Posting> {
    let id = must(j, "id")?;
    let title = text(j, "title").unwrap_or_default();
    let (places, skills) = (titles(j, "locations"), titles(j, "skills"));
    let about: Vec<String> = titles(j, "divisions")
        .into_iter()
        .chain(skills.iter().cloned())
        .collect();
    let extra = json!({"skills": skills, "qualification": j["salaryQualification"]["title"]});
    Ok(Posting {
        source: "habr".into(),
        kind: "aggregator".into(),
        company: text(&j["company"], "title").unwrap_or_default(),
        url: format!(
            "https://career.habr.com{}",
            text(j, "href").unwrap_or_else(|| format!("/vacancies/{id}"))
        ),
        source_job_id: id,
        description: if about.is_empty() {
            title.clone()
        } else {
            about.join("; ")
        },
        title,
        location: (!places.is_empty()).then(|| places.join(", ")),
        remote: some(j, "remoteWork").map(|_| "удалённо".into()),
        posted_at: iso_utc(&j["publishedDate"]["date"]),
        salary_text: salary(&j["salary"]),
        extra: extra.as_object().cloned().unwrap_or_default(),
        ..Posting::default()
    })
}

/// hh's number and our code of an area; an area not listed here goes to hh as it is.
fn hh_area(area: &str) -> (&str, Option<&'static str>) {
    match area {
        "kz" => ("40", Some("KZ")),
        "ru" => ("113", Some("RU")),
        "by" => ("16", Some("BY")),
        "uz" => ("97", Some("UZ")),
        other => (other, None),
    }
}

/// hh's API needs no login, but it wants a real contact address in `HH-User-Agent` and may refuse data-centre IPs with
/// 403: that stops the source.
pub fn hh(ctx: &mut Ctx) -> Result<()> {
    let Some(contact) = ctx.params.get("contact").filter(|c| truthy(c)).map(py_str) else {
        ctx.out
            .errors
            .push("hh: set params.contact (\"app/1.0 (your e-mail)\"): hh requires HH-User-Agent".into());
        return Ok(());
    };
    let (http, params) = (ctx.http, ctx.params);
    for area in ctx.list("areas", &["kz"]) {
        for q in ctx.list("queries", &["c++"]) {
            ctx.unit(&format!("{area}:q={q}"), |unit| {
                for j in hh_items(http, params, &contact, &area, &q)? {
                    unit.new.push(hh_posting(&j, &area)?);
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

/// Newest first, up to `max_pages` pages.
fn hh_items(
    http: &Http,
    params: &Map<String, Value>,
    contact: &str,
    area: &str,
    q: &str,
) -> UnitResult<Vec<Value>> {
    let per_page = params.get("per_page").map_or_else(|| "50".into(), py_str);
    let period = params.get("period_days").filter(|v| truthy(v)).map(py_str);
    let mut all = Vec::new();
    for page in 0..integer(params.get("max_pages"), 3)? {
        let page_text = page.to_string();
        let mut query = vec![
            ("text", q),
            ("area", hh_area(area).0),
            ("per_page", &per_page),
            ("page", &page_text),
            ("order_by", "publication_time"),
        ];
        query.extend(period.as_deref().map(|days| ("period", days)));
        let data = http.get_value_with(
            "https://api.hh.ru/vacancies",
            &query,
            &[("HH-User-Agent", contact)],
        )?;
        all.extend_from_slice(items(&data, "items")?);
        if page + 1 >= integer(some(&data, "pages"), 1)? {
            break;
        }
    }
    Ok(all)
}

fn hh_posting(j: &Value, area: &str) -> UnitResult<Posting> {
    let id = must(j, "id")?;
    let title = text(j, "name").unwrap_or_default();
    let snippet = ["requirement", "responsibility"]
        .into_iter()
        .filter_map(|k| text(&j["snippet"], k));
    let description = html_to_text(&snippet.collect::<Vec<_>>().join(" "), false);
    let schedule = &j["schedule"]["id"];
    let extra = json!({"experience": j["experience"]["name"], "schedule": schedule});
    Ok(Posting {
        source: "hh".into(),
        kind: "aggregator".into(),
        company: text(&j["employer"], "name").unwrap_or_default(),
        url: text(j, "alternate_url").unwrap_or_else(|| format!("https://hh.kz/vacancy/{id}")),
        source_job_id: id,
        description: if description.is_empty() {
            title.clone()
        } else {
            description
        },
        title,
        location: text_or_null(&j["area"], "name"),
        country: hh_area(area).1.map(str::to_owned),
        remote: (schedule == "remote").then(|| "удалённо".into()),
        posted_at: iso_utc(&j["published_at"]),
        salary_text: salary(&j["salary"]),
        extra: extra.as_object().cloned().unwrap_or_default(),
        ..Posting::default()
    })
}

/// The first of these fields that says something; 0 and false do.
fn first<'v>(v: &'v Value, keys: &[&str]) -> Option<&'v Value> {
    let empty = |x: &Value| match x {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    };
    keys.iter().filter_map(|k| v.get(k)).find(|x| !empty(x))
}

/// The vacancies of an hh search page the laptop worker read: the page carries its state as JSON in a template. A page
/// without it is an error (another layout, a captcha, a sign-in page).
pub fn parse_hh_search(html: &str, url: &str) -> UnitResult<Vec<Posting>> {
    static STATE: LazyLock<PyRegex> = LazyLock::new(|| {
        let rx = r#"(?s)<template[^>]*id="HH-Lux-InitialState"[^>]*>(.*?)</template>"#;
        PyRegex::new(rx, false).expect("a valid built-in pattern")
    });
    let Some(json) = STATE.first_groups(html).next() else {
        return failed("hh: no HH-Lux-InitialState in the page (layout changed, captcha or login page?)");
    };
    let state: Value =
        serde_json::from_str(&unescape(json)).or_else(|e| failed(format!("JSONDecodeError: {e}")))?;
    let found = &state["vacancySearchResult"];
    if found.get("vacancies").is_none() {
        return failed("hh: no vacancySearchResult.vacancies in the page state");
    }
    let area = if url.contains("//hh.ru") { "ru" } else { "kz" };
    let vacancies = items_or_none(found, "vacancies").iter();
    Ok(vacancies.filter_map(|v| hh_page_posting(v, area)).collect())
}

fn hh_page_posting(v: &Value, area: &str) -> Option<Posting> {
    let id = py_str(first(v, &["vacancyId", "id"])?);
    let title = text(v, "name").unwrap_or_default();
    let pay = &v["compensation"];
    let published =
        some(pay, "noCompensation").is_none() && (some(pay, "from").or(some(pay, "to"))).is_some();
    let currency = some(pay, "currencyCode").or(some(pay, "currency"));
    let pay = json!({"from": pay["from"], "to": pay["to"], "currency": currency});
    let snippet = ["req", "resp", "requirement", "responsibility"]
        .into_iter()
        .filter_map(|k| text(&v["snippet"], k));
    let description = html_to_text(&snippet.collect::<Vec<_>>().join(" "), false);
    let inner = |v: &Value, key: &str| if v.is_object() { v[key].clone() } else { v.clone() };
    let time = inner(&v["publicationTime"], "$");
    let schedule = some(v, "@workSchedule")
        .cloned()
        .unwrap_or_else(|| inner(&v["workSchedule"], "id"));
    let remote = schedule == "remote"
        || items_or_none(v, "workFormats")
            .iter()
            .any(|x| inner(x, "@workFormat") == "REMOTE");
    let link = text(&v["links"], "desktop").unwrap_or_else(|| format!("https://hh.{area}/vacancy/{id}"));
    let extra = json!({"schedule": schedule, "via": "worker"});
    Some(Posting {
        source: "hh".into(),
        kind: "aggregator".into(),
        company: first(&v["company"], &["visibleName", "name"])
            .map(py_str)
            .unwrap_or_default(),
        url: link.split('?').next().unwrap_or_default().to_owned(),
        source_job_id: id,
        description: if description.is_empty() {
            title.clone()
        } else {
            description
        },
        title,
        location: text_or_null(&v["area"], "name"),
        country: hh_area(area).1.map(str::to_owned),
        remote: remote.then(|| "удалённо".into()),
        posted_at: Some(&time).filter(|t| truthy(t)).and_then(iso_utc),
        salary_text: published.then(|| salary(&pay)).flatten(),
        extra: extra.as_object().cloned().unwrap_or_default(),
        ..Posting::default()
    })
}

/// The search pages the laptop worker opens in its logged-in browser (the API refuses the VM's address).
pub fn hh_search_urls(ctx_params: &Map<String, Value>) -> Result<Vec<String>> {
    let list = |key: &str, default: &str| match ctx_params.get(key) {
        Some(Value::Array(all)) => all.iter().map(py_str).collect(),
        _ => vec![default.to_owned()],
    };
    let pages = integer(ctx_params.get("max_pages"), 2)
        .map_err(|_| Error::Invalid("hh: max_pages is not a number".into()))?;
    let period = ctx_params.get("period_days").filter(|v| truthy(v)).map(py_str);
    let mut urls = Vec::new();
    for area in list("areas", "kz") {
        let host = if area == "ru" { "hh.ru" } else { "hh.kz" };
        for q in list("queries", "c++") {
            for page in 0..pages {
                let page = page.to_string();
                let mut query = vec![
                    ("text", q.as_str()),
                    ("area", hh_area(&area).0),
                    ("order_by", "publication_time"),
                    ("items_on_page", "50"),
                    ("page", &page),
                ];
                query.extend(period.as_deref().map(|days| ("search_period", days)));
                urls.push(format!("https://{host}/search/vacancy?{}", urlencode(&query)));
            }
        }
    }
    Ok(urls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn salaries() {
        for (s, want) in [
            (
                json!({"from": 100, "to": 200, "currency": "RUR"}),
                Some("100–200 RUR"),
            ),
            (
                json!({"from": 100, "to": null, "currency": "KZT"}),
                Some("от 100 KZT"),
            ),
            (json!({"from": null, "to": 200}), Some("до 200")),
            (json!({"from": null, "to": null, "currency": "RUR"}), None),
            (json!(null), None),
        ] {
            assert_eq!(salary(&s).as_deref(), want, "{s}");
        }
    }

    #[test]
    fn worker_search_pages() {
        let params = json!({"areas": ["ru"], "queries": ["c++ dev"], "max_pages": 1, "period_days": 3});
        assert_eq!(
            hh_search_urls(params.as_object().unwrap()).unwrap(),
            [
                "https://hh.ru/search/vacancy?text=c%2B%2B+dev&area=113&order_by=publication_time&items_on_page=50&page=0&search_period=3"
            ]
        );
    }
}
