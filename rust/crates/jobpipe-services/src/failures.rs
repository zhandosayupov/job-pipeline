//! Failed applications in the daily digest (`services/failures.py`, ADR 0038): one summary a day, grouped by cause,
//! with what has become of each application since. Nothing here changes how a failure is handled.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use jobpipe_core::Result;
use jobpipe_core::clock::{Clock, iso, shift};
use jobpipe_core::control::{get_flag, set_flag};
use jobpipe_core::http::split_url;
use jobpipe_core::pystr::{PyRegex, head, squeeze};
use rusqlite::{Connection, params};
use serde_json::Value;

const REPORTED: &str = "failures.reported_at";
const WINDOW_H: f64 = 24.0;
const MAX_CAUSES: usize = 8;
const MANUAL_LINKS: usize = 8;
/// Hours a stuck site is left alone after its latest failure.
pub const STUCK_H: i64 = 24;
const STUCK_LOOK_DAYS: f64 = 14.0;
/// Causes that are the site's, whatever the job. A question nobody answered says nothing about the next form, and a
/// lost connection or a closed browser is the laptop's.
const SITE_CAUSES: [&str; 6] = ["left_form", "login", "captcha", "submit_button", "hh", "timeout"];

/// Key, pattern on the error text, label. The first match wins.
const CAUSES: [(&str, &str, &str); 13] = [
    (
        "left_form",
        r"not on the application form any more",
        "страница ушла с формы",
    ),
    ("login", r"sign in|sign-in|log in", "нужен вход на сайте"),
    (
        "no_form",
        r"no form fields|no apply link",
        "нет формы и ссылки Apply (пост, письмо)",
    ),
    ("captcha", r"captcha|bot check", "капча или проверка на бота"),
    ("limit", r"company application limit", "лимит заявок в компании"),
    (
        "empty_required",
        r"required fields still empty",
        "обязательные поля остались пустыми",
    ),
    (
        "refused",
        r"form was refused|refused the response",
        "сайт отклонил форму",
    ),
    (
        "submit_button",
        r"submit selector not found|submit button could not be clicked|no response button",
        "кнопка отправки не нашлась или не нажалась",
    ),
    ("no_option", r"no option '", "в списке нет нужного варианта"),
    ("hh", r"^hh\b", "hh: окно отклика"),
    (
        "closed",
        r"has been closed|TargetClosed|closed during the task",
        "браузер воркера закрылся посреди задачи",
    ),
    (
        "network",
        r"ReadError|ConnectError|ConnectTimeout|RemoteProtocolError|ConnectionError|WinError",
        "связь ноутбука с сервером оборвалась",
    ),
    ("timeout", r"timeout|timed out", "таймаут на странице"),
];

struct Failed {
    app_id: String,
    error: String,
    state: String,
    manual: bool,
    company: String,
    title: String,
    url: String,
    place: String,
}

pub fn classify(error: &str) -> (&'static str, &'static str) {
    static PATTERNS: LazyLock<Vec<PyRegex>> = LazyLock::new(|| {
        let compile = |c: &(&str, &str, &str)| PyRegex::new(c.1, true).expect("a valid pattern");
        CAUSES.iter().map(compile).collect()
    });
    let hit = CAUSES
        .iter()
        .zip(PATTERNS.iter())
        .find(|(_, p)| p.is_match(error));
    hit.map_or(("other", "прочее"), |((key, _, label), _)| (key, label))
}

/// The platform, or the host for the generic applier.
pub fn place(platform: Option<&str>, url: &str) -> String {
    if let Some(p) = platform.filter(|p| !p.is_empty() && *p != "generic") {
        return p.to_owned();
    }
    let host = split_url(url).1.rsplit('@').next().unwrap_or("");
    let host = host.split(':').next().unwrap_or("").to_lowercase();
    match host.strip_prefix("www.").unwrap_or(&host) {
        "" => "?".to_owned(),
        host => host.to_owned(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// The applications that failed in [since, until), each by its latest failure, oldest first.
fn collect(conn: &Connection, since: &str, until: &str) -> Result<Vec<Failed>> {
    let mut q = conn.prepare(
        "SELECT e.entity_id, e.data_json, a.state, a.data_json, j.company, j.title, j.url FROM events e \
         JOIN applications a ON a.id = e.entity_id JOIN jobs j ON j.id = a.job_id \
         WHERE e.entity = 'application' AND e.kind = 'transition' AND e.to_state = 'apply_failed' \
         AND json_extract(e.data_json, '$.error') IS NOT NULL AND e.ts >= ? AND e.ts < ? ORDER BY e.ts, e.id",
    )?;
    let mut rows = q.query(params![since, until])?;
    let mut out: Vec<Failed> = Vec::new();
    while let Some(r) = rows.next()? {
        let json = |i| -> rusqlite::Result<Value> {
            Ok(serde_json::from_str(&r.get::<_, String>(i)?).unwrap_or_default())
        };
        let text = |i| -> rusqlite::Result<String> { Ok(r.get::<_, Option<String>>(i)?.unwrap_or_default()) };
        let (event, app, url) = (json(1)?, json(3)?, text(6)?);
        let error = match &event["error"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let f = Failed {
            app_id: r.get(0)?,
            error,
            state: r.get(2)?,
            manual: truthy(app.get("owner_manual")),
            company: text(4)?,
            title: text(5)?,
            place: place(app["platform"].as_str(), &url),
            url,
        };
        out.retain(|o| o.app_id != f.app_id);
        out.push(f);
    }
    Ok(out)
}

/// Sites where the last `after` applications or more failed for the same reason of the site's own and nothing went out
/// in between: how many, and the cause in words. Such a site is left alone for [`STUCK_H`] hours after its latest
/// failure; then one more failure starts the next wait, and one success ends it. With `waited`, also the sites whose
/// wait is over and which have not shown yet that they work: they get one application at a time.
pub fn stuck_sites(
    conn: &Connection,
    clock: &dyn Clock,
    after: Option<i64>,
    waited: bool,
) -> Result<HashMap<String, (usize, &'static str)>> {
    let Some(after) = after.filter(|n| *n != 0) else {
        return Ok(HashMap::new());
    };
    let mut q = conn.prepare(
        "SELECT e.entity_id, e.ts, e.to_state, json_extract(e.data_json, '$.error'), \
         json_extract(a.data_json, '$.platform'), j.url FROM events e \
         JOIN applications a ON a.id = e.entity_id JOIN jobs j ON j.id = a.job_id \
         WHERE e.entity = 'application' AND e.kind = 'transition' AND e.to_state IN ('apply_failed', 'applied') \
         AND e.actor != 'owner' AND e.ts >= ? ORDER BY e.id DESC",
    )?;
    let now = clock.now();
    let fresh = iso(shift(now, STUCK_H as f64 * -3600.0));
    let mut rows = q.query([iso(shift(now, STUCK_LOOK_DAYS * -86400.0))])?;
    let mut failing: HashMap<String, ((&str, &'static str), HashSet<String>)> = HashMap::new();
    let mut ended = HashSet::new();
    // the newest first
    while let Some(r) = rows.next()? {
        let (app, ts, state): (String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
        let (error, platform, url): (Option<String>, Option<String>, Option<String>) =
            (r.get(3)?, r.get(4)?, r.get(5)?);
        let site = place(platform.as_deref(), url.as_deref().unwrap_or(""));
        let failed = state == "apply_failed";
        if ended.contains(&site) || (failed && error.is_none()) {
            continue;
        }
        let cause = error.filter(|_| failed).map(|e| classify(&e));
        let cause = cause.filter(|(key, _)| SITE_CAUSES.contains(key));
        match (failing.get_mut(&site), cause) {
            (Some((same, apps)), Some(cause)) if *same == cause => {
                apps.insert(app);
            }
            (None, Some(cause)) if waited || ts >= fresh => {
                failing.insert(site, (cause, HashSet::from([app])));
            }
            _ => {
                ended.insert(site);
            }
        }
    }
    let enough = |n: usize| i64::try_from(n).is_ok_and(|n| n >= after);
    Ok(failing
        .into_iter()
        .filter(|(_, (_, apps))| enough(apps.len()))
        .map(|(site, ((_, label), apps))| (site, (apps.len(), label)))
        .collect())
}

/// What has become of the application since.
fn outcome(f: &Failed) -> &'static str {
    match f.state.as_str() {
        "applied" => "sent",
        "awaiting_approval" | "submit_unknown" => "manual",
        "apply_failed" if f.manual => "manual",
        "apply_failed" => "retry",
        "withdrawn" => "dropped",
        _ => "busy",
    }
}

/// What the site or the form said, in a few words, without Playwright's call log.
fn detail(key: &str, f: &Failed) -> String {
    let text = f.error.split("Call log").next().unwrap_or("");
    let text = match (key, text.split_once(':')) {
        ("empty_required" | "refused", Some((_, after))) => after,
        ("no_option" | "other", _) => text,
        _ => return String::new(),
    };
    head(&squeeze(text), 80).to_owned()
}

/// Groups in the order they first appear, the largest first.
fn counted<K: PartialEq, T>(items: &[T], key: impl Fn(&T) -> K) -> Vec<(K, Vec<&T>)> {
    let mut out: Vec<(K, Vec<&T>)> = Vec::new();
    for item in items {
        let k = key(item);
        match out.iter_mut().find(|(o, _)| *o == k) {
            Some((_, group)) => group.push(item),
            None => out.push((k, vec![item])),
        }
    }
    out.sort_by_key(|(_, group)| std::cmp::Reverse(group.len()));
    out
}

fn line(key: &str, label: &str, fs: &[&Failed]) -> String {
    let places: Vec<String> = counted(fs, |f| f.place.clone())
        .iter()
        .take(3)
        .map(|(p, group)| format!("{p} {}", group.len()))
        .collect();
    let last = fs[fs.len() - 1];
    let example = format!("{} — {}", last.company, last.title);
    let mut example = example.trim_matches([' ', '—']).to_owned();
    let detail = detail(key, last);
    if !detail.is_empty() {
        example += &format!(": {detail}");
    }
    let mut out = format!(
        "• {label}: {} ({}), напр. {}",
        fs.len(),
        places.join(", "),
        head(&example, 130)
    );
    if key == "no_form" {
        // for the owner's hands: he needs the links
        let with_link: Vec<&&Failed> = fs.iter().filter(|f| !f.url.is_empty()).collect();
        let shown = &with_link[with_link.len().saturating_sub(MANUAL_LINKS)..];
        for f in shown {
            out += &format!("\n   {}", f.url);
        }
        if fs.len() > shown.len() {
            let rest = fs.len() - shown.len();
            out += &format!("\n   …и ещё {rest} (после третьей попытки будут в /pending)");
        }
    }
    out
}

/// The text for the digest and /failures, or None when nothing failed in the window.
pub fn summary(conn: &Connection, since: &str, until: &str) -> Result<Option<String>> {
    let items = collect(conn, since, until)?;
    if items.is_empty() {
        return Ok(None);
    }
    let outcomes = [
        ("sent", "ушли при повторе"),
        ("retry", "повторю сама"),
        ("manual", "ждут тебя в /pending"),
        ("dropped", "сняты"),
        ("busy", "в работе"),
    ];
    let parts: Vec<String> = outcomes
        .iter()
        .map(|(key, label)| (label, items.iter().filter(|f| outcome(f) == *key).count()))
        .filter(|(_, n)| *n > 0)
        .map(|(label, n)| format!("{label} {n}"))
        .collect();
    let mut out = vec![format!(
        "Не вышло с прошлой сводки: {}. Сейчас: {}.",
        items.len(),
        parts.join(", ")
    )];
    let causes = counted(&items, |f| classify(&f.error));
    out.extend(
        causes
            .iter()
            .take(MAX_CAUSES)
            .map(|((key, label), fs)| line(key, label, fs)),
    );
    if causes.len() > MAX_CAUSES {
        let rest = &causes[MAX_CAUSES..];
        let apps: usize = rest.iter().map(|(_, fs)| fs.len()).sum();
        out.push(format!("…и ещё причин: {}, заявок: {apps}", rest.len()));
    }
    Ok(Some(out.join("\n")))
}

/// Where the next summary starts: where the last one that reached the owner ended, else a day back.
pub fn window_start(conn: &Connection, clock: &dyn Clock) -> Result<String> {
    let said = get_flag(conn, REPORTED)?.filter(|v| !v.is_empty());
    Ok(said.unwrap_or_else(|| iso(shift(clock.now(), -WINDOW_H * 3600.0))))
}

pub fn mark_reported(conn: &Connection, clock: &dyn Clock, until: &str) -> Result<()> {
    set_flag(conn, clock, REPORTED, until, "digest")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn causes_and_places() {
        assert_eq!(
            classify("Location: no option 'Almaty' in the list").0,
            "no_option"
        );
        assert_eq!(classify("hh response window did not open").0, "hh");
        assert_eq!(classify("Page.goto: Timeout 60000ms exceeded").0, "timeout");
        assert_eq!(classify("strange"), ("other", "прочее"));
        assert_eq!(
            place(Some("generic"), "https://www.Acme.example:8080/x"),
            "acme.example"
        );
        assert_eq!(
            (place(None, ""), place(Some("hh"), "")),
            ("?".into(), "hh".into())
        );
    }
}
