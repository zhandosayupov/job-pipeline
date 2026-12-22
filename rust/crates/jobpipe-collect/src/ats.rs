//! Company job boards on hosted ATSes (`adapters/sources/ats.py`), one unit per company from companies.yaml. These
//! boards list every open job, so a job missing from a later fetch has closed. Greenhouse has its own reader.

use std::collections::HashSet;

use jobpipe_core::Result;
use jobpipe_core::config::Company;
use serde_json::{Value, json};

use crate::geo::to_iso2;
use crate::greenhouse;
use crate::html::html_to_text;
use crate::posting::Posting;
use crate::source::{
    Ctx, UnitResult, each_item, iso_utc, items_or_none, must, py_str, shown, some, text, text_or_null,
};

struct Board {
    name: &'static str,
    url: &'static str,
    params: &'static [(&'static str, &'static str)],
    /// The field with the jobs; None when the answer is the list.
    list: Option<&'static str>,
    id: &'static str,
    listed: fn(&Value) -> bool,
    /// Everything but the source, the id and the company.
    posting: fn(&Value) -> Posting,
}

pub fn ashby(ctx: &mut Ctx) -> Result<()> {
    let board = Board {
        name: "ashby",
        url: "https://api.ashbyhq.com/posting-api/job-board/",
        params: &[("includeCompensation", "true")],
        list: Some("jobs"),
        id: "id",
        listed: |j| j["isListed"] != false,
        posting: |j| Posting {
            title: text(j, "title").unwrap_or_default(),
            url: text(j, "jobUrl").unwrap_or_default(),
            description: text(j, "descriptionPlain")
                .unwrap_or_else(|| html_to_text(j["descriptionHtml"].as_str().unwrap_or(""), false)),
            location: text_or_null(j, "location"),
            country: to_iso2(j["address"]["postalAddress"]["addressCountry"].as_str()).map(str::to_owned),
            remote: text(j, "workplaceType").or_else(|| some(j, "isRemote").map(|_| "Remote".into())),
            posted_at: iso_utc(&j["publishedAt"]),
            salary_text: text_or_null(&j["compensation"], "compensationTierSummary"),
            ..Posting::default()
        },
    };
    boards(ctx, &board)
}

pub fn lever(ctx: &mut Ctx) -> Result<()> {
    let board = Board {
        name: "lever",
        url: "https://api.lever.co/v0/postings/",
        params: &[("mode", "json")],
        list: None,
        id: "id",
        listed: |_| true,
        posting: |j| {
            let lists = items_or_none(j, "lists").iter().map(|x| {
                let body = html_to_text(x["content"].as_str().unwrap_or(""), false);
                format!("{}\n{body}", shown(x, "text"))
            });
            let lists = lists.collect::<Vec<_>>().join("\n");
            let parts = [
                text(j, "descriptionPlain"),
                Some(lists),
                text(j, "additionalPlain"),
            ];
            let parts: Vec<_> = parts.into_iter().flatten().filter(|p| !p.is_empty()).collect();
            let sr = &j["salaryRange"];
            let salary = some(sr, "min").zip(some(sr, "max")).map(|(lo, hi)| {
                let all = format!("{}–{} {}", py_str(lo), py_str(hi), shown(sr, "currency"));
                all.trim().to_owned()
            });
            Posting {
                title: text(j, "text").unwrap_or_default(),
                url: text(j, "hostedUrl").unwrap_or_default(),
                description: parts.join("\n"),
                location: text_or_null(&j["categories"], "location"),
                country: to_iso2(j["country"].as_str()).map(str::to_owned),
                remote: text_or_null(j, "workplaceType"),
                posted_at: iso_utc(&j["createdAt"]),
                salary_text: salary,
                ..Posting::default()
            }
        },
    };
    boards(ctx, &board)
}

/// apply.workable.com's public widget API.
pub fn workable(ctx: &mut Ctx) -> Result<()> {
    let board = Board {
        name: "workable",
        url: "https://apply.workable.com/api/v1/widget/accounts/",
        params: &[("details", "true")],
        list: Some("jobs"),
        id: "shortcode",
        listed: |_| true,
        posting: |j| {
            let title = text(j, "title").unwrap_or_default();
            let place: Vec<_> = [text(j, "city"), text(j, "country")]
                .into_iter()
                .flatten()
                .collect();
            let country = match items_or_none(j, "locations") {
                [one] => text(one, "countryCode"),
                _ => None,
            };
            let description = html_to_text(j["description"].as_str().unwrap_or(""), false);
            let extra = json!({"department": j["department"], "employment": j["employment_type"]});
            Posting {
                url: text(j, "url")
                    .or_else(|| text(j, "shortlink"))
                    .unwrap_or_default(),
                description: if description.is_empty() {
                    title.clone()
                } else {
                    description
                },
                title,
                location: (!place.is_empty()).then(|| place.join(", ")),
                country,
                remote: (shown(j, "telecommuting").to_lowercase() == "true").then(|| "remote".into()),
                posted_at: iso_utc(&j["published_on"]),
                extra: extra.as_object().cloned().unwrap_or_default(),
                ..Posting::default()
            }
        },
    };
    boards(ctx, &board)
}

fn boards(ctx: &mut Ctx, board: &Board) -> Result<()> {
    each_company(ctx, board.name, |http, c, known, unit| {
        let url = format!("{}{}", board.url, c.token);
        let (mut old, mut new) = (Vec::new(), Vec::new());
        let read = http.get_json(&url, board.params, |body| {
            old.clear();
            new.clear();
            each_item(body, board.list, &mut |j| {
                if !(board.listed)(&j) {
                    return Ok(());
                }
                let job = format!("{}:{}", c.token, must(&j, board.id)?);
                let id = format!("{}:{job}", board.name);
                if known.contains(&id) {
                    old.push(id);
                } else {
                    new.push(Posting {
                        source: board.name.into(),
                        kind: "ats".into(),
                        source_job_id: job,
                        company: c.name.clone(),
                        ..(board.posting)(&j)
                    });
                }
                Ok(())
            })
        });
        let read = read?;
        (unit.known, unit.new) = (old, new);
        read
    })
}

pub fn greenhouse(ctx: &mut Ctx) -> Result<()> {
    each_company(ctx, greenhouse::NAME, |http, c, known, unit| {
        let board = greenhouse::fetch(http, c, known)?;
        (unit.known, unit.new) = (board.known, board.new);
        board.error.map_or(Ok(()), crate::source::failed)
    })
}

/// One unit per company; a board read to the end is complete.
fn each_company(
    ctx: &mut Ctx,
    source: &str,
    read: impl Fn(&jobpipe_core::http::Http, &Company, &HashSet<String>, &mut crate::source::Unit) -> UnitResult,
) -> Result<()> {
    let http = ctx.http;
    for c in std::mem::take(&mut ctx.companies) {
        let prefix = format!("{source}:{}", c.token);
        let known = (ctx.known)(&prefix)?;
        ctx.unit(&c.token, |unit| {
            read(http, c, &known, unit)?;
            let all = unit.known.iter().cloned().chain(unit.new.iter().map(Posting::id));
            unit.complete = Some((prefix, all.collect()));
            Ok(())
        })?;
    }
    Ok(())
}
