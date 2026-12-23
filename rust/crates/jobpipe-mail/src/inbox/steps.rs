//! How the inbox moves applications and conversations. Every step is a checked transition.

use std::collections::VecDeque;

use jobpipe_core::clock::{Clock, iso, shift};
use jobpipe_core::control::SideEffects;
use jobpipe_core::events::{Event, record, transition};
use jobpipe_core::states::Entity;
use jobpipe_core::{Error, Result};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

/// The application states the inbox may walk through; never back into the applying.
const FUNNEL: [&str; 8] = [
    "applied",
    "submit_unknown",
    "replied",
    "screening",
    "interview",
    "offer",
    "rejected",
    "ghosted",
];
const ORDER: [&str; 7] = [
    "submit_unknown",
    "applied",
    "ghosted",
    "replied",
    "screening",
    "interview",
    "offer",
];

pub(super) struct Conversation {
    pub rowid: i64,
    pub id: String,
    pub state: String,
    pub channel: String,
    pub application: Option<String>,
    pub data: Value,
}

fn read_where(conn: &Connection, condition: &str, key: &dyn rusqlite::ToSql) -> Result<Option<Conversation>> {
    let sql = format!(
        "SELECT rowid, id, state, channel, application_id, data_json FROM conversations WHERE {condition} = ?"
    );
    let row = conn
        .prepare_cached(&sql)?
        .query_row([key], |r| {
            let data: Option<String> = r.get(5)?;
            let conv = Conversation {
                rowid: r.get(0)?,
                id: r.get(1)?,
                state: r.get(2)?,
                channel: r.get(3)?,
                application: r.get(4)?,
                data: Value::Null,
            };
            Ok((conv, data))
        })
        .optional()?;
    let Some((mut conv, data)) = row else {
        return Ok(None);
    };
    let data = data.filter(|d| !d.is_empty()).unwrap_or_else(|| "{}".into());
    conv.data =
        serde_json::from_str(&data).map_err(|e| Error::Invalid(format!("conversation {}: {e}", conv.id)))?;
    Ok(Some(conv))
}

impl Conversation {
    pub fn find(conn: &Connection, id: &str) -> Result<Option<Self>> {
        read_where(conn, "id", &id)
    }

    pub fn by_rowid(conn: &Connection, rowid: i64) -> Result<Option<Self>> {
        read_where(conn, "rowid", &rowid)
    }

    pub fn load(conn: &Connection, id: &str) -> Result<Self> {
        Self::find(conn, id)?.ok_or_else(|| Error::NotFound(format!("conversation {id}")))
    }

    pub fn save(&self, conn: &Connection) -> Result<()> {
        conn.execute(
            "UPDATE conversations SET data_json = ? WHERE id = ?",
            [&jobpipe_core::pyjson::dumps(&self.data), &self.id],
        )?;
        Ok(())
    }
}

/// The shortest way from `from` to `to` inside `allowed`, without `from` itself.
pub(super) fn path_to(
    entity: Entity,
    from: &str,
    to: &'static str,
    allowed: &[&str],
) -> Option<Vec<&'static str>> {
    if from == to {
        return Some(Vec::new());
    }
    let mut seen = vec![from];
    let mut todo: VecDeque<(&str, Vec<&'static str>)> = VecDeque::from([(from, Vec::new())]);
    while let Some((state, path)) = todo.pop_front() {
        let mut next = entity.targets(state).unwrap_or(&[]).to_vec();
        next.sort_unstable();
        for n in next {
            if seen.contains(&n) || !allowed.contains(&n) {
                continue;
            }
            let mut path = path.clone();
            path.push(n);
            if n == to {
                return Some(path);
            }
            seen.push(n);
            todo.push_back((n, path));
        }
    }
    None
}

/// Walks an application forward to `target`, never back: an interview stays an interview when a later mail is merely
/// a reply. Returns the states it went through.
pub fn advance_application(
    conn: &Connection,
    clock: &dyn Clock,
    app_id: &str,
    target: &'static str,
    evidence: &str,
) -> Result<Vec<&'static str>> {
    let current: Option<String> = conn
        .query_row("SELECT state FROM applications WHERE id = ?", [app_id], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(current) = current else {
        return Ok(Vec::new());
    };
    let place = |state: &str| ORDER.iter().position(|s| *s == state);
    let revived = current == "ghosted" && ["replied", "screening", "interview"].contains(&target);
    if let (Some(to), Some(at)) = (place(target), place(&current))
        && to <= at
        && !revived
    {
        return Ok(Vec::new());
    }
    let allowed: Vec<&str> = FUNNEL
        .into_iter()
        .filter(|s| target == "ghosted" || *s != "ghosted")
        .collect();
    let Some(path) = path_to(Entity::Application, &current, target, &allowed) else {
        let data = json!({"inbox": format!("{target} seen while {current}"), "evidence": evidence});
        note(conn, clock, Entity::Application, app_id, "note", "inbox", &data)?;
        return Ok(Vec::new());
    };
    let data = json!({"evidence": evidence});
    for state in &path {
        let left = transition(
            conn,
            clock,
            Entity::Application,
            app_id,
            state,
            None,
            "inbox",
            Some(&data),
        )?;
        if left == "submit_unknown" {
            confirm_submit(conn, clock, app_id)?;
        }
    }
    Ok(path)
}

/// A mail from the company proves that the application arrived: the unknown submit is resolved as done.
fn confirm_submit(conn: &Connection, clock: &dyn Clock, app_id: &str) -> Result<()> {
    let sql = "SELECT idempotency_key FROM applications WHERE id = ?";
    let key: Option<String> = conn.query_row(sql, [app_id], |r| r.get(0))?;
    let fx = SideEffects {
        conn,
        clock,
        run_id: None,
    };
    if let Some(key) = key
        && matches!(fx.status(&key)?.as_deref(), Some("unknown" | "planned"))
    {
        fx.resolve(&key, "done", "inbox")?;
    }
    Ok(())
}

/// An event that is not a transition.
pub(super) fn note(
    conn: &Connection,
    clock: &dyn Clock,
    entity: Entity,
    id: &str,
    kind: &str,
    actor: &str,
    data: &Value,
) -> Result<()> {
    let event = Event {
        entity: entity.name(),
        entity_id: id,
        kind,
        actor,
        data: Some(data),
        ..Event::default()
    };
    record(conn, clock, &event).map(drop)
}

/// Moves a conversation through `steps`, each with the same data.
pub(super) fn walk(
    conn: &Connection,
    clock: &dyn Clock,
    id: &str,
    steps: &[&str],
    data: Option<&Value>,
    actor: &str,
) -> Result<()> {
    for step in steps {
        transition(conn, clock, Entity::Conversation, id, step, None, actor, data)?;
    }
    Ok(())
}

/// The way to `waiting` from a state in which nothing is on its way to the recruiter.
pub(super) fn steps_to_waiting(state: &str) -> &'static [&'static str] {
    match state {
        "new" | "draft_ready" => &["triaged", "waiting"],
        "triaged" | "sent" => &["waiting"],
        _ => &[],
    }
}

pub(super) fn walk_to_waiting(conn: &Connection, clock: &dyn Clock, id: &str) -> Result<()> {
    let state = Conversation::load(conn, id)?.state;
    walk(conn, clock, id, steps_to_waiting(&state), None, "inbox")
}

/// A new inbound message: back to `new`, or to `triaged` when a draft was pending, which is stale now.
pub(super) fn reopen(conn: &Connection, clock: &dyn Clock, id: &str) -> Result<String> {
    let state = Conversation::load(conn, id)?.state;
    let stale = json!({"draft": "superseded by a newer message"});
    let (steps, data): (&[&str], _) = match state.as_str() {
        "waiting" => (&["new"], None),
        "sent" => (&["waiting", "new"], None),
        "draft_ready" => (&["triaged"], Some(&stale)),
        _ => return Ok(state),
    };
    walk(conn, clock, id, steps, data, "inbox")?;
    Ok(steps.last().map_or(state, |s| (*s).to_owned()))
}

/// Applied, and nothing heard for `days`.
pub fn mark_ghosted(conn: &Connection, clock: &dyn Clock, days: i64) -> Result<usize> {
    let cutoff = iso(shift(clock.now(), -86400.0 * days as f64));
    let silent: Vec<String> = conn
        .prepare("SELECT id FROM applications WHERE state = 'applied' AND updated_at < ?")?
        .query_map([&cutoff], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut n = 0;
    for id in silent {
        let heard = conn
            .query_row(
                "SELECT 1 FROM messages s JOIN conversations c ON c.id = s.conversation_id \
                 WHERE c.application_id = ? AND s.direction = 'in' AND s.ts >= ? LIMIT 1",
                [&id, &cutoff],
                |_| Ok(()),
            )
            .optional()?;
        if heard.is_none() {
            let data = json!({"silent_days": days});
            transition(
                conn,
                clock,
                Entity::Application,
                &id,
                "ghosted",
                Some("applied"),
                "inbox",
                Some(&data),
            )?;
            n += 1;
        }
    }
    Ok(n)
}
