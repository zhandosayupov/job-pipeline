//! Append-only event log and checked state transitions (`services/events.py`). Every state change goes through
//! [`transition`], so every change has an event row.

use rusqlite::{Connection, OptionalExtension, params, params_from_iter, types::Value as Sql};
use serde_json::{Value, json};

use crate::clock::{Clock, iso};
use crate::db::tx;
use crate::pyjson::dumps;
use crate::states::Entity;
use crate::{Error, Result};

#[derive(Default)]
pub struct Event<'a> {
    pub entity: &'a str,
    pub entity_id: &'a str,
    pub kind: &'a str,
    pub actor: &'a str,
    pub from: Option<&'a str>,
    pub to: Option<&'a str>,
    pub data: Option<&'a Value>,
}

/// Inserts one event. Call it inside the transaction of the change it describes.
pub fn record(conn: &Connection, clock: &dyn Clock, e: &Event) -> Result<i64> {
    let data = e.data.map_or_else(|| "{}".to_owned(), dumps);
    conn.prepare_cached(
        "INSERT INTO events(ts, entity, entity_id, kind, from_state, to_state, actor, data_json) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )?
    .execute(params![
        iso(clock.now()),
        e.entity,
        e.entity_id,
        e.kind,
        e.from,
        e.to,
        e.actor,
        data
    ])?;
    Ok(conn.last_insert_rowid())
}

/// Inserts a job, application or conversation in its initial state, with its `created` event. `columns` are names
/// from the code, never from outside.
pub fn create(
    conn: &Connection,
    clock: &dyn Clock,
    entity: Entity,
    id: &str,
    actor: &str,
    columns: &[(&str, Sql)],
    data: &Value,
) -> Result<()> {
    let now = iso(clock.now());
    let mut names = vec!["id", "state", "created_at", "updated_at"];
    let mut values: Vec<Sql> = vec![
        id.to_owned().into(),
        entity.initial().to_owned().into(),
        now.clone().into(),
        now.into(),
    ];
    for (name, value) in columns {
        names.push(name);
        values.push(value.clone());
    }
    names.push("data_json");
    values.push(dumps(data).into());
    let sql = format!(
        "INSERT INTO {}({}) VALUES ({})",
        entity.table(),
        names.join(", "),
        vec!["?"; names.len()].join(", ")
    );
    tx(conn, |c| {
        c.prepare_cached(&sql)?.execute(params_from_iter(values))?;
        record(
            c,
            clock,
            &Event {
                entity: entity.name(),
                entity_id: id,
                kind: "created",
                actor,
                to: Some(entity.initial()),
                ..Event::default()
            },
        )?;
        Ok(())
    })
}

/// Moves an entity to `to` and logs it in one transaction. Returns the state it left.
#[allow(clippy::too_many_arguments)] // the keyword arguments of the Python function
pub fn transition(
    conn: &Connection,
    clock: &dyn Clock,
    entity: Entity,
    id: &str,
    to: &str,
    expected: Option<&str>,
    actor: &str,
    data: Option<&Value>,
) -> Result<String> {
    let table = entity.table();
    tx(conn, |c| {
        let current: String = c
            .prepare_cached(&format!("SELECT state FROM {table} WHERE id = ?"))?
            .query_row([id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| Error::NotFound(format!("{} {id}", entity.name())))?;
        if let Some(want) = expected.filter(|e| *e != current) {
            return Err(Error::StaleState(format!(
                "{} {id} is {current}, expected {want}",
                entity.name()
            )));
        }
        entity.check(&current, to)?;
        let changed = c
            .prepare_cached(&format!(
                "UPDATE {table} SET state = ?, updated_at = ? WHERE id = ? AND state = ?"
            ))?
            .execute(params![to, iso(clock.now()), id, current])?;
        if changed != 1 {
            return Err(Error::StaleState(format!(
                "{} {id} changed concurrently",
                entity.name()
            )));
        }
        record(
            c,
            clock,
            &Event {
                entity: entity.name(),
                entity_id: id,
                kind: "transition",
                actor,
                from: Some(&current),
                to: Some(to),
                data,
            },
        )?;
        Ok(current)
    })
}

/// The data of a `dropped` transition.
pub fn drop_data(rule: &str, matched: Option<&str>, duplicate_of: Option<&str>) -> Value {
    json!({"rule": rule, "matched": matched, "duplicate_of": duplicate_of})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FakeClock;
    use crate::db::testing::memory_db;

    fn count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn a_change_and_its_event_are_one() {
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        create(
            &conn,
            &clock,
            Entity::Job,
            "a:1",
            "collect",
            &[("title", "T".to_owned().into())],
            &json!({}),
        )
        .unwrap();
        clock.advance(5);
        let go = |to, expected| transition(&conn, &clock, Entity::Job, "a:1", to, expected, "collect", None);
        assert_eq!(go("prefiltered", None).unwrap(), "discovered");
        assert!(matches!(go("discovered", None), Err(Error::InvalidTransition(_))));
        assert!(matches!(
            go("labeled", Some("discovered")),
            Err(Error::StaleState(_))
        ));
        assert_eq!(count(&conn), 2, "a refused change leaves no event");
        let row: (String, String, String, String) = conn
            .query_row(
                "SELECT ts, from_state, to_state, data_json FROM events ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        let want = ("2026-11-26T06:00:05.000000Z", "discovered", "prefiltered", "{}");
        assert_eq!(
            (row.0.as_str(), row.1.as_str(), row.2.as_str(), row.3.as_str()),
            want
        );
    }

    #[test]
    fn an_unknown_job_is_an_error() {
        let (conn, clock) = (memory_db(), FakeClock::new("2026-11-26T06:00:00Z"));
        let r = transition(&conn, &clock, Entity::Job, "x", "closed", None, "collect", None);
        assert!(matches!(r, Err(Error::NotFound(_))));
    }
}
