//! How a Hacker News «Who is hiring» post wants the application (`services/hn_apply.py`, ADR 0047): a link to a form,
//! or an e-mail. A link wins over an address. An address is «plain» only when the post asks for nothing beyond a CV:
//! anything else goes to the owner, who is never guessed for.

use std::sync::LazyLock;

use jobpipe_core::pystr::PyRegex;
use serde_json::{Map, Value, json};

use crate::html::unescape;

struct Patterns {
    ats: PyRegex,
    href: PyRegex,
    not_a_form: PyRegex,
    email: PyRegex,
    obfuscated: PyRegex,
    dot: PyRegex,
    apply: PyRegex,
    apply_word: PyRegex,
    questions_only: PyRegex,
    hn: PyRegex,
    extra: PyRegex,
    paragraph: PyRegex,
    line_break: PyRegex,
    tag: PyRegex,
}

static RX: LazyLock<Patterns> = LazyLock::new(|| {
    let i = |p: &str| PyRegex::new(p, true).expect("a valid built-in pattern");
    Patterns {
        ats: i(
            r"\Ahttps?://(?:[\w-]+\.)*(?:greenhouse\.io|grnh\.se|lever\.co|ashbyhq\.com|recruitee\.com|workable\.com)/",
        ),
        href: i(r#"href="([^"]+)""#),
        not_a_form: i(
            r"\Ahttps?://(?:[\w-]+\.)*(?:ycombinator\.com|github\.com|linkedin\.com|youtube\.com)/",
        ),
        email: i(r"[\w.+-]+@[\w-]+(?:\.[\w-]+)+"),
        obfuscated: i(
            r"([\w.+-]+)\s*[\[(]\s*at\s*[\])]\s*([\w-]+(?:(?:\.|\s*[\[(]\s*dot\s*[\])]\s*)[\w-]+)+)",
        ),
        dot: PyRegex::new(r"\s*[\[(]\s*dot\s*[\])]\s*", false).expect("a valid built-in pattern"),
        apply: i(r"\b(apply|applications?|resume|résumé|cv|send|e-?mail|reach|contact)\b"),
        apply_word: i(r"\bapply\b"),
        questions_only: i(r"\A\W*(questions?|press|support)\b"),
        hn: i(r#"(please\s+)?(mention(ing)?|say you saw it on)\s+["']?(hn|hacker ?news)["']?"#),
        extra: i(
            r"subject|includ|answer|tell (us|me)|blurb|loom|github|portfolio|cover letter|code you|something you|mention|write|introduc|\bintro\b|why |link|must|based in|and any|:\s*$",
        ),
        paragraph: i(r"<p>|<br\s*/?>"),
        line_break: i(r"<p>|<br\s*/?>|<pre>"),
        tag: i(r"<[^>]+>"),
    }
});

fn plain_text(html: &str) -> String {
    unescape(&RX.tag.replace(&RX.line_break.replace(html, "\n"), "")).into_owned()
}

/// `name [at] host [dot] com` written out.
fn clear_addresses(line: &str) -> String {
    let (mut out, mut from) = (String::with_capacity(line.len()), 0);
    for g in RX.obfuscated.captures_iter(line) {
        let [Some((a, b)), Some(name), Some(host)] = g[..] else {
            continue;
        };
        out.push_str(&line[from..a]);
        out.push_str(&line[name.0..name.1]);
        out.push('@');
        out.push_str(&RX.dot.replace(&line[host.0..host.1], "."));
        from = b;
    }
    out.push_str(&line[from..]);
    out
}

/// `{"apply_url": ...}`, `{"apply_email": ..., "email_plain": bool}` or `{}`.
pub fn apply_target(comment_html: &str) -> Map<String, Value> {
    let rx = &*RX;
    let object = |v: Value| v.as_object().cloned().unwrap_or_default();
    let mut links = Vec::new();
    for paragraph in rx.paragraph.split(comment_html) {
        for url in rx.href.first_groups(paragraph) {
            let url = unescape(url).into_owned();
            if url.starts_with("https://") {
                links.push((url, paragraph));
            }
        }
    }
    let ats = links.iter().find(|(url, _)| rx.ats.is_match(url));
    let form = ats.or_else(|| {
        links.iter().find(|(url, paragraph)| {
            rx.apply_word.is_match(&plain_text(paragraph)) && !rx.not_a_form.is_match(url)
        })
    });
    if let Some((url, _)) = form {
        return object(json!({"apply_url": url}));
    }
    let mut found: Vec<(String, bool)> = Vec::new();
    for line in plain_text(comment_html).split('\n') {
        let clear = clear_addresses(line);
        if rx.questions_only.is_match(&clear) || !rx.apply.is_match(&clear) {
            continue;
        }
        let plain = !rx
            .extra
            .is_match(&rx.hn.replace(&rx.email.replace(&clear, ""), ""));
        for (a, b) in rx.email.find_iter(&clear) {
            let address = clear[a..b].trim_end_matches('.').to_lowercase();
            match found.iter_mut().find(|(known, _)| *known == address) {
                Some((_, all_plain)) => *all_plain &= plain,
                None => found.push((address, plain)),
            }
        }
    }
    match &found[..] {
        [(address, plain)] => object(json!({"apply_email": address, "email_plain": plain})),
        _ => Map::new(), // none, or several to choose from
    }
}
