//! An application sent by e-mail (`services/email_apply.py`, ADR 0047). The queue runner on the VM sends it; the
//! browser worker is not involved.
//!
//! At most once twice over: the application's own submit key, reserved before the task exists, and a key per address,
//! reserved just before sending. Nothing in the message is new: the truth-gated letter, the tailored CV, the profile.

use std::sync::LazyLock;

use jobpipe_apply::app_data;
use jobpipe_apply::kb::Kb;
use jobpipe_core::clock::Clock;
use jobpipe_core::control::SideEffects;
use jobpipe_core::events::transition;
use jobpipe_core::notifier::Notifier;
use jobpipe_core::pystr::{PyRegex, head, repr, strip};
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result};
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::mail::Stamp;
use crate::smtp::{Application, Outbox, Outgoing, SendError, build_application};
use crate::triage::rx;

static NOT_FILE_NAME: LazyLock<PyRegex> = LazyLock::new(|| rx(r"[^\w.-]+"));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    Applied,
    /// It may have left: the owner looks into «Отправленные», nothing is repeated.
    Unknown,
    /// Nothing left, and the keys are free again.
    Failed,
    /// It was decided before: never a second message.
    Skipped,
}

/// Opens a signed-in connection.
pub type Connect<'a> = dyn Fn() -> std::result::Result<Box<dyn Outbox + 'a>, SendError> + 'a;

// MERGE: the same as `jobpipe_apply::apply::address_of` of wip/rust2-apply; use that one when it is here.
fn address_of(url: &str, data: &Value) -> Option<String> {
    let address = data["extra"]["apply_email"].as_str().filter(|a| !a.is_empty())?;
    url.contains("news.ycombinator.com/item")
        .then(|| address.to_owned())
}

/// The text of the failure is the one Python gives.
fn read(path: &str) -> std::result::Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            format!(
                "FileNotFoundError: [Errno 2] No such file or directory: {}",
                repr(path)
            )
        }
        _ => format!("OSError: {e}"),
    })
}

/// The message and the address it goes to, or why there is none.
pub fn compose(
    conn: &Connection,
    kb: &Kb,
    app_id: &str,
    from_addr: &str,
    stamp: &Stamp,
) -> std::result::Result<(Outgoing, String), String> {
    let text = |e: Error| e.to_string();
    let (title, url, data): (String, String, String) = conn
        .query_row(
            "SELECT COALESCE(j.title, ''), COALESCE(j.url, ''), j.data_json FROM jobs j \
             JOIN applications a ON a.job_id = j.id WHERE a.id = ?",
            [app_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| text(e.into()))?;
    let data: Value = serde_json::from_str(&data).map_err(|e| format!("job data: {e}"))?;
    let app = app_data::load(conn, app_id).map_err(text)?;
    let (Some(address), Some(pdf)) = (address_of(&url, &data), app.artifact("pdf")) else {
        return Err("ValueError: no address or no PDF CV".into());
    };
    let letter = match app.artifact("letter") {
        Some(path) => String::from_utf8(read(path)?).map_err(|e| format!("UnicodeDecodeError: {e}"))?,
        None => String::new(),
    };
    let letter = letter.replace("\r\n", "\n").replace('\r', "\n");
    let letter = match strip(&letter) {
        "" => format!("I am applying for the {title} role. My CV is attached."),
        letter => letter.to_owned(),
    };
    let p = &kb.profile;
    let contacts: Vec<&str> = [Some(&p.name), p.email.as_ref(), p.phone.as_ref()]
        .into_iter()
        .flatten()
        .chain(p.links.0.iter().map(|(_, link)| link))
        .map(String::as_str)
        .filter(|line| !line.is_empty())
        .collect();
    let mut parts = vec![
        "Hello,".to_owned(),
        letter,
        r#"I found the position in the Hacker News "Who is hiring?" thread."#.to_owned(),
        contacts.join("\n"),
    ];
    parts.retain(|part| !part.is_empty());
    let application = Application {
        from_name: &p.name,
        from_addr,
        to_addr: &address,
        subject: &format!("{} - {} (via Hacker News)", head(&title, 90), p.name),
        body: &parts.join("\n\n"),
        pdf: &read(pdf)?,
        pdf_name: &format!("{}.pdf", NOT_FILE_NAME.replace(&format!("{}_CV", p.name), "_")),
    };
    let mail = build_application(&application, stamp).map_err(|e| format!("ValueError: {e}"))?;
    Ok((mail, address))
}

/// Sends the one message of an application in `submitting`. A failure before it is handed over frees the keys; after
/// that every failure is `Unknown`, whatever the server said, and is never repeated.
#[allow(clippy::too_many_arguments)] // the arguments of the Python function
pub fn send(
    conn: &Connection,
    clock: &dyn Clock,
    kb: &Kb,
    notifier: &dyn Notifier,
    connect: &Connect,
    fx: &SideEffects,
    app_id: &str,
    from_addr: &str,
    guard: &dyn Fn() -> Result<()>,
) -> Result<Sent> {
    let (state, key, title, url): (String, String, String, String) = conn.query_row(
        "SELECT a.state, a.idempotency_key, COALESCE(j.company, 'None') || ' — ' || COALESCE(j.title, 'None'), \
         COALESCE(j.url, 'None') FROM applications a JOIN jobs j ON j.id = a.job_id WHERE a.id = ?",
        [app_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    if state != "submitting" || fx.status(&key)?.as_deref() != Some("planned") {
        return Ok(Sent::Skipped);
    }
    let go = |to: &str, data: Value| {
        let from = Some("submitting");
        transition(
            conn,
            clock,
            Entity::Application,
            app_id,
            to,
            from,
            "apply",
            Some(&data),
        )
        .map(drop)
    };
    let nothing_went_out = |why: &str| -> Result<Sent> {
        fx.resolve(&key, "reset", "apply")?;
        go("apply_failed", json!({"error": head(why, 300)}))?;
        let text = format!("✉️ Письмо не отправлено: {title}\n{}\n{url}", head(why, 200));
        notifier.send(&text, false);
        Ok(Sent::Failed)
    };

    let ready = compose(conn, kb, app_id, from_addr, &Stamp::new(clock.now()))
        .and_then(|mail| Ok((mail, connect().map_err(|e| e.to_string())?)));
    let ((mail, address), mut smtp) = match ready {
        Ok(ready) => ready,
        Err(why) => return nothing_went_out(&why),
    };
    guard()?;
    let address_key = format!("email:{address}");
    if !fx.plan(&address_key, "email_address", &json!({"app_id": app_id}))? {
        return nothing_went_out(&format!("на {address} уже писали: второй раз не пишу"));
    }
    if let Err(e) = smtp.send(&mail) {
        fx.mark(&address_key, "unknown")?;
        fx.mark(&key, "unknown")?;
        let kind = match e {
            SendError::NotSent(_) => "NotSent",
            SendError::Unknown(_) => "Unknown",
        };
        go("submit_unknown", json!({"error": format!("smtp: {kind}")}))?;
        let text = format!("❓ Письмо могло не уйти: {title} → {address}. Проверь «Отправленные» в Gmail.");
        notifier.send(&text, false);
        return Ok(Sent::Unknown);
    }
    drop(smtp); // the goodbye, before the rows: as in Python, and nothing about it can undo a sent message
    fx.mark(&address_key, "done")?;
    fx.mark(&key, "done")?;
    go("applied", json!({"by": "email"}))?;
    notifier.send(
        &format!("✅ Письмо с CV отправлено: {title} → {address}\n{url}"),
        false,
    );
    Ok(Sent::Applied)
}
