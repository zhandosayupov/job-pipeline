//! Community sources (`adapters/sources/community.py`): Hacker News "Who is hiring" and public Telegram channels
//! (t.me/s, no login).

use std::collections::HashSet;
use std::sync::LazyLock;

use jobpipe_core::Result;
use jobpipe_core::pystr::{PyRegex, splitlines, squeeze, strip};
use serde_json::{Value, json};

use crate::geo::country_from_location;
use crate::hn_apply::apply_target;
use crate::html::{self, Attrs, Handler, html_to_text, unescape};
use crate::posting::Posting;
use crate::source::{Ctx, UnitResult, failed, iso_utc, items, must, text};
use crate::text::clip;

pub fn hacker_news(ctx: &mut Ctx) -> Result<()> {
    let http = ctx.http;
    let mut story = None;
    ctx.unit("story", |_| {
        let params = [("tags", "story,author_whoishiring"), ("hitsPerPage", "5")];
        let data = http.get_value("https://hn.algolia.com/api/v1/search_by_date", &params)?;
        let title = |h: &&Value| {
            text(h, "title")
                .unwrap_or_default()
                .to_lowercase()
                .contains("who is hiring")
        };
        match items(&data, "hits")?.iter().find(title) {
            Some(h) => story = Some(must(h, "objectID")?),
            None => return failed("ValueError: no 'Who is hiring' story found"),
        }
        Ok(())
    })?;
    let Some(story) = story else { return Ok(()) };
    let mut seen = HashSet::new();
    for q in ctx.list("queries", &["c++", "visa", "relocation", "remote"]) {
        ctx.unit(&format!("q={q}"), |unit| {
            let tags = format!("comment,story_{story}");
            let params = [("tags", tags.as_str()), ("query", &q), ("hitsPerPage", "100")];
            let data = http.get_value("https://hn.algolia.com/api/v1/search", &params)?;
            for c in items(&data, "hits")? {
                // top-level comments only: replies are not job posts
                if crate::source::py_str(&c["parent_id"]) == story && seen.insert(must(c, "objectID")?) {
                    unit.new.push(hn_comment(c)?);
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn hn_comment(c: &Value) -> UnitResult<Posting> {
    static BAR: LazyLock<PyRegex> = LazyLock::new(|| PyRegex::new(r"\s+\|\s+", false).expect("valid"));
    static NOT_A_PLACE: LazyLock<PyRegex> =
        LazyLock::new(|| PyRegex::new(r"remote|onsite|on-site|full[- ]time|\$|€|visa", true).expect("valid"));
    static REMOTE: LazyLock<PyRegex> = LazyLock::new(|| PyRegex::new("remote", true).expect("valid"));
    let raw = c["comment_text"].as_str().unwrap_or("");
    let description = html_to_text(raw, false);
    let first = description.split('\n').next().unwrap_or("");
    let parts: Vec<&str> = BAR
        .split(first)
        .into_iter()
        .map(strip)
        .filter(|p| !p.is_empty())
        .collect();
    let title = parts.get(1).map_or_else(|| clip(first, 120), |t| (*t).to_owned());
    let location = parts.iter().skip(2).find(|p| !NOT_A_PLACE.is_match(p));
    let id = must(c, "objectID")?;
    Ok(Posting {
        source: "hn".into(),
        kind: "community".into(),
        company: clip(parts.first().unwrap_or(&""), 80),
        title: clip(&title, 160),
        url: format!("https://news.ycombinator.com/item?id={id}"),
        source_job_id: id,
        location: location.map(|l| (*l).to_owned()),
        country: country_from_location(location.copied()).map(str::to_owned),
        remote: parts.iter().find(|p| REMOTE.is_match(p)).map(|p| (*p).to_owned()),
        posted_at: iso_utc(&c["created_at"]),
        extra: apply_target(raw),
        description,
        ..Posting::default()
    })
}

// --- Telegram --------------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct Post {
    pub id: String,
    pub text: String,
    pub datetime: Option<String>,
    /// Links out of Telegram. The preview turns every address into a link, so a post without one has no form.
    pub links: Vec<String>,
}

/// Collects the posts of the t.me/s/<channel> preview.
#[derive(Default)]
struct Preview {
    posts: Vec<Post>,
    in_text: bool,
    depth: usize,
}

impl Handler for Preview {
    const ATTRS: bool = true;
    const CLOSE: bool = false; // a page cut off in the middle: its last, unfinished text is not a post

    fn start(&mut self, tag: &str, attrs: &Attrs) {
        let class = |name: &str| {
            attrs
                .get("class")
                .is_some_and(|c| jobpipe_core::pystr::split(c).any(|w| w == name))
        };
        match tag {
            "div" => {
                if let Some(id) = attrs.get("data-post").filter(|_| class("tgme_widget_message")) {
                    self.posts.push(Post {
                        id: id.to_owned(),
                        ..Post::default()
                    });
                }
                if self.in_text {
                    self.depth += 1;
                } else if !self.posts.is_empty() && class("tgme_widget_message_text") {
                    (self.in_text, self.depth) = (true, 1);
                }
            }
            "br" => self.data("\n", false),
            "a" => {
                static OUT: LazyLock<PyRegex> = LazyLock::new(|| {
                    PyRegex::new(r"^https?://(?!(?:t|telegram)\.me(?:/|$))", true).expect("a valid pattern")
                });
                if let Some((post, href)) = self.posts.last_mut().zip(attrs.get("href"))
                    && self.in_text
                    && OUT.is_match(href)
                    && !post.links.iter().any(|l| l == href)
                {
                    post.links.push(href.to_owned());
                }
            }
            "time" => {
                if let Some((post, at)) = self
                    .posts
                    .last_mut()
                    .zip(attrs.get("datetime").filter(|d| !d.is_empty()))
                {
                    post.datetime.get_or_insert_with(|| at.to_owned());
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: &str) {
        if tag == "div" && self.in_text {
            self.depth -= 1;
            self.in_text = self.depth > 0;
        }
    }

    fn data(&mut self, raw: &str, decode: bool) {
        if let Some(post) = self.posts.last_mut().filter(|_| self.in_text) {
            if decode {
                post.text.push_str(&unescape(raw));
            } else {
                post.text.push_str(raw);
            }
        }
    }
}

pub fn read_preview(page: &str) -> Vec<Post> {
    let mut p = Preview::default();
    html::parse(page, &mut p);
    p.posts.retain_mut(|post| {
        let lines: Vec<String> = splitlines(&post.text).into_iter().map(squeeze).collect();
        post.text = strip(&lines.join("\n")).to_owned();
        post.links.truncate(10);
        !post.text.is_empty()
    });
    p.posts
}

/// Public channels through the web preview; remembers the last post of each channel.
pub fn telegram(ctx: &mut Ctx) -> Result<()> {
    let http = ctx.http;
    for channel in ctx.list("channels", &[]) {
        let key = format!("last_id:{channel}");
        let last = ctx.cursors.get(&key).map_or(Some(0), |v| v.parse::<i64>().ok());
        ctx.unit(&channel, |unit| {
            let Some(last) = last else {
                return failed("ValueError: the stored post id is not a number");
            };
            let mut newest = last;
            for post in read_preview(&http.get_text(&format!("https://t.me/s/{channel}"), &[])?) {
                let id = post.id.rsplit('/').next().unwrap_or("");
                let Ok(id) = id.parse::<i64>() else {
                    return failed(format!(
                        "ValueError: invalid literal for int() with base 10: '{id}'"
                    ));
                };
                if id <= last {
                    continue;
                }
                newest = newest.max(id);
                unit.new.push(Posting {
                    source: "telegram".into(),
                    kind: "community".into(),
                    source_job_id: format!("{channel}:{id}"),
                    title: clip(post.text.split('\n').next().unwrap_or(""), 160),
                    url: format!("https://t.me/{channel}/{id}"),
                    description: post.text,
                    posted_at: post.datetime.and_then(|d| iso_utc(&Value::String(d))),
                    extra: json!({"channel": channel, "links": post.links})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    ..Posting::default()
                });
            }
            unit.cursors.push((key, newest.to_string()));
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::shown;

    #[test]
    fn a_channel_page() {
        let page = concat!(
            r#"<div class="tgme_widget_message js-widget_message" data-post="ch/5"><div class="x">"#,
            r#"<div class="tgme_widget_message_text js-message_text">Hiring <b>C++</b> dev<br/>Remote &amp; visa</div>"#,
            r#"</div><time datetime="2026-11-20T10:00:00+00:00"></time></div>"#
        );
        let posts = read_preview(page);
        assert_eq!(posts.len(), 1);
        assert_eq!(
            (posts[0].id.as_str(), posts[0].text.as_str()),
            ("ch/5", "Hiring C++ dev\nRemote & visa")
        );
        assert_eq!(posts[0].datetime.as_deref(), Some("2026-11-20T10:00:00+00:00"));
    }

    #[test]
    fn a_who_is_hiring_comment() {
        let c = json!({"objectID": "1", "created_at": "2026-11-01T10:00:00Z", "comment_text":
            "Acme Trading | Senior C++ Engineer | Amsterdam, Netherlands | ONSITE | Visa<p>We sponsor visas."});
        let p = hn_comment(&c).unwrap();
        assert_eq!(
            (p.company.as_str(), p.title.as_str()),
            ("Acme Trading", "Senior C++ Engineer")
        );
        assert_eq!(
            (p.location.as_deref(), p.country.as_deref()),
            (Some("Amsterdam, Netherlands"), Some("NL"))
        );
        assert_eq!(shown(&c, "objectID"), p.source_job_id);
    }
}
