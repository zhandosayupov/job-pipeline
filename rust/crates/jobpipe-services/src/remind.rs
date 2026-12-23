//! Interview reminders a day and an hour before (`services/inbox.py: remind`). The hourly self-check sends them too,
//! because the inbox does not run at night.

use jobpipe_core::clock::{Clock, local, parse_iso};
use jobpipe_core::control::{SideEffects, is_paused};
use jobpipe_core::notifier::Notifier;
use jobpipe_core::pyjson::dumps;
use jobpipe_core::{Error, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

const HOUR: f64 = 3600.0 + 15.0 * 60.0;
const WINDOWS: [(f64, &str, &str); 2] = [(24.0 * 3600.0, "24h", "завтра"), (HOUR, "1h", "через час")];

/// Returns how many reminders were sent.
pub fn remind(conn: &Connection, clock: &dyn Clock, tz: &str, notifier: &dyn Notifier) -> Result<usize> {
    let mut q = conn.prepare(
        "SELECT id, application_id, data_json FROM conversations \
         WHERE json_extract(data_json, '$.interviews') IS NOT NULL",
    )?;
    let rows = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<(String, Option<String>, String)>>>()?;
    let mut sent = 0;
    for (id, app, raw) in rows {
        let bad = |what: &str| Error::Invalid(format!("conversation {id}: {what}"));
        let mut data: Value = serde_json::from_str(&raw).map_err(|_| bad("data_json is not JSON"))?;
        let mut changed = false;
        let interviews = data["interviews"]
            .as_array_mut()
            .ok_or_else(|| bad("interviews"))?;
        for iv in interviews {
            let start_text = iv["start"]
                .as_str()
                .ok_or_else(|| bad("an interview without a start"))?
                .to_owned();
            let start = parse_iso(&start_text)?;
            let left = start.duration_since(clock.now()).as_secs_f64();
            for (window, tag, word) in WINDOWS {
                let told = |iv: &Value| {
                    iv["reminded"]
                        .as_array()
                        .is_some_and(|r| r.iter().any(|t| t == tag))
                };
                if !(left > 0.0 && left <= window) || told(iv) {
                    continue;
                }
                if tag == "24h" && left <= HOUR {
                    mark(iv, tag); // pointless once the one-hour reminder is due
                    changed = true;
                    continue;
                }
                if is_paused(conn)? {
                    continue; // neither sent nor marked: it goes out after /resume
                }
                let fx = SideEffects {
                    conn,
                    clock,
                    run_id: None,
                };
                let key = format!("remind:{id}:{start_text}:{tag}");
                if !fx.plan(&key, "reminder", &json!({}))? {
                    mark(iv, tag); // the inbox run has sent it
                    changed = true;
                    continue;
                }
                let when = local(start, tz)?.strftime("%a %d.%m %H:%M").to_string();
                let summary = iv["summary"].as_str().unwrap_or("");
                let mut lines = vec![format!("⏰ Интервью {word}: {when} (Алматы) — {summary}")];
                lines.extend(iv["url"].as_str().filter(|u| !u.is_empty()).map(str::to_owned));
                if let Some(app) = &app {
                    lines.extend(what_was_sent(conn, app)?);
                }
                let ok = notifier.send(&lines.join("\n"), false);
                fx.mark(&key, if ok { "done" } else { "failed" })?;
                if !ok {
                    fx.resolve(&key, "reset", "inbox")?; // not delivered: again in the next run
                    continue;
                }
                mark(iv, tag);
                changed = true;
                sent += 1;
            }
        }
        if changed {
            conn.execute(
                "UPDATE conversations SET data_json = ? WHERE id = ?",
                params![dumps(&data), id],
            )?;
        }
    }
    Ok(sent)
}

fn mark(interview: &mut Value, tag: &str) {
    match interview["reminded"].as_array_mut() {
        Some(told) => told.push(tag.into()),
        None => interview["reminded"] = json!([tag]),
    }
}

fn what_was_sent(conn: &Connection, app: &str) -> Result<Vec<String>> {
    let row = conn
        .query_row(
            "SELECT j.company, j.title, j.url, a.data_json FROM applications a JOIN jobs j ON j.id = a.job_id \
             WHERE a.id = ?",
            [app],
            |r| {
                let text = |i| -> rusqlite::Result<String> { Ok(r.get::<_, Option<String>>(i)?.unwrap_or_default()) };
                Ok((format!("{} — {}\n{}", text(0)?, text(1)?, text(2)?), text(3)?))
            },
        )
        .optional()?;
    let Some((job, data)) = row else {
        return Ok(Vec::new());
    };
    let data: Value = serde_json::from_str(&data).unwrap_or_default();
    let file = |kind: &str| {
        data["artifacts"][kind]
            .as_str()
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
    };
    let cv = file("pdf").or_else(|| file("tex"));
    let cv = cv.map(|p| format!("Отправленное CV: {p}"));
    Ok(std::iter::once(job).chain(cv).collect())
}
